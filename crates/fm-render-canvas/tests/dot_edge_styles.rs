//! DOT edge styles reach Canvas and GPU drawing through the shared style contract.

use fm_render_canvas::{
    CanvasRenderConfig, DrawOperation, GpuRenderPlan, GpuTextSource, MockCanvas2dContext,
    render_scene_to_canvas, render_to_canvas_with_layout,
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
