#![forbid(unsafe_code)]

//! Canvas2D rendering backend for frankenmermaid diagrams.
//!
//! This crate provides a Canvas2D-based renderer for drawing diagrams
//! to HTML Canvas elements. The actual web-sys implementation is behind
//! the `web` feature flag.
//!
//! # Architecture
//!
//! The renderer uses a trait-based abstraction (`Canvas2dContext`) that
//! allows testing without web-sys and provides a clean API for drawing.
//!
//! # Features
//!
//! - `web`: Enables actual Canvas2D rendering via web-sys (WASM target)

mod context;
/// Glyph rasterisation into the text atlas (bd-2u0.2). Device-free — it produces a plain R8 coverage
/// bitmap — but gated with `webgpu` because that is its only consumer today.
#[cfg(feature = "webgpu")]
pub mod glyph_raster;
/// The wgpu device layer (bd-2u0.2). Behind the `webgpu` feature so the Canvas2D path — and the
/// size-optimised WASM bundle this crate ships in — never pays for a GPU backend it does not use.
#[cfg(feature = "webgpu")]
pub mod gpu_device;
mod gpu_layout;
pub mod gpu_pipeline;
mod gpu_plan;
/// Hit regions for `click` on a raster surface (bd-2u0.2, closing the gap bd-bk7h identified).
///
/// Always available: it needs no GPU and no `web` feature, because Canvas2D hosts need it as much
/// as the WebGPU path does.
pub mod interaction;
mod renderer;
/// Stable multi-node picking, marquee selection, and selection-ring rendering.
pub mod selection;
mod shapes;
mod viewport;

pub use context::{
    Canvas2dContext, Color, DrawOperation, LineCap, LineJoin, MockCanvas2dContext, Point,
    TextAlign, TextBaseline, TextMetrics,
};
pub use gpu_layout::{
    GpuBufferLayout, GpuVertexAttribute, GpuVertexFormat, arrowhead_buffer_layout,
    edge_buffer_layout, node_buffer_layout, text_buffer_layout,
};
pub use gpu_plan::{
    ARROWHEAD_WGSL, EDGE_WGSL, GlyphAtlasPlan, GlyphCell, GlyphFace, GpuArrowheadInstance,
    GpuEdgeSegment, GpuMarkerKind, GpuNodeInstance, GpuNodeShape, GpuPieWedge, GpuRenderPlan,
    GpuTextQuad, GpuTextRun, GpuTextSource, GpuTriangleInstance, NODE_SDF_WGSL, PIE_WEDGE_WGSL,
    TEXT_ATLAS_WGSL, TRIANGLE_WGSL, parse_paint_rgba,
};
pub use interaction::{
    CanvasSession, HitRegion, NavigationDirection, NodeSelection, hit_regions,
    hit_regions_with_link_mode, hit_test,
};
pub use renderer::{Canvas2dRenderer, CanvasRenderConfig, CanvasRenderResult};
pub use selection::{
    NodeSelectionSet, SelectionBox, SelectionContainment, SelectionMode,
    draw_multi_selection_overlay, render_to_canvas_with_multi_selection,
};
pub use viewport::{Viewport, ViewportTransform};

use fm_core::MermaidDiagramIr;
use fm_layout::{DiagramLayout, RenderScene, layout_diagram};

/// Render a diagram to a Canvas2D context.
///
/// This is the main entry point for Canvas2D rendering. It computes
/// the layout and then draws the diagram using the provided context.
pub fn render_to_canvas<C: Canvas2dContext>(
    ir: &MermaidDiagramIr,
    context: &mut C,
    config: &CanvasRenderConfig,
) -> CanvasRenderResult {
    let layout_config = fm_layout::LayoutConfig {
        font_metrics: Some(config.font_metrics()),
        ..Default::default()
    };
    let layout = fm_layout::layout_diagram_with_config(ir, layout_config);
    render_to_canvas_with_layout(ir, &layout, context, config)
}

/// Render a diagram with a pre-computed layout to a Canvas2D context.
///
/// The returned viewport maps ORIGINAL layout coordinates to canvas pixels, including the
/// renderer's origin normalization and padding. It can therefore be used directly with
/// [`NodeSelection::select_at_canvas`] and the result's layout-space hit regions.
/// Layout and render font metrics must match for selection to follow measured chart labels;
/// use [`render_to_canvas`] to compute both together when no retained layout is needed.
pub fn render_to_canvas_with_layout<C: Canvas2dContext>(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    context: &mut C,
    config: &CanvasRenderConfig,
) -> CanvasRenderResult {
    let mut renderer = Canvas2dRenderer::new(config.clone());
    renderer.render(layout, ir, context)
}

/// Appearance of the node focus ring. Distances are in canvas pixels, not diagram units.
///
/// The wide halo and narrower foreground stroke keep the ring distinguishable on both light
/// and dark nodes. Padding is the gap between the node box and the INNER edge of the halo.
/// The ring never fills or obscures the node. Invalid numeric settings suppress the overlay,
/// without suppressing the diagram or changing the selection.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasSelectionStyle {
    /// Foreground ring color, in the same CSS notation as [`CanvasRenderConfig::node_stroke`].
    pub stroke: String,
    /// Contrasting color behind the foreground stroke.
    pub halo: String,
    /// Foreground stroke width; must be finite and positive.
    pub line_width: f64,
    /// Extra halo width on EACH side of the foreground; finite and nonnegative.
    pub halo_width: f64,
    /// Gap between the node box and the halo; finite and nonnegative.
    pub padding: f64,
}

impl Default for CanvasSelectionStyle {
    fn default() -> Self {
        Self {
            stroke: String::from("#2563eb"),
            halo: String::from("#ffffff"),
            line_width: 2.0,
            halo_width: 2.0,
            padding: 3.0,
        }
    }
}

impl CanvasSelectionStyle {
    /// Parse the foreground ring stroke CSS color into a structured [`Color`] (`bd-24t2w`).
    #[must_use]
    pub fn parsed_stroke_color(&self) -> Option<Color> {
        Color::from_css(&self.stroke)
    }

    /// Parse the background halo CSS color into a structured [`Color`] (`bd-24t2w`).
    #[must_use]
    pub fn parsed_halo_color(&self) -> Option<Color> {
        Color::from_css(&self.halo)
    }
}

/// Render a diagram and its current node selection from ONE pre-computed layout.
///
/// This is the interactive counterpart of [`render_to_canvas_with_layout`]. It clears selection
/// when the selected node has disappeared, renders the full diagram, then draws a focus ring.
/// Node/edge/label counts and click metadata are unchanged; `draw_calls` includes the ring.
/// An empty selection produces the exact same drawing operations as the ordinary renderer.
///
/// Hosts own event dispatch: route pointer coordinates through [`NodeSelection::select_at_canvas`]
/// using this result's viewport, and arrow keys through [`NodeSelection::navigate`], then call
/// this function again to erase the previous ring and draw the new one. Selection does not
/// activate `click` directives. Use the SAME IR/layout for drawing and event handling.
pub fn render_to_canvas_with_selection<C: Canvas2dContext>(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    context: &mut C,
    config: &CanvasRenderConfig,
    selection: &mut NodeSelection,
    style: &CanvasSelectionStyle,
) -> CanvasRenderResult {
    selection.reconcile(ir, layout);
    let mut result = render_to_canvas_with_layout(ir, layout, context, config);
    result.draw_calls +=
        draw_selection_overlay(ir, layout, context, &result.viewport, selection, style);
    result
}

/// Draw a selection ring over an already-rendered diagram. Returns the number of draw calls.
///
/// The viewport must map raw layout coordinates to canvas pixels, as returned by
/// [`render_to_canvas_with_layout`]. Ring widths/gap stay constant under pan/zoom. This function
/// preserves drawing state and does NOT clear the canvas; redraw the base diagram before moving
/// selection, or use a separate overlay canvas that the host clears between frames.
pub fn draw_selection_overlay<C: Canvas2dContext>(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    context: &mut C,
    viewport: &Viewport,
    selection: &NodeSelection,
    style: &CanvasSelectionStyle,
) -> usize {
    let Some(bounds) = selection.selected_bounds(ir, layout) else {
        return 0;
    };
    draw_selection_bounds(context, viewport, bounds, style)
}

// Single- and multi-selection share the same pixel-space ring and drawing-state contract.
pub(crate) fn draw_selection_bounds<C: Canvas2dContext>(
    context: &mut C,
    viewport: &Viewport,
    bounds: fm_layout::LayoutRect,
    style: &CanvasSelectionStyle,
) -> usize {
    if !viewport.zoom.is_finite()
        || viewport.zoom <= 0.0
        || !viewport.offset_x.is_finite()
        || !viewport.offset_y.is_finite()
        || !style.line_width.is_finite()
        || style.line_width <= 0.0
        || !style.halo_width.is_finite()
        || style.halo_width < 0.0
        || !style.padding.is_finite()
        || style.padding < 0.0
    {
        return 0;
    }
    let halo_width = style.line_width + 2.0 * style.halo_width;
    let outset = style.padding + halo_width / 2.0;
    let (x, y) = viewport.diagram_to_canvas(f64::from(bounds.x), f64::from(bounds.y));
    let x = x - outset;
    let y = y - outset;
    let width = f64::from(bounds.width) * viewport.zoom + 2.0 * outset;
    let height = f64::from(bounds.height) * viewport.zoom + 2.0 * outset;
    if ![x, y, width, height, halo_width, x + width, y + height]
        .iter()
        .all(|value| value.is_finite())
    {
        return 0;
    }

    context.save();
    context.reset_transform();
    context.set_global_alpha(1.0);
    context.set_line_dash(&[]);
    context.set_line_join(LineJoin::Round);
    context.set_shadow_blur(0.0);
    context.set_shadow_offset(0.0, 0.0);
    context.set_shadow_color("transparent");
    context.set_stroke_style(&style.halo);
    context.set_line_width(halo_width);
    context.stroke_rect(x, y, width, height);
    context.set_stroke_style(&style.stroke);
    context.set_line_width(style.line_width);
    context.stroke_rect(x, y, width, height);
    context.restore();
    2
}

/// Render an explicit shared render scene to a Canvas2D context.
///
/// The returned viewport maps original scene coordinates to canvas pixels, including bounds
/// normalization and padding, just as [`render_to_canvas_with_layout`] does for a layout.
pub fn render_scene_to_canvas<C: Canvas2dContext>(
    scene: &RenderScene,
    context: &mut C,
    config: &CanvasRenderConfig,
) -> CanvasRenderResult {
    let mut renderer = Canvas2dRenderer::new(config.clone());
    renderer.render_scene(scene, context)
}

/// Create a high-DPI [`Viewport`] zoomed around `(center_x, center_y)` (`bd-2lcxg`).
#[inline]
#[must_use]
pub fn zoomed_hi_dpi_viewport(
    width: f64,
    height: f64,
    dpr: f64,
    zoom_factor: f64,
    center_x: f64,
    center_y: f64,
) -> Viewport {
    let mut viewport = Viewport::new(width, height).with_dpr(dpr);
    viewport.zoom_at(zoom_factor, center_x, center_y);
    viewport
}

/// Legacy function for backwards compatibility.
#[must_use]
pub fn render_canvas(ir: &MermaidDiagramIr) -> CanvasRenderResult {
    let layout = layout_diagram(ir);
    CanvasRenderResult {
        draw_calls: layout.stats.node_count + layout.stats.edge_count,
        nodes_drawn: layout.stats.node_count,
        edges_drawn: layout.stats.edge_count,
        clusters_drawn: layout.clusters.len(),
        labels_drawn: 0,
        viewport: Viewport::default(),
        // From the layout this function just computed — the same one every other number here
        // describes. It draws nothing, so these regions are as hypothetical as its `draw_calls`,
        // and consistent with them.
        hit_regions: interaction::hit_regions(ir, &layout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::{DiagramType, MermaidDiagramIr};

    #[test]
    fn canvas_stub_computes_draw_calls() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let result = render_canvas(&ir);
        assert_eq!(result.draw_calls, 0);
    }

    #[test]
    fn render_with_mock_context() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let config = CanvasRenderConfig::default();
        let mut context = MockCanvas2dContext::new(800.0, 600.0);
        let result = render_to_canvas(&ir, &mut context, &config);
        // At minimum: clear_rect call
        assert!(result.draw_calls >= 1);
        assert_eq!(result.nodes_drawn, 0);
        assert_eq!(result.edges_drawn, 0);
    }

    #[test]
    fn point_and_selection_style_color_parsing_roundtrip() {
        let pt = Point::from_layout(fm_layout::LayoutPoint { x: 12.5, y: -4.0 });
        assert_eq!(pt, Point::new(12.5, -4.0));

        let style = CanvasSelectionStyle::default();
        assert_eq!(style.parsed_stroke_color(), Some(Color::rgb(37, 99, 235)));
        assert_eq!(style.parsed_halo_color(), Some(Color::rgb(255, 255, 255)));

        let rgba = Color::from_css("rgba(226, 232, 240, 0.5)").expect("parse rgba");
        assert_eq!(rgba, Color::rgba(226, 232, 240, 0.5));
        assert_eq!(rgba.to_css_string(), "rgba(226,232,240,0.5)");
    }

    fn selection_fixture() -> (MermaidDiagramIr, DiagramLayout) {
        let ir = fm_parser::parse("flowchart LR\n A[Alpha]\n").ir;
        assert_eq!(ir.nodes.len(), 1);
        let mut layout = layout_diagram(&ir);
        assert_eq!(layout.nodes.len(), 1);
        layout.bounds = fm_layout::LayoutRect {
            x: -100.0,
            y: -50.0,
            width: 400.0,
            height: 200.0,
        };
        layout.nodes[0].bounds = fm_layout::LayoutRect {
            x: -80.0,
            y: -20.0,
            width: 40.0,
            height: 30.0,
        };
        (ir, layout)
    }

    fn assert_counts_match(left: &CanvasRenderResult, right: &CanvasRenderResult) {
        assert_eq!(left.nodes_drawn, right.nodes_drawn);
        assert_eq!(left.edges_drawn, right.edges_drawn);
        assert_eq!(left.clusters_drawn, right.clusters_drawn);
        assert_eq!(left.labels_drawn, right.labels_drawn);
        assert_eq!(left.hit_regions, right.hit_regions);
    }

    #[test]
    fn empty_selection_preserves_complete_render_stream() {
        let (ir, layout) = selection_fixture();
        let config = CanvasRenderConfig::default();
        let mut base = MockCanvas2dContext::new(800.0, 600.0);
        let expected = render_to_canvas_with_layout(&ir, &layout, &mut base, &config);
        let mut selected = MockCanvas2dContext::new(800.0, 600.0);
        let actual = render_to_canvas_with_selection(
            &ir,
            &layout,
            &mut selected,
            &config,
            &mut NodeSelection::default(),
            &CanvasSelectionStyle::default(),
        );
        assert_eq!(base.operations(), selected.operations());
        assert_eq!(expected.draw_calls, actual.draw_calls);
        assert_eq!(expected.viewport, actual.viewport);
        assert_counts_match(&expected, &actual);
    }

    #[test]
    fn selected_render_appends_visible_ring_without_changing_diagram() {
        let (ir, layout) = selection_fixture();
        let config = CanvasRenderConfig {
            auto_fit: false,
            padding: 10.0,
            ..CanvasRenderConfig::default()
        };
        let style = CanvasSelectionStyle::default();
        let mut selection = NodeSelection::default();
        assert!(selection.select_node(&ir, &layout, "A"));
        let mut base = MockCanvas2dContext::new(300.0, 200.0);
        let expected = render_to_canvas_with_layout(&ir, &layout, &mut base, &config);
        let mut context = MockCanvas2dContext::new(300.0, 200.0);
        let actual = render_to_canvas_with_selection(
            &ir,
            &layout,
            &mut context,
            &config,
            &mut selection,
            &style,
        );
        assert_counts_match(&expected, &actual);
        assert_eq!(actual.draw_calls, expected.draw_calls + 2);
        assert_eq!(actual.viewport, expected.viewport);
        assert_eq!(
            &context.operations()[..base.operation_count()],
            base.operations()
        );
        let overlay = &context.operations()[base.operation_count()..];
        assert_eq!(overlay.first(), Some(&DrawOperation::Save));
        assert_eq!(overlay.last(), Some(&DrawOperation::Restore));
        assert!(overlay.contains(&DrawOperation::ResetTransform));
        assert!(overlay.contains(&DrawOperation::SetGlobalAlpha(1.0)));
        assert!(overlay.contains(&DrawOperation::SetLineDash(Vec::new())));
        assert!(overlay.contains(&DrawOperation::SetStrokeStyle(style.halo)));
        assert!(overlay.contains(&DrawOperation::SetStrokeStyle(style.stroke)));
        assert!(overlay.contains(&DrawOperation::SetLineWidth(6.0)));
        assert!(overlay.contains(&DrawOperation::SetLineWidth(2.0)));
        // The DRAWN node starts at (30,40): subtract (-100,-50), then add padding 10.
        // The ring centerline is 6 pixels outside: gap 3 plus half the 6-pixel halo stroke.
        let rectangles: Vec<_> = overlay
            .iter()
            .filter(|op| matches!(op, DrawOperation::StrokeRect(..)))
            .cloned()
            .collect();
        assert_eq!(
            rectangles,
            vec![
                DrawOperation::StrokeRect(24.0, 34.0, 52.0, 42.0),
                DrawOperation::StrokeRect(24.0, 34.0, 52.0, 42.0),
            ]
        );
    }

    // Read the actual emitted transform/text operations, not the returned viewport. Comparing
    // a viewport round-trip only with itself would miss the renderer's per-primitive translation.
    fn drawn_positions(
        context: &MockCanvas2dContext,
        point: impl Fn(&DrawOperation) -> Option<(f64, f64)>,
    ) -> Vec<(f64, f64)> {
        let mut transform = ViewportTransform::identity();
        let mut stack = Vec::new();
        let mut positions = Vec::new();
        for op in context.operations() {
            match op {
                DrawOperation::Save => stack.push(transform),
                DrawOperation::Restore => transform = stack.pop().unwrap(),
                DrawOperation::SetTransform(a, b, c, d, e, f) => {
                    transform = ViewportTransform {
                        a: *a,
                        b: *b,
                        c: *c,
                        d: *d,
                        e: *e,
                        f: *f,
                    };
                }
                DrawOperation::ResetTransform => transform = ViewportTransform::identity(),
                DrawOperation::Translate(x, y) => {
                    transform = transform.multiply(&ViewportTransform::translate(*x, *y));
                }
                DrawOperation::Scale(x, y) => {
                    transform = transform.multiply(&ViewportTransform::scale(*x, *y));
                }
                DrawOperation::Rotate(angle) => {
                    let (sin, cos) = angle.sin_cos();
                    transform = transform.multiply(&ViewportTransform {
                        a: cos,
                        b: sin,
                        c: -sin,
                        d: cos,
                        e: 0.0,
                        f: 0.0,
                    });
                }
                _ => {}
            }
            if let Some((x, y)) = point(op) {
                positions.push(transform.apply(x, y));
            }
        }
        positions
    }

    fn drawn_label_position(context: &MockCanvas2dContext, label: &str) -> (f64, f64) {
        drawn_positions(context, |operation| match operation {
            DrawOperation::FillText(text, x, y) if text == label => Some((*x, *y)),
            _ => None,
        })
        .first()
        .copied()
        .unwrap_or_else(|| panic!("render never drew label {label}"))
    }

    #[test]
    fn returned_viewport_picks_actual_drawn_label_with_origin_and_padding() {
        let (ir, layout) = selection_fixture();
        for auto_fit in [false, true] {
            let config = CanvasRenderConfig {
                auto_fit,
                padding: 10.0,
                ..CanvasRenderConfig::default()
            };
            let mut context = MockCanvas2dContext::new(200.0, 120.0);
            let result = render_to_canvas_with_layout(&ir, &layout, &mut context, &config);
            let (x, y) = drawn_label_position(&context, "Alpha");
            let mut selection = NodeSelection::default();
            assert!(selection.select_at_canvas(&ir, &layout, &result.viewport, x, y));
            assert_eq!(selection.selected_node_id(), Some("A"));
        }
    }

    #[test]
    fn expanded_edge_label_frame_preserves_hit_testing_and_fit() {
        let label = "A long relationship label that extends beyond both endpoint nodes";
        let ir = fm_parser::parse(&format!("flowchart LR\nA[Alpha] -->|{label}| B[Beta]\n")).ir;
        let mut layout = layout_diagram(&ir);
        for node in &mut layout.nodes {
            node.bounds = fm_layout::LayoutRect {
                x: if ir.nodes[node.node_index].id == "A" {
                    -80.0
                } else {
                    0.0
                },
                y: -20.0,
                width: 40.0,
                height: 30.0,
            };
        }
        layout.edges[0].points = [
            fm_layout::LayoutPoint { x: -40.0, y: -5.0 },
            fm_layout::LayoutPoint { x: 0.0, y: -5.0 },
        ]
        .into_iter()
        .collect();
        layout.bounds = fm_layout::LayoutRect {
            x: -100.0,
            y: -50.0,
            width: 160.0,
            height: 80.0,
        };
        for auto_fit in [false, true] {
            let config = CanvasRenderConfig {
                auto_fit,
                padding: 10.0,
                ..Default::default()
            };
            let mut ctx = MockCanvas2dContext::new(800.0, 300.0);
            let result = render_to_canvas_with_layout(&ir, &layout, &mut ctx, &config);
            for (name, id) in [("Alpha", "A"), ("Beta", "B")] {
                let (x, y) = drawn_label_position(&ctx, name);
                let mut selection = NodeSelection::default();
                assert!(selection.select_at_canvas(&ir, &layout, &result.viewport, x, y));
                assert_eq!(selection.selected_node_id(), Some(id));
            }
            if auto_fit {
                let text_width = label.len() as f64 * config.font_size * 0.85 * 0.57;
                assert!(text_width > f64::from(layout.bounds.width));
                let (x, y) = drawn_label_position(&ctx, label);
                let half_width = (text_width + 8.0) * result.viewport.zoom / 2.0;
                let half_height = (config.font_size * 1.2 + 4.0) * result.viewport.zoom / 2.0;
                assert!(x - half_width >= config.padding - 0.001);
                assert!(x + half_width <= ctx.width() - config.padding + 0.001);
                assert!(y - half_height >= config.padding - 0.001);
                assert!(y + half_height <= ctx.height() - config.padding + 0.001);
            }
        }
    }

    #[test]
    fn viewport_correction_preserves_low_level_drawing_operations() {
        let (ir, layout) = selection_fixture();
        for auto_fit in [false, true] {
            let config = CanvasRenderConfig {
                auto_fit,
                ..CanvasRenderConfig::default()
            };
            let mut low_level = MockCanvas2dContext::new(300.0, 200.0);
            let before = Canvas2dRenderer::new(config.clone()).render(&layout, &ir, &mut low_level);
            let mut entry_point = MockCanvas2dContext::new(300.0, 200.0);
            let after = render_to_canvas_with_layout(&ir, &layout, &mut entry_point, &config);
            assert_eq!(low_level.operations(), entry_point.operations());
            assert_eq!(before.draw_calls, after.draw_calls);
            assert_counts_match(&before, &after);
            assert_eq!(before.viewport, after.viewport);
            let drawn = drawn_label_position(&low_level, "Alpha");
            let center = layout.nodes[0].bounds.center();
            let mapped = before
                .viewport
                .diagram_to_canvas(f64::from(center.x), f64::from(center.y));
            assert!((mapped.0 - drawn.0).abs() < 0.0001);
            assert!((mapped.1 - drawn.1).abs() < 0.0001);
        }
    }

    #[test]
    fn scene_viewport_maps_drawn_coordinates_with_nonzero_origin_and_padding() {
        let (ir, layout) = selection_fixture();
        let scene = fm_layout::build_render_scene(&ir, &layout);
        assert!(scene.bounds.x < 0.0 && scene.bounds.y < 0.0);
        let center = layout.nodes[0].bounds.center();
        for auto_fit in [false, true] {
            let config = CanvasRenderConfig {
                auto_fit,
                padding: 17.0,
                ..Default::default()
            };
            let mut context = MockCanvas2dContext::new(240.0, 160.0);
            let result = render_scene_to_canvas(&scene, &mut context, &config);
            let drawn = drawn_label_position(&context, "Alpha");
            let mapped = result
                .viewport
                .diagram_to_canvas(f64::from(center.x), f64::from(center.y));
            assert!(
                (mapped.0 - drawn.0).abs() < 0.0001,
                "{auto_fit}: {mapped:?} != {drawn:?}"
            );
            assert!(
                (mapped.1 - drawn.1).abs() < 0.0001,
                "{auto_fit}: {mapped:?} != {drawn:?}"
            );

            let mut direct = MockCanvas2dContext::new(240.0, 160.0);
            let direct_result = Canvas2dRenderer::new(config).render_scene(&scene, &mut direct);
            assert_eq!(direct.operations(), context.operations());
            assert_eq!(direct_result.viewport, result.viewport);
        }
    }

    #[test]
    fn treemap_viewport_tracks_measured_titles_and_shifted_tiles() {
        let ir = fm_parser::parse(
            "---\ntitle: Capacity by team\n---\ntreemap\n\"Platform\"\n    \"Compute\": 120\n    \"Storage\": 80\n",
        )
        .ir;
        assert_eq!(ir.diagram_type, DiagramType::Treemap);
        for (origin_x, origin_y) in [(0.0, 0.0), (-140.0, 85.0)] {
            let mut layout = layout_diagram(&ir);
            layout.bounds.x += origin_x;
            layout.bounds.y += origin_y;
            for tile in &mut layout.extensions.treemap_tiles {
                tile.bounds.x += origin_x;
                tile.bounds.y += origin_y;
            }
            for auto_fit in [false, true] {
                let config = CanvasRenderConfig {
                    auto_fit,
                    padding: 17.0,
                    font_size: 28.0,
                    ..Default::default()
                };
                let chart =
                    fm_layout::TreemapChartLayout::new(&ir, &layout, &config.font_metrics());
                assert!(
                    chart.bounds.y < layout.bounds.y,
                    "title expands the measured frame"
                );
                let mut context = MockCanvas2dContext::new(600.0, 400.0);
                let result = render_to_canvas_with_layout(&ir, &layout, &mut context, &config);
                let mut checked = 0;
                for block in &chart.text {
                    for (label, point) in block.rows() {
                        if label != "Capacity by team" && label != "Compute" {
                            continue;
                        }
                        let drawn = drawn_label_position(&context, label);
                        let mapped = result
                            .viewport
                            .diagram_to_canvas(f64::from(point.x), f64::from(point.y));
                        assert!(
                            (mapped.0 - drawn.0).abs() < 0.0001,
                            "{label}: {mapped:?} != {drawn:?}"
                        );
                        assert!(
                            (mapped.1 - drawn.1).abs() < 0.0001,
                            "{label}: {mapped:?} != {drawn:?}"
                        );
                        checked += 1;
                    }
                }
                assert_eq!(checked, 2, "check both chart title and quantitative tile");
            }
        }
    }

    #[test]
    fn pie_viewport_picks_measured_legend_with_reserved_layout_margins() {
        let mut ir = fm_parser::parse("pie\n title Investment\n \"Alpha\": 8\n \"Beta\": 2\n").ir;
        assert_eq!(ir.nodes.len(), 2);
        ir.nodes[0].interaction_mut().tooltip = Some(String::from("Alpha details"));
        for font_size in [15.0, 30.0] {
            for auto_fit in [false, true] {
                let config = CanvasRenderConfig {
                    auto_fit,
                    font_size,
                    padding: 17.0,
                    ..Default::default()
                };
                // Retained selection uses layout boxes: recompute them with the render font
                // when typography changes, just as CanvasSession's config contract requires.
                let mut layout = fm_layout::layout_diagram_with_config(
                    &ir,
                    fm_layout::LayoutConfig {
                        font_metrics: Some(config.font_metrics()),
                        ..Default::default()
                    },
                );
                // A host can reserve margins around a precomputed layout. The chart renderer
                // fits its own measured composition, so this unused frame must not move picking.
                layout.bounds.x -= 70.0;
                layout.bounds.y -= 45.0;
                layout.bounds.width += 140.0;
                layout.bounds.height += 90.0;
                let mut context = MockCanvas2dContext::new(600.0, 400.0);
                let result = render_to_canvas_with_layout(&ir, &layout, &mut context, &config);
                let (x, y) = drawn_label_position(&context, "Alpha");
                let mut selection = NodeSelection::default();
                assert!(selection.select_at_canvas(&ir, &layout, &result.viewport, x, y));
                assert_eq!(selection.selected_node_id(), Some(ir.nodes[0].id.as_str()));
                let (diagram_x, diagram_y) = result.viewport.canvas_to_diagram(x, y);
                let region = hit_test(&result.hit_regions, diagram_x as f32, diagram_y as f32)
                    .expect("the painted legend retains its tooltip hit target");
                assert_eq!(region.node_index, 0);
                assert_eq!(region.tooltip.as_deref(), Some("Alpha details"));
                assert_eq!(region.bounds, layout.nodes[0].bounds);
            }
        }
    }

    #[test]
    fn scene_affine_groups_transform_paths_text_and_clips_before_viewport_normalization() {
        use fm_layout::{
            FillStyle, MarkerKind, PathCmd, RenderClip, RenderGroup, RenderItem, RenderPath,
            RenderRect, RenderSource, RenderText, RenderTransform, StrokeStyle,
        };

        let text = |label: &str, x, y| {
            RenderItem::Text(RenderText {
                source: RenderSource::Diagram,
                text: label.to_owned(),
                x,
                y,
                font_size: 12.0,
                font: fm_layout::RenderFont::default(),
                align: fm_layout::TextAlign::Start,
                baseline: fm_layout::TextBaseline::Middle,
                fill: FillStyle::Solid {
                    color: String::from("#000000"),
                    opacity: 1.0,
                },
            })
        };
        // Independently worked-out world coordinates: child maps (x,y) to
        // (sx*x + y/2 + 4, y-3); parent then maps (u,v) to (10-3*v, 20+2*u).
        // Include a reflection and a singular matrix: composing scenes needs no inversion.
        for (scale_x, expected) in [
            (1.0, [(7.0, 36.0), (-5.0, 48.0), (13.0, 32.0), (1.0, 42.0)]),
            (-1.0, [(7.0, 28.0), (-5.0, 24.0), (13.0, 28.0), (1.0, 26.0)]),
            (0.0, [(7.0, 32.0), (-5.0, 36.0), (13.0, 30.0), (1.0, 34.0)]),
        ] {
            let mut child = RenderGroup::new(Some(String::from("child")));
            child.transform = Some(RenderTransform::Matrix {
                a: scale_x,
                b: 0.0,
                c: 0.5,
                d: 1.0,
                e: 4.0,
                f: -3.0,
            });
            child.clip = Some(RenderClip::Rect(RenderRect {
                x: 1.0,
                y: 2.0,
                width: 3.0,
                height: 4.0,
            }));
            child.children = vec![
                RenderItem::Path(RenderPath {
                    source: RenderSource::Diagram,
                    commands: vec![
                        PathCmd::MoveTo { x: 2.0, y: 4.0 },
                        PathCmd::LineTo { x: 6.0, y: 8.0 },
                    ],
                    fill: None,
                    stroke: Some(StrokeStyle::solid("#000000", 1.0)),
                    marker_start: MarkerKind::None,
                    marker_end: MarkerKind::None,
                }),
                text("Nested", 2.0, 4.0),
            ];
            let mut parent = RenderGroup::new(Some(String::from("parent")));
            parent.transform = Some(RenderTransform::Matrix {
                a: 0.0,
                b: 2.0,
                c: -3.0,
                d: 0.0,
                e: 10.0,
                f: 20.0,
            });
            parent.children = vec![RenderItem::Group(child), text("Parent", 5.0, -2.0)];
            let mut root = RenderGroup::new(Some(String::from("root")));
            root.children = vec![RenderItem::Group(parent), text("Root", -8.0, 7.0)];
            let scene = RenderScene {
                background: None,
                bounds: RenderRect {
                    x: -40.0,
                    y: -30.0,
                    width: 200.0,
                    height: 120.0,
                },
                root,
            };
            for auto_fit in [false, true] {
                let config = CanvasRenderConfig {
                    auto_fit,
                    padding: 10.0,
                    ..Default::default()
                };
                let mut context = MockCanvas2dContext::new(120.0, 100.0);
                render_scene_to_canvas(&scene, &mut context, &config);
                // Fit is constrained by width: (120-20)/200 = 1/2. Its normalized
                // offset is (30,35); an unfitted frame has scale 1 and offset (50,40).
                let project = |(x, y): (f64, f64)| {
                    if auto_fit {
                        (x * 0.5 + 30.0, y * 0.5 + 35.0)
                    } else {
                        (x + 50.0, y + 40.0)
                    }
                };
                let assert_point = |actual: (f64, f64), expected: (f64, f64)| {
                    assert!(
                        (actual.0 - expected.0).abs() < 0.0001
                            && (actual.1 - expected.1).abs() < 0.0001,
                        "{actual:?} != {expected:?} (auto_fit={auto_fit}, scale_x={scale_x})"
                    );
                };
                assert_point(
                    drawn_label_position(&context, "Nested"),
                    project(expected[0]),
                );
                assert_point(
                    drawn_label_position(&context, "Parent"),
                    project((16.0, 30.0)),
                );
                assert_point(drawn_label_position(&context, "Root"), project((-8.0, 7.0)));
                let path = drawn_positions(&context, |operation| match operation {
                    DrawOperation::MoveTo(x, y) | DrawOperation::LineTo(x, y) => Some((*x, *y)),
                    _ => None,
                });
                assert_eq!(path.len(), 2);
                assert_point(path[0], project(expected[0]));
                assert_point(path[1], project(expected[1]));
                let clip_start = drawn_positions(&context, |operation| match operation {
                    DrawOperation::Rect(x, y, _, _) => Some((*x, *y)),
                    _ => None,
                });
                let clip_end = drawn_positions(&context, |operation| match operation {
                    DrawOperation::Rect(x, y, w, h) => Some((x + w, y + h)),
                    _ => None,
                });
                assert_eq!(clip_start.len(), 1);
                assert_eq!(clip_end.len(), 1);
                assert_point(clip_start[0], project(expected[2]));
                assert_point(clip_end[0], project(expected[3]));
                assert!(context.operations().windows(2).any(|pair| {
                    matches!(pair, [DrawOperation::Rect(..), DrawOperation::Clip])
                }));
            }
        }
    }

    #[test]
    fn scene_identity_matrix_preserves_the_drawing_stream() {
        let (ir, layout) = selection_fixture();
        let mut scene = fm_layout::build_render_scene(&ir, &layout);
        let config = CanvasRenderConfig::default();
        scene.root.transform = None;
        let mut plain = MockCanvas2dContext::new(240.0, 160.0);
        let plain_result = render_scene_to_canvas(&scene, &mut plain, &config);
        scene.root.transform = Some(fm_layout::RenderTransform::Matrix {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: 0.0,
            f: 0.0,
        });
        let mut identity = MockCanvas2dContext::new(240.0, 160.0);
        let identity_result = render_scene_to_canvas(&scene, &mut identity, &config);
        assert_eq!(identity.operations(), plain.operations());
        assert_eq!(identity_result.viewport, plain_result.viewport);
        assert_eq!(identity_result.draw_calls, plain_result.draw_calls);
    }

    #[test]
    fn overlay_width_and_gap_stay_in_pixels_after_pan_and_zoom() {
        let (ir, layout) = selection_fixture();
        let mut selection = NodeSelection::default();
        selection.select_node(&ir, &layout, "A");
        for zoom in [0.25, 2.0, 8.0] {
            let viewport = Viewport {
                offset_x: 100.0,
                offset_y: 200.0,
                zoom,
                device_pixel_ratio: 2.0,
                ..Viewport::default()
            };
            let mut context = MockCanvas2dContext::new(800.0, 600.0);
            assert_eq!(
                draw_selection_overlay(
                    &ir,
                    &layout,
                    &mut context,
                    &viewport,
                    &selection,
                    &CanvasSelectionStyle::default(),
                ),
                2
            );
            assert!(context.operations().contains(&DrawOperation::StrokeRect(
                100.0 - 80.0 * zoom - 6.0,
                200.0 - 20.0 * zoom - 6.0,
                40.0 * zoom + 12.0,
                30.0 * zoom + 12.0,
            )));
            let widths: Vec<_> = context
                .operations()
                .iter()
                .filter_map(|op| match op {
                    DrawOperation::SetLineWidth(width) => Some(*width),
                    _ => None,
                })
                .collect();
            assert_eq!(widths, vec![6.0, 2.0]);
        }
    }

    #[test]
    fn rendering_reconciles_removed_selection_without_a_ghost_ring() {
        let (ir, layout) = selection_fixture();
        let mut selection = NodeSelection::default();
        selection.select_node(&ir, &layout, "A");
        let replacement = fm_parser::parse("flowchart LR\n B[Beta]\n").ir;
        let replacement_layout = layout_diagram(&replacement);
        let config = CanvasRenderConfig::default();
        let mut context = MockCanvas2dContext::new(800.0, 600.0);
        let actual = render_to_canvas_with_selection(
            &replacement,
            &replacement_layout,
            &mut context,
            &config,
            &mut selection,
            &CanvasSelectionStyle::default(),
        );
        let mut base = MockCanvas2dContext::new(800.0, 600.0);
        let expected =
            render_to_canvas_with_layout(&replacement, &replacement_layout, &mut base, &config);
        assert_eq!(selection.selected_node_id(), None);
        assert_eq!(context.operations(), base.operations());
        assert_eq!(actual.draw_calls, expected.draw_calls);
    }

    #[test]
    fn invalid_overlay_geometry_and_style_emit_no_operations() {
        let (ir, layout) = selection_fixture();
        let mut selection = NodeSelection::default();
        selection.select_node(&ir, &layout, "A");
        for invalid in [f64::NAN, f64::INFINITY, -1.0] {
            for field in 0..3 {
                let mut style = CanvasSelectionStyle::default();
                match field {
                    0 => style.line_width = invalid,
                    1 => style.halo_width = invalid,
                    _ => style.padding = invalid,
                }
                let mut context = MockCanvas2dContext::new(800.0, 600.0);
                assert_eq!(
                    draw_selection_overlay(
                        &ir,
                        &layout,
                        &mut context,
                        &Viewport::default(),
                        &selection,
                        &style,
                    ),
                    0
                );
                assert!(context.operations().is_empty());
            }
        }
        for zoom in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MAX] {
            let viewport = Viewport {
                zoom,
                ..Viewport::default()
            };
            let mut context = MockCanvas2dContext::new(800.0, 600.0);
            assert_eq!(
                draw_selection_overlay(
                    &ir,
                    &layout,
                    &mut context,
                    &viewport,
                    &selection,
                    &CanvasSelectionStyle::default(),
                ),
                0
            );
            assert!(context.operations().is_empty());
        }
        assert_eq!(selection.selected_node_id(), Some("A"));
    }

    #[test]
    fn selection_keeps_link_callback_and_tooltip_metadata() {
        let (mut ir, layout) = selection_fixture();
        // Supply an authored interaction and enable its node URL so this checks preservation
        // through selection independently of the default-disabled link policy.
        let interaction = ir.nodes[0].interaction_mut();
        interaction.href = Some(String::from("https://example.com/alpha"));
        interaction.callback = Some(String::from("inspectAlpha"));
        interaction.tooltip = Some(String::from("Read Alpha"));
        interaction.link_target = Some(String::from("_self"));
        let config = CanvasRenderConfig {
            link_mode: fm_core::MermaidLinkMode::Inline,
            ..CanvasRenderConfig::default()
        };
        let mut selection = NodeSelection::default();
        selection.select_node(&ir, &layout, "A");
        let mut context = MockCanvas2dContext::new(800.0, 600.0);
        let result = render_to_canvas_with_selection(
            &ir,
            &layout,
            &mut context,
            &config,
            &mut selection,
            &CanvasSelectionStyle::default(),
        );
        assert_eq!(result.hit_regions.len(), 1);
        let region = &result.hit_regions[0];
        assert_eq!(region.href.as_deref(), Some("https://example.com/alpha"));
        assert_eq!(region.callback.as_deref(), Some("inspectAlpha"));
        assert_eq!(region.tooltip.as_deref(), Some("Read Alpha"));
        assert_eq!(region.link_target.as_deref(), Some("_self"));
        assert_eq!(region.bounds, layout.nodes[0].bounds);

        // Exercise CanvasSession::set_selection_style, last_result, hit_test_interaction, and zoomed_hi_dpi_viewport (bd-2lcxg)
        let mut session = CanvasSession::default();
        session.set_selection_style(CanvasSelectionStyle {
            stroke: String::from("#10b981"),
            ..CanvasSelectionStyle::default()
        });
        session.set_diagram(
            ir,
            std::sync::Arc::new(layout),
            CanvasRenderConfig {
                auto_fit: false,
                padding: 10.0,
                ..config
            },
        );
        let mut session_ctx = MockCanvas2dContext::new(300.0, 200.0);
        let drawn = session.redraw(&mut session_ctx).expect("session redraw");
        let (cx, cy) = drawn.viewport.diagram_to_canvas(-60.0, -5.0);
        assert!(session.last_result([300.0, 200.0]).is_some());
        let hit = session
            .hit_test_interaction(cx, cy, [300.0, 200.0])
            .expect("hit interaction on A");
        assert_eq!(hit.href.as_deref(), Some("https://example.com/alpha"));

        let vp = zoomed_hi_dpi_viewport(800.0, 600.0, 2.0, 1.5, 400.0, 300.0);
        assert_eq!(vp.device_pixel_ratio, 2.0);
        assert!((vp.zoom - 1.5).abs() < 1e-6);
    }
}
