//! DOT edge styles reach Canvas and GPU drawing through the shared style contract.

use fm_render_canvas::{
    CanvasRenderConfig, DrawOperation, GpuMarkerKind, GpuRenderPlan, GpuTextSource,
    MockCanvas2dContext, render_scene_to_canvas, render_to_canvas_with_layout,
};

#[derive(Clone, Default)]
struct Paint {
    stroke: String,
    width: f64,
    dash: Vec<f64>,
}

fn strokes(ops: &[DrawOperation], color: &str) -> Vec<Paint> {
    let mut paint = Paint::default();
    let mut stack = Vec::new();
    let mut strokes = Vec::new();
    for operation in ops {
        match operation {
            DrawOperation::Save => stack.push(paint.clone()),
            DrawOperation::Restore => paint = stack.pop().unwrap_or_default(),
            DrawOperation::SetStrokeStyle(color) => paint.stroke.clone_from(color),
            DrawOperation::SetLineWidth(width) => paint.width = *width,
            DrawOperation::SetLineDash(dash) => paint.dash.clone_from(dash),
            DrawOperation::Stroke if paint.stroke == color => strokes.push(paint.clone()),
            _ => {}
        }
    }
    strokes
}

/// Record filled paths of one color, retaining circle centers independently of the renderer's
/// marker metadata. A hollow circle's outline must not count as a filled DOT dot.
fn fills(ops: &[DrawOperation], color: &str) -> Vec<Option<[f64; 3]>> {
    let mut fill = String::new();
    let mut stack = Vec::new();
    let mut circle = None;
    let mut fills = Vec::new();
    for operation in ops {
        match operation {
            DrawOperation::Save => stack.push(fill.clone()),
            DrawOperation::Restore => fill = stack.pop().unwrap_or_default(),
            DrawOperation::SetFillStyle(color) => fill.clone_from(color),
            DrawOperation::BeginPath => circle = None,
            DrawOperation::Arc(x, y, radius, ..) => circle = Some([*x, *y, *radius]),
            DrawOperation::Fill if fill == color => fills.push(circle),
            _ => {}
        }
    }
    fills
}

#[test]
fn dot_authored_endpoints_keep_shapes_directions_and_paint_across_canvas_and_gpu() {
    use GpuMarkerKind as K;

    for (attributes, markers) in [
        ("dir=back", [Some(K::Arrow), None]),
        ("dir=none", [None, None]),
        ("dir=both", [Some(K::Arrow), Some(K::Arrow)]),
        ("dir=forward,arrowhead=none", [None, None]),
        (
            "dir=both,arrowtail=dot,arrowhead=odiamond",
            [Some(K::Circle), Some(K::DiamondOpen)],
        ),
        (
            "dir=both,arrowtail=empty,arrowhead=diamond",
            [Some(K::TriangleOpen), Some(K::Diamond)],
        ),
        (
            "dir=both,arrowtail=odiamond,arrowhead=dot",
            [Some(K::DiamondOpen), Some(K::Circle)],
        ),
    ] {
        for direction in ["LR", "RL"] {
            let parsed = fm_parser::parse(&format!(
                "digraph G {{ rankdir={direction}; A -> B [{attributes}, \
                 style=\"bold,dotted\",penwidth=7,color=\"#12345680\"]; }}"
            ));
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
            let ir = parsed.ir;
            let config = CanvasRenderConfig {
                auto_fit: false,
                padding: 0.0,
                node_fill: "#fedcba".to_owned(),
                ..Default::default()
            };
            let mut layout = fm_layout::layout_diagram(&ir);
            let points = &layout.edges[0].points;
            let endpoints = [points[0], *points.last().unwrap()];
            let start_segment = points.windows(2).find(|pair| pair[0] != pair[1]).unwrap();
            let end_segment = points.windows(2).rfind(|pair| pair[0] != pair[1]).unwrap();
            let tangents = [start_segment, end_segment].map(|pair| {
                let dx = pair[1].x - pair[0].x;
                let dy = pair[1].y - pair[0].y;
                let length = dx.hypot(dy);
                [dx / length, dy / length]
            });
            let expected: Vec<_> = markers
                .into_iter()
                .enumerate()
                .filter_map(|(slot, marker)| marker.map(|marker| (slot, marker)))
                .collect();
            let expected_fills = markers
                .into_iter()
                .flatten()
                .filter(|marker| matches!(marker, K::Arrow | K::Circle | K::Diamond))
                .count();

            // Internal cycle reversal must not replace authored markers or restyle the shaft.
            for reversed in [false, true] {
                layout.edges[0].reversed = reversed;
                let scene = fm_layout::build_render_scene(&ir, &layout);
                let context = format!("{attributes}, rankdir={direction}, reversed={reversed}");
                for plan in [
                    GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
                    GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
                ] {
                    assert_eq!(plan.arrowheads.len(), expected.len(), "{context}");
                    for (head, &(slot, kind)) in plan.arrowheads.iter().zip(&expected) {
                        assert_eq!(head.edge_index, 0, "{context}");
                        assert_eq!(head.kind, kind as u32, "{context}");
                        assert_eq!(
                            head.position,
                            [endpoints[slot].x, endpoints[slot].y],
                            "{context}"
                        );
                        assert_eq!(
                            head.color,
                            [18.0 / 255.0, 52.0 / 255.0, 86.0 / 255.0, 128.0 / 255.0],
                            "{context}"
                        );
                        if matches!(kind, K::Arrow | K::Circle | K::Diamond) {
                            assert_eq!(head.fill, head.color, "filled marker: {context}");
                        }
                        if matches!(
                            kind,
                            K::Arrow | K::TriangleOpen | K::Diamond | K::DiamondOpen
                        ) {
                            let sign = if slot == 0 { -1.0 } else { 1.0 };
                            assert!(
                                (head.angle.cos() - sign * tangents[slot][0]).abs() < 0.0001,
                                "{context}"
                            );
                            assert!(
                                (head.angle.sin() - sign * tangents[slot][1]).abs() < 0.0001,
                                "{context}"
                            );
                        }
                    }
                    let segments: Vec<_> = plan
                        .edge_segments
                        .iter()
                        .filter(|segment| segment.edge_index == 0)
                        .collect();
                    assert!(!segments.is_empty(), "{context}");
                    assert!(
                        segments
                            .iter()
                            .all(|segment| segment.width == 7.0 && segment.dash == [1.0, 3.0]),
                        "{context}"
                    );
                }

                let mut direct = MockCanvas2dContext::new(1200.0, 900.0);
                let mut from_scene = MockCanvas2dContext::new(1200.0, 900.0);
                render_to_canvas_with_layout(&ir, &layout, &mut direct, &config);
                render_scene_to_canvas(&scene, &mut from_scene, &config);
                for canvas in [&direct, &from_scene] {
                    let filled = fills(canvas.operations(), "#12345680");
                    assert_eq!(filled.len(), expected_fills, "{context}");
                    let circles: Vec<_> = filled.into_iter().flatten().collect();
                    let circle_slots: Vec<_> = expected
                        .iter()
                        .filter_map(|&(slot, kind)| (kind == K::Circle).then_some(slot))
                        .collect();
                    assert_eq!(circles.len(), circle_slots.len(), "{context}");
                    for (circle, slot) in circles.iter().zip(circle_slots) {
                        assert_eq!(circle[0], f64::from(endpoints[slot].x), "{context}");
                        assert_eq!(circle[1], f64::from(endpoints[slot].y), "{context}");
                        assert!(circle[2] > 0.0, "{context}");
                    }
                    assert!(
                        strokes(canvas.operations(), "#12345680")
                            .iter()
                            .any(|paint| paint.width == 7.0 && paint.dash == [1.0, 3.0]),
                        "{context}"
                    );
                }
            }
        }
    }
}

#[test]
fn mermaid_circle_markers_also_fill_with_their_connector_paint() {
    let ir = fm_parser::parse("flowchart LR\nA --o B\nlinkStyle 0 stroke:#12345680\n").ir;
    assert_eq!(ir.edges[0].endpoint_markers(), None);
    let config = CanvasRenderConfig {
        auto_fit: false,
        padding: 0.0,
        node_fill: "#fedcba".to_owned(),
        ..Default::default()
    };
    let layout = fm_layout::layout_diagram(&ir);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    for plan in [
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
        GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
    ] {
        assert_eq!(plan.arrowheads.len(), 1);
        assert_eq!(plan.arrowheads[0].kind, GpuMarkerKind::Circle as u32);
        assert_eq!(plan.arrowheads[0].fill, plan.arrowheads[0].color);
    }
    let mut direct = MockCanvas2dContext::new(1200.0, 900.0);
    let mut from_scene = MockCanvas2dContext::new(1200.0, 900.0);
    render_to_canvas_with_layout(&ir, &layout, &mut direct, &config);
    render_scene_to_canvas(&scene, &mut from_scene, &config);
    for canvas in [&direct, &from_scene] {
        let filled = fills(canvas.operations(), "#12345680");
        assert_eq!(filled.len(), 1);
        assert!(filled[0].is_some(), "the colored fill must be a circle");
    }
}

#[test]
fn dot_combined_patterns_and_penwidth_reach_canvas_and_both_gpu_plans() {
    for (style, dash) in [("bold,dashed", [5.0_f32, 5.0]), ("dotted,bold", [1.0, 3.0])] {
        let ir = fm_parser::parse(&format!(
            "digraph G {{ A -> B [style=\"{style}\", penwidth=7, color=\"#123456\"]; }}"
        ))
        .ir;
        assert_eq!(ir.edges[0].arrow, fm_core::ArrowType::ThickArrow);
        let config = CanvasRenderConfig {
            auto_fit: false,
            ..Default::default()
        };
        let layout = fm_layout::layout_diagram(&ir);
        let scene = fm_layout::build_render_scene(&ir, &layout);
        let mut direct = MockCanvas2dContext::new(1200.0, 900.0);
        let mut from_scene = MockCanvas2dContext::new(1200.0, 900.0);
        render_to_canvas_with_layout(&ir, &layout, &mut direct, &config);
        render_scene_to_canvas(&scene, &mut from_scene, &config);
        for context in [&direct, &from_scene] {
            assert!(
                strokes(context.operations(), "#123456")
                    .iter()
                    .any(|paint| paint.width == 7.0 && paint.dash == dash.map(f64::from)),
                "{style}"
            );
        }
        for plan in [
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
        ] {
            let edges: Vec<_> = plan
                .edge_segments
                .iter()
                .filter(|edge| edge.edge_index == 0)
                .collect();
            assert!(!edges.is_empty());
            assert!(
                edges
                    .iter()
                    .all(|edge| edge.width == 7.0 && edge.dash == dash),
                "{style}"
            );
            assert!(plan.arrowheads.iter().any(|head| head.edge_index == 0));
        }
    }
}

#[test]
fn dot_invisible_edges_draw_no_canvas_or_gpu_geometry_or_labels_but_keep_layout() {
    let ir = fm_parser::parse(
        "digraph G { A -> B [style=\"invis,bold,dotted\", color=\"#fb0102\", \
         label=HiddenCaption, minlen=3]; B -> C [label=Shown]; }",
    )
    .ir;
    assert_eq!(ir.graph.edges.len(), 2);
    let config = CanvasRenderConfig {
        auto_fit: false,
        ..Default::default()
    };
    let layout = fm_layout::layout_diagram(&ir);
    assert!(layout.edges.iter().any(|edge| edge.edge_index == 0));
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let mut direct = MockCanvas2dContext::new(1200.0, 900.0);
    let mut from_scene = MockCanvas2dContext::new(1200.0, 900.0);
    render_to_canvas_with_layout(&ir, &layout, &mut direct, &config);
    render_scene_to_canvas(&scene, &mut from_scene, &config);
    for context in [&direct, &from_scene] {
        assert!(strokes(context.operations(), "#fb0102").is_empty());
        assert!(
            !context
                .operations()
                .iter()
                .any(|operation| matches!(operation,
            DrawOperation::FillText(text, ..) if text == "HiddenCaption"))
        );
        assert!(
            context
                .operations()
                .iter()
                .any(|operation| matches!(operation,
            DrawOperation::FillText(text, ..) if text == "Shown"))
        );
    }
    for plan in [
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
        GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
    ] {
        assert!(!plan.edge_segments.iter().any(|edge| edge.edge_index == 0));
        assert!(!plan.arrowheads.iter().any(|head| head.edge_index == 0));
        assert!(
            !plan
                .text_runs
                .iter()
                .any(|run| run.source == GpuTextSource::Edge && run.node_index == 0)
        );
        assert!(plan.edge_segments.iter().any(|edge| edge.edge_index == 1));
        assert!(
            plan.text_runs
                .iter()
                .any(|run| run.source == GpuTextSource::Edge && run.node_index == 1)
        );
    }
}

#[test]
fn dot_strict_updates_restore_visibility_and_clear_combined_dash_patterns() {
    let ir = fm_parser::parse(
        "strict digraph G { A -> B [style=\"bold,dotted\", color=\"#123456\", label=Restored]; \
         A -> B [style=invis]; A -> B [style=\"\"]; }",
    )
    .ir;
    let config = CanvasRenderConfig {
        auto_fit: false,
        ..Default::default()
    };
    let layout = fm_layout::layout_diagram(&ir);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let mut context = MockCanvas2dContext::new(1200.0, 900.0);
    render_to_canvas_with_layout(&ir, &layout, &mut context, &config);
    let painted = strokes(context.operations(), "#123456");
    assert!(!painted.is_empty());
    assert!(painted.iter().all(|paint| paint.dash.is_empty()));
    for plan in [
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
        GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
    ] {
        let edges: Vec<_> = plan
            .edge_segments
            .iter()
            .filter(|edge| edge.edge_index == 0)
            .collect();
        assert!(!edges.is_empty());
        assert!(edges.iter().all(|edge| edge.dash == [0.0, 0.0]));
        assert!(plan.arrowheads.iter().any(|head| head.edge_index == 0));
    }
}
