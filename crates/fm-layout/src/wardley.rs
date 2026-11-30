//! `wardley-beta` layout: every piece of the map at the position the pinned mermaid 11.15.0
//! `wardleyRenderer` gives it.
//!
//! A Wardley map has no layout freedom — the author places every component by evolution (x) and
//! visibility (y) — so this is a projection, not a search:
//!
//! - the canvas is `size [w, h]` or 900 × 600 with a 48px padding, the chart is the rectangle
//!   inside it, evolution runs left to right and visibility bottom to top;
//! - stages are captioned under the chart and divided by dashed lines (the frame cluster's
//!   dividers), at their declared END boundaries when every stage has one, else evenly;
//! - a pipeline's box spans its members ±15px at their visibility, 24px tall, and its parent's
//!   square is re-centred above the box, as upstream moves it;
//! - labels sit 8px right of and 8px above their dot (18px with a sourcing ring) unless the
//!   author's `label [dx, dy]` says otherwise; anchors are centred captions;
//! - links run between dots, shortened by each end's radius, and an evolution trend stops 8px
//!   short of its target.
//!
//! Everything is an ordinary node box, edge route, cluster or cluster divider, so every backend
//! draws the map without a family-specific branch.

use std::sync::Arc;

use fm_core::{
    FontMetrics, IrEndpoint, IrWardleyMarkKind as Kind, IrWardleyMeta, MermaidDiagramIr,
};

use crate::{
    DiagramLayout, LayoutClusterBox, LayoutClusterDivider, LayoutEdgePath, LayoutExtensions,
    LayoutNodeBox, LayoutPoint, LayoutRect, LayoutStats, LayoutTrace, TracedLayout,
    compute_edge_length_metrics, push_snapshot,
};

/// Upstream `wardley-beta.padding`.
const PADDING: f32 = 48.0;
/// Upstream `nodeRadius`; a pipeline parent's square is `1.6 ×` it.
const NODE_RADIUS: f32 = 6.0;
const SQUARE: f32 = NODE_RADIUS * 1.6;
/// Every backend fits a node label into its box minus 20 on each axis.
const LABEL_FIT_INSET: f32 = 20.0;

fn rect(x: f32, y: f32, width: f32, height: f32) -> LayoutRect {
    LayoutRect {
        x,
        y,
        width,
        height,
    }
}

/// Lay out a `wardley-beta` map.
#[must_use]
#[allow(clippy::too_many_lines)]
pub(crate) fn layout_diagram_wardley_traced(
    ir: &MermaidDiagramIr,
    metrics: &FontMetrics,
) -> TracedLayout {
    let mut trace = LayoutTrace::default();
    let empty = IrWardleyMeta {
        width: 900.0,
        height: 600.0,
        ..IrWardleyMeta::default()
    };
    let meta = ir.wardley_meta.as_deref().unwrap_or(&empty);
    let (width, height) = (
        meta.width.max(2.0 * PADDING + 1.0),
        meta.height.max(2.0 * PADDING + 1.0),
    );
    let chart_width = 2.0f32.mul_add(-PADDING, width);
    let chart_height = 2.0f32.mul_add(-PADDING, height);

    let mut positions: Vec<(f32, f32)> = meta
        .points
        .iter()
        .map(|p| {
            (
                (p.x / 100.0).mul_add(chart_width, PADDING),
                (p.y / 100.0).mul_add(-chart_height, height - PADDING),
            )
        })
        .collect();

    // Pipelines: the box around the members, and the parent's square re-centred above it.
    let mut clusters = Vec::with_capacity(meta.pipelines.len() + 1);
    let frame_span = ir
        .clusters
        .get(meta.frame_cluster)
        .map_or_else(Default::default, |c| c.span);
    clusters.push(LayoutClusterBox {
        cluster_index: meta.frame_cluster,
        span: frame_span,
        title: None,
        color: None,
        bounds: rect(PADDING, PADDING, chart_width, chart_height),
    });
    for pipeline in &meta.pipelines {
        let mut span: Option<(f32, f32, f32)> = None;
        for &member in &pipeline.members {
            if let Some(&(x, y)) = positions.get(member) {
                span = Some(span.map_or((x, x, y), |(lo, hi, _)| (lo.min(x), hi.max(x), y)));
            }
        }
        let Some((lo, hi, y)) = span else {
            continue;
        };
        let box_height = NODE_RADIUS * 4.0;
        let top = y - box_height / 2.0;
        if let Some(parent) = positions.get_mut(pipeline.point) {
            *parent = (f32::midpoint(lo, hi), top - SQUARE / 6.0);
        }
        clusters.push(LayoutClusterBox {
            cluster_index: pipeline.cluster,
            span: ir
                .clusters
                .get(pipeline.cluster)
                .map_or_else(Default::default, |c| c.span),
            title: None,
            color: None,
            bounds: rect(lo - 15.0, top, hi - lo + 30.0, box_height),
        });
    }

    let text_size = |node: usize| {
        let metrics = ir.effective_node_font_metrics(node, metrics);
        ir.nodes.get(node).map_or_else(
            || metrics.estimate_dimensions(""),
            |node| metrics.estimate_dimensions(&ir.node_layout_text(node, &metrics)),
        )
    };
    let text_ink_height = |node: usize| {
        let (_, height) = text_size(node);
        let metrics = ir.effective_node_font_metrics(node, metrics);
        height - metrics.line_height_px() + metrics.font_size()
    };
    // A text box whose text is CENTRED on (cx, cy).
    let centred = |node: usize, cx: f32, cy: f32| {
        let (w, h) = text_size(node);
        let (w, h) = (w + LABEL_FIT_INSET, h + LABEL_FIT_INSET);
        rect(cx - w / 2.0, cy - h / 2.0, w, h)
    };
    let mut boxes: Vec<Option<LayoutRect>> = vec![None; ir.nodes.len()];
    // Where an edge meets a node, and how far short of that point it stops.
    let mut ends: Vec<Option<(f32, f32, f32)>> = vec![None; ir.nodes.len()];
    for mark in &meta.marks {
        let Some(&(px, py)) = positions.get(mark.point) else {
            continue;
        };
        let (x, y) = (px + mark.dx, py + mark.dy);
        let around = |r: f32| rect(x - r, y - r, 2.0 * r, 2.0 * r);
        let (bounds, end) = match mark.kind {
            Kind::Dot | Kind::Market => (around(NODE_RADIUS), Some(NODE_RADIUS)),
            Kind::Square => (
                around(SQUARE / 2.0),
                Some(SQUARE / std::f32::consts::SQRT_2),
            ),
            Kind::Ring => (around(NODE_RADIUS * 2.0), None),
            Kind::Annotation => (around(10.0), None),
            Kind::Inertia => (
                rect(x - 3.0, py - NODE_RADIUS, 6.0, NODE_RADIUS * 2.0),
                None,
            ),
            Kind::Ghost => (around(0.0), Some(0.0)),
            Kind::Target => (around(0.0), Some(NODE_RADIUS + 2.0)),
            // An anchor's caption is its link endpoint, at the anchor's own point.
            Kind::Caption => (centred(mark.node, x, y), Some(NODE_RADIUS)),
            Kind::Label => {
                let (w, h) = text_size(mark.node);
                let (w, h) = (w + LABEL_FIT_INSET, h + LABEL_FIT_INSET);
                // Keep the authored baseline at the same offset from the projected dot.
                let baseline_lift =
                    ir.effective_node_font_metrics(mark.node, metrics).font_size() / 3.0;
                (
                    rect(x - LABEL_FIT_INSET / 2.0, y - baseline_lift - h / 2.0, w, h),
                    None,
                )
            }
            Kind::AnnotationsBox => {
                let (w, h) = text_size(mark.node);
                let (w, h) = (w + LABEL_FIT_INSET + 20.0, h + LABEL_FIT_INSET);
                let bx = x.clamp(PADDING, (width - PADDING - w).max(PADDING));
                let by = y.clamp(PADDING, (height - PADDING - h).max(PADDING));
                (rect(bx, by, w, h), None)
            }
        };
        if let Some(slot) = boxes.get_mut(mark.node) {
            *slot = Some(bounds);
        }
        if let (Some(radius), Some(slot)) = (end, ends.get_mut(mark.node)) {
            *slot = Some(if mark.kind == Kind::Caption {
                (px, py, radius)
            } else {
                (x, y, radius)
            });
        }
    }

    // Stage captions stay centred on their declared intervals. Large fonts may need multiple
    // caption rows, but must never stretch the chart or move an author's component coordinates.
    let mut stage_rows: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut stage_heights: Vec<f32> = Vec::new();
    let mut stage_placements = Vec::with_capacity(meta.stages.len());
    let mut dividers = Vec::new();
    for (index, stage) in meta.stages.iter().enumerate() {
        let start_x = stage.start.mul_add(chart_width, PADDING);
        let end_x = stage.end.mul_add(chart_width, PADDING);
        let cx = f32::midpoint(start_x, end_x);
        let (text_width, _) = text_size(stage.node);
        let text_height = text_ink_height(stage.node);
        let (left, right) = (cx - text_width / 2.0, cx + text_width / 2.0);
        let row = stage_rows
            .iter()
            .position(|intervals| {
                intervals
                    .iter()
                    .all(|&(lo, hi)| right + 4.0 <= lo || left >= hi + 4.0)
            })
            .unwrap_or_else(|| {
                stage_rows.push(Vec::new());
                stage_heights.push(0.0);
                stage_rows.len() - 1
            });
        stage_rows[row].push((left, right));
        stage_heights[row] = stage_heights[row].max(text_height);
        stage_placements.push((stage.node, cx, row));
        if index > 0 {
            dividers.push(LayoutClusterDivider {
                cluster_index: meta.frame_cluster,
                start: LayoutPoint {
                    x: start_x,
                    y: PADDING,
                },
                end: LayoutPoint {
                    x: start_x,
                    y: height - PADDING,
                },
            });
        }
    }
    let mut stage_centres = Vec::with_capacity(stage_heights.len());
    let mut caption_bottom = height - PADDING;
    for (row, row_height) in stage_heights.iter().copied().enumerate() {
        let cy = if row == 0 {
            (height - PADDING / 1.5).max(caption_bottom + row_height / 2.0 + 4.0)
        } else {
            caption_bottom + row_height / 2.0 + 4.0
        };
        stage_centres.push(cy);
        caption_bottom = cy + row_height / 2.0;
    }
    for (node, cx, row) in stage_placements {
        if let Some(slot) = boxes.get_mut(node) {
            *slot = Some(centred(node, cx, stage_centres[row]));
        }
    }
    let [evolution, visibility] = meta.axis_nodes;
    if ir.nodes.len() > evolution.max(visibility) {
        boxes[evolution] = Some(centred(
            evolution,
            PADDING + chart_width / 2.0,
            (height - PADDING / 4.0)
                .max(caption_bottom + text_ink_height(evolution) / 2.0 + 4.0),
        ));
        // Upstream rotates this caption up the y axis; here it heads the axis, readable in every
        // backend, including the terminal.
        boxes[visibility] = Some(centred(visibility, PADDING, PADDING / 2.0));
    }
    push_snapshot(
        &mut trace,
        "wardley_marks",
        ir.nodes.len(),
        ir.edges.len(),
        0,
        0,
    );

    let nodes: Vec<LayoutNodeBox> = ir
        .nodes
        .iter()
        .enumerate()
        .map(|(node_index, node)| LayoutNodeBox {
            node_index,
            node_id: node.id.clone(),
            rank: 0,
            order: node_index,
            span: node.span_primary,
            bounds: boxes[node_index].unwrap_or_else(|| centred(node_index, PADDING, height)),
        })
        .collect();

    let centre_of = |endpoint: IrEndpoint| match endpoint {
        IrEndpoint::Node(node) => ends.get(node.0).copied().flatten().or_else(|| {
            nodes.get(node.0).map(|n| {
                let b = n.bounds;
                (b.x + b.width / 2.0, b.y + b.height / 2.0, 0.0)
            })
        }),
        _ => None,
    };
    let edges: Vec<LayoutEdgePath> = ir
        .edges
        .iter()
        .enumerate()
        .map(|(edge_index, edge)| {
            let points = match (centre_of(edge.from), centre_of(edge.to)) {
                (Some((x1, y1, r1)), Some((x2, y2, r2))) => {
                    let (dx, dy) = (x2 - x1, y2 - y1);
                    let length = dx.hypot(dy);
                    let (ux, uy) = if length > r1 + r2 {
                        (dx / length, dy / length)
                    } else {
                        (0.0, 0.0)
                    };
                    smallvec::smallvec![
                        LayoutPoint {
                            x: ux.mul_add(r1, x1),
                            y: uy.mul_add(r1, y1),
                        },
                        LayoutPoint {
                            x: ux.mul_add(-r2, x2),
                            y: uy.mul_add(-r2, y2),
                        },
                    ]
                }
                _ => smallvec::SmallVec::new(),
            };
            LayoutEdgePath {
                edge_index,
                span: edge.span,
                points,
                reversed: false,
                is_self_loop: false,
                parallel_offset: 0.0,
                bundle_count: 1,
                bundled: false,
            }
        })
        .collect();

    // The canvas, grown only if an author's label offset pushes text off it.
    let mut bounds = rect(0.0, 0.0, width, height);
    for node in &nodes {
        let b = node.bounds;
        let (x0, y0) = (bounds.x.min(b.x), bounds.y.min(b.y));
        let x1 = (bounds.x + bounds.width).max(b.x + b.width);
        let y1 = (bounds.y + bounds.height).max(b.y + b.height);
        bounds = rect(x0, y0, x1 - x0, y1 - y0);
    }
    let (total_edge_length, reversed_edge_total_length) = compute_edge_length_metrics(&edges);
    let stats = LayoutStats {
        node_count: ir.nodes.len(),
        edge_count: ir.edges.len(),
        total_edge_length,
        reversed_edge_total_length,
        phase_iterations: trace.snapshots.len(),
        ..LayoutStats::default()
    };
    TracedLayout {
        layout: Arc::new(DiagramLayout {
            nodes,
            clusters,
            cycle_clusters: Vec::new(),
            edges,
            bounds,
            stats,
            extensions: LayoutExtensions {
                cluster_dividers: dividers,
                ..LayoutExtensions::default()
            },
            dirty_regions: Vec::new(),
        }),
        trace,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_node_label_ref;

    fn layout(source: &str) -> (MermaidDiagramIr, DiagramLayout) {
        let ir = fm_parser::parse(source).ir;
        let traced = layout_diagram_wardley_traced(&ir, &FontMetrics::default_metrics());
        (ir, Arc::unwrap_or_clone(traced.layout))
    }

    fn centre(layout: &DiagramLayout, node: usize) -> (f32, f32) {
        let b = layout.nodes[node].bounds;
        (b.x + b.width / 2.0, b.y + b.height / 2.0)
    }

    fn node_labelled(ir: &MermaidDiagramIr, label: &str) -> usize {
        ir.nodes
            .iter()
            .position(|node| display_node_label_ref(ir, node) == label)
            .unwrap_or_else(|| panic!("no node labelled {label}"))
    }

    /// Visibility 0.95 / evolution 0.63 projects into the 900 × 600 chart exactly as upstream's
    /// `projectX` / `projectY` do, and the label sits 8px right of and 8px above the dot.
    #[test]
    fn components_project_onto_the_chart() {
        let (ir, layout) = layout(
            "wardley-beta\ncomponent Tea [0.95, 0.63]\ncomponent Cup [0.2, 0.1] label [-30, 12]\n",
        );
        let meta = ir.wardley_meta.as_deref().expect("meta");
        let dot = meta
            .marks
            .iter()
            .find(|m| m.kind == Kind::Dot)
            .expect("a dot")
            .node;
        let (x, y) = centre(&layout, dot);
        assert!((x - 0.63f32.mul_add(804.0, 48.0)).abs() < 0.01, "{x}");
        assert!((y - (552.0 - 0.95 * 504.0)).abs() < 0.01, "{y}");
        let label = layout.nodes[node_labelled(&ir, "Tea")].bounds;
        assert!((label.x + LABEL_FIT_INSET / 2.0 - (x + 8.0)).abs() < 0.01);
        assert!(
            label.y + label.height / 2.0 < y,
            "the label sits above its dot"
        );
        // An explicit offset moves the text start.
        let cup = layout.nodes[node_labelled(&ir, "Cup")].bounds;
        let cup_dot = 0.1f32.mul_add(804.0, 48.0);
        assert!((cup.x + LABEL_FIT_INSET / 2.0 - (cup_dot - 30.0)).abs() < 0.01);
        // The canvas is upstream's 900 × 600; only the bottom caption's invisible fit inset may
        // reach past it.
        assert_eq!((layout.bounds.x, layout.bounds.y), (0.0, 0.0));
        assert_eq!(layout.bounds.width, 900.0);
        assert!(
            (600.0..=600.0 + LABEL_FIT_INSET).contains(&layout.bounds.height),
            "{}",
            layout.bounds.height
        );
    }

    /// Four default stages divide the chart evenly; declared END boundaries move the dividers.
    #[test]
    fn stages_divide_the_chart() {
        let (_, even) = layout("wardley-beta\ncomponent A [0.5, 0.5]\n");
        let xs: Vec<f32> = even
            .extensions
            .cluster_dividers
            .iter()
            .map(|d| d.start.x)
            .collect();
        assert_eq!(xs, [249.0, 450.0, 651.0]);

        let (_, bounded) = layout(
            "wardley-beta\nevolution Genesis@0.1 -> Custom@0.4 -> Product@0.7 -> Commodity@1.0\n",
        );
        let xs: Vec<f32> = bounded
            .extensions
            .cluster_dividers
            .iter()
            .map(|d| (d.start.x * 10.0).round() / 10.0)
            .collect();
        assert_eq!(xs, [128.4, 369.6, 610.8]);
    }

    /// A link runs between the two dots, stopping at each one's edge; a trend stops 8px short of
    /// its target.
    #[test]
    fn links_and_trends_stop_at_their_ends() {
        let (ir, layout) = layout(
            "wardley-beta\ncomponent A [0.5, 0.2]\ncomponent B [0.5, 0.8]\nA -> B\nevolve A 0.9\n",
        );
        assert_eq!(layout.edges.len(), 2);
        let link = &layout.edges[0].points;
        let dot_x = 0.2f32.mul_add(804.0, 48.0);
        assert!((link[0].x - (dot_x + NODE_RADIUS)).abs() < 0.01, "{link:?}");
        let trend = &layout.edges[1].points;
        let target_x = 0.9f32.mul_add(804.0, 48.0);
        assert!((trend[1].x - (target_x - 8.0)).abs() < 0.01, "{trend:?}");
        assert_eq!(ir.edges[1].arrow, fm_core::ArrowType::DottedArrow);
    }

    /// A pipeline's box spans its members, and its parent's square is re-centred above the box.
    #[test]
    fn pipeline_parent_sits_above_its_box() {
        let (ir, layout) = layout(
            "wardley-beta\ncomponent Kettle [0.45, 0.57]\npipeline Kettle {\n  component Campfire [0.35]\n  component Electric [0.75]\n}\n",
        );
        let meta = ir.wardley_meta.as_deref().expect("meta");
        let square = meta
            .marks
            .iter()
            .find(|m| m.kind == Kind::Square)
            .expect("the parent is a square")
            .node;
        let pipeline_box = layout
            .clusters
            .iter()
            .find(|c| c.cluster_index == meta.pipelines[0].cluster)
            .expect("pipeline box")
            .bounds;
        let (lo, hi) = (0.35f32.mul_add(804.0, 48.0), 0.75f32.mul_add(804.0, 48.0));
        assert!((pipeline_box.x - (lo - 15.0)).abs() < 0.01);
        assert!((pipeline_box.width - (hi - lo + 30.0)).abs() < 0.01);
        let (sx, sy) = centre(&layout, square);
        assert!((sx - f32::midpoint(lo, hi)).abs() < 0.01);
        assert!(sy < pipeline_box.y, "the square sits above the box");
        // The members' evolution link is drawn, dashed.
        assert!(
            ir.edges
                .iter()
                .any(|e| e.arrow == fm_core::ArrowType::DottedLine)
        );
    }

    #[test]
    fn configured_fonts_resize_text_without_moving_the_authored_map() {
        let ir = fm_parser::parse(
            "wardley-beta\ncomponent Kettle [0.45, 0.57]\npipeline Kettle {\n\
               component Campfire [0.35]\n  component Electric [0.75]\n}\n\
             component Tea [0.9, 0.3]\nTea -> Kettle\n",
        )
        .ir;
        let original_labels = ir.labels.clone();
        let original_meta = ir.wardley_meta.clone();
        let normal = layout_diagram_wardley_traced(&ir, &FontMetrics::default_metrics());
        let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 36.0,
            line_height: 2.0,
            preset: fm_core::FontPreset::Monospace,
            ..Default::default()
        });
        let enlarged = layout_diagram_wardley_traced(&ir, &metrics);
        let meta = ir.wardley_meta.as_deref().expect("Wardley metadata");
        assert_eq!(normal.layout.clusters, enlarged.layout.clusters);
        assert_eq!(
            normal.layout.extensions.cluster_dividers,
            enlarged.layout.extensions.cluster_dividers
        );
        assert_eq!(normal.layout.edges, enlarged.layout.edges);
        for mark in &meta.marks {
            if matches!(
                mark.kind,
                Kind::Dot | Kind::Square | Kind::Ring | Kind::Market | Kind::Inertia
            ) {
                assert_eq!(
                    normal.layout.nodes[mark.node].bounds,
                    enlarged.layout.nodes[mark.node].bounds,
                    "font changes must not move or resize an authored map mark"
                );
            }
        }
        let tea = node_labelled(&ir, "Tea");
        assert!(
            enlarged.layout.nodes[tea].bounds.width > normal.layout.nodes[tea].bounds.width * 2.0
        );
        assert!(
            enlarged.layout.nodes[tea].bounds.height > normal.layout.nodes[tea].bounds.height
        );
        assert!(enlarged.layout.bounds.height > normal.layout.bounds.height);
        assert_eq!(
            enlarged.layout,
            layout_diagram_wardley_traced(&ir, &metrics).layout,
            "the same font configuration must lay out deterministically"
        );
        assert_eq!(ir.labels, original_labels);
        assert_eq!(ir.wardley_meta, original_meta);
    }

    #[test]
    fn an_authored_label_font_keeps_its_declared_baseline_and_text_start() {
        let mut ir = fm_parser::parse(
            "wardley-beta\ncomponent Service [0.6, 0.3] label [-30, 12]\n\
             component Database [0.4, 0.8]\nService -> Database\n",
        )
        .ir;
        let node = node_labelled(&ir, "Service");
        let untouched = node_labelled(&ir, "Database");
        let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 20.0,
            line_height: 1.8,
            ..Default::default()
        });
        let normal = layout_diagram_wardley_traced(&ir, &metrics);
        let style = ir.nodes[node]
            .inline_style
            .get_or_insert_with(|| Box::new(fm_core::parse_style_string("")));
        style.properties.insert("font-size".into(), "48px".into());
        style
            .properties
            .insert("font-family".into(), "monospace".into());
        let enlarged = layout_diagram_wardley_traced(&ir, &metrics);
        let old = normal.layout.nodes[node].bounds;
        let new = enlarged.layout.nodes[node].bounds;
        assert_eq!(
            old.x, new.x,
            "the author's horizontal text offset stays exact"
        );
        let old_baseline = old.y + old.height / 2.0 + metrics.font_size() / 3.0;
        let new_baseline = new.y + new.height / 2.0 + 48.0 / 3.0;
        assert!((old_baseline - new_baseline).abs() < 0.001);
        assert!(new.width > old.width * 2.0);
        assert!(new.height > old.height + metrics.line_height_px());
        assert_eq!(
            normal.layout.nodes[untouched].bounds,
            enlarged.layout.nodes[untouched].bounds
        );
        assert_eq!(normal.layout.edges, enlarged.layout.edges);
    }

    #[test]
    fn enlarged_stage_captions_get_separate_rows_below_the_fixed_chart() {
        let ir = fm_parser::parse("wardley-beta\ncomponent Tea [0.95, 0.63]\n").ir;
        let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 48.0,
            line_height: 1.8,
            preset: fm_core::FontPreset::Monospace,
            ..Default::default()
        });
        let traced = layout_diagram_wardley_traced(&ir, &metrics);
        let layout = &traced.layout;
        let meta = ir.wardley_meta.as_deref().expect("Wardley metadata");
        let ink = |node: usize| {
            let text = display_node_label_ref(&ir, &ir.nodes[node]);
            let (width, height) = metrics.estimate_dimensions(text);
            let height = height - metrics.line_height_px() + metrics.font_size();
            let (cx, cy) = centre(layout, node);
            rect(cx - width / 2.0, cy - height / 2.0, width, height)
        };
        let stages: Vec<_> = meta.stages.iter().map(|stage| ink(stage.node)).collect();
        assert!(
            stages.iter().any(|stage| stage.y > stages[0].y + 1.0),
            "large stage names must use more than one row"
        );
        for (index, a) in stages.iter().enumerate() {
            assert!(a.y >= meta.height - PADDING + 4.0 - 0.001);
            for b in stages.iter().skip(index + 1) {
                assert!(
                    a.x + a.width + 4.0 <= b.x + 0.001
                        || b.x + b.width + 4.0 <= a.x + 0.001
                        || a.y + a.height + 4.0 <= b.y + 0.001
                        || b.y + b.height + 4.0 <= a.y + 0.001,
                    "stage captions overlap: {a:?} {b:?}"
                );
            }
        }
        let evolution = ink(meta.axis_nodes[0]);
        for stage in &stages {
            assert!(evolution.y >= stage.y + stage.height + 4.0 - 0.001);
        }
        let frame = &layout.clusters[0].bounds;
        assert_eq!(*frame, rect(PADDING, PADDING, 804.0, 504.0));
        for node in &layout.nodes {
            let b = node.bounds;
            assert!(b.x >= layout.bounds.x && b.y >= layout.bounds.y);
            assert!(b.x + b.width <= layout.bounds.x + layout.bounds.width + 0.001);
            assert!(b.y + b.height <= layout.bounds.y + layout.bounds.height + 0.001);
        }
    }
}
