//! Invisible DOT nodes remain routing anchors without paint or browser interaction.

use fm_core::MermaidDiagramIr;
use fm_layout::{RenderGroup, RenderItem, RenderSource};
use fm_render_canvas::{
    Canvas2dRenderer, CanvasRenderConfig, DrawOperation, GpuRenderPlan, GpuTextSource,
    MockCanvas2dContext, NodeSelection, NodeSelectionSet, SelectionMode, hit_regions,
};

fn assert_no_node_source(group: &RenderGroup, hidden: usize) {
    assert_ne!(group.source, RenderSource::Node(hidden));
    for child in &group.children {
        match child {
            RenderItem::Group(group) => assert_no_node_source(group, hidden),
            RenderItem::Path(path) => assert_ne!(path.source, RenderSource::Node(hidden)),
            RenderItem::Text(text) => assert_ne!(text.source, RenderSource::Node(hidden)),
        }
    }
}

fn fixture() -> (MermaidDiagramIr, usize) {
    let mut ir = fm_parser::parse(
        r##"digraph {
            rankdir=LR;
            Shown [label="Visible"];
            Hidden [label="SecretCaption", style="filled,invis,bold,dotted",
                    fillcolor="#ed1705", color="#a021ff"];
            Shown -> Hidden [label="Connection"];
        }"##,
    )
    .ir;
    let hidden = ir.nodes.iter().position(|node| node.id == "Hidden").unwrap();
    let interaction = ir.nodes[hidden].interaction_mut();
    interaction.icon = Some(String::from("fa:fa-server"));
    interaction.href = Some(String::from("https://example.com/secret"));
    interaction.tooltip = Some(String::from("SecretTooltip"));
    ir.nodes[0].interaction_mut().href = Some(String::from("https://example.com/visible"));
    (ir, hidden)
}

#[test]
fn hidden_nodes_keep_geometry_but_emit_no_canvas_scene_gpu_or_selection_content() {
    let (ir, hidden) = fixture();
    let config = CanvasRenderConfig::default();
    let layout = fm_layout::layout_diagram(&ir);
    assert_eq!(ir.nodes.len(), 2);
    assert_eq!(ir.graph.edges.len(), 1);
    assert_eq!(layout.nodes.len(), 2);
    assert_eq!(layout.edges.len(), 1);
    let hidden_box = layout.nodes.iter().find(|node| node.node_index == hidden).unwrap();
    assert!(hidden_box.bounds.width > 0.0 && hidden_box.bounds.height > 0.0);

    let scene = fm_layout::build_render_scene(&ir, &layout);
    assert_no_node_source(&scene.root, hidden);
    for from_scene in [false, true] {
        let mut renderer = Canvas2dRenderer::new(config.clone());
        let mut context = MockCanvas2dContext::new(1200.0, 600.0);
        if from_scene {
            renderer.render_scene(&scene, &mut context);
        } else {
            renderer.render(&layout, &ir, &mut context);
        }
        let drawn: Vec<_> = context.operations().iter().filter_map(|operation| {
            if let DrawOperation::FillText(text, _, _) = operation { Some(text.as_str()) } else { None }
        }).collect();
        assert!(drawn.iter().any(|text| text.contains("Visible")), "{drawn:?}");
        assert!(drawn.iter().any(|text| text.contains("Connection")), "{drawn:?}");
        assert!(!drawn.iter().any(|text| text.contains("Secret")), "{drawn:?}");
        assert!(!context.operations().iter().any(|operation| matches!(
            operation,
            DrawOperation::SetFillStyle(color) | DrawOperation::SetStrokeStyle(color)
                if color == "#ed1705" || color == "#a021ff"
        )));
    }

    for plan in [
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
        GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
    ] {
        assert!(plan.node_instances.iter().any(|node| node.node_index == 0));
        assert!(!plan.node_instances.iter().any(|node| node.node_index as usize == hidden));
        assert!(!plan.node_border_segments.iter().any(|segment| segment.edge_index as usize == hidden));
        assert!(!plan.text_runs.iter().any(|run| {
            run.source == GpuTextSource::Node && run.node_index as usize == hidden
        }));
        assert!(!plan.edge_segments.is_empty());
        assert!(!plan.arrowheads.is_empty());
        assert!(plan.text_runs.iter().any(|run| run.source == GpuTextSource::Edge));
    }
    let regions = hit_regions(&ir, &layout);
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0].node_id, "Shown");
    let mut selection = NodeSelection::default();
    assert!(!selection.select_node(&ir, &layout, "Hidden"));
    let mut multiple = NodeSelectionSet::default();
    assert!(!multiple.select_node(&ir, &layout, "Hidden", SelectionMode::Replace));

    let mut visible = ir.clone();
    visible.nodes[hidden].hidden = false;
    assert!(selection.select_node(&visible, &layout, "Hidden"));
    assert!(selection.reconcile(&ir, &layout));
    let mut control = MockCanvas2dContext::new(1200.0, 600.0);
    Canvas2dRenderer::new(config).render(&layout, &visible, &mut control);
    assert!(control.operations().iter().any(|operation| matches!(
        operation, DrawOperation::FillText(text, _, _) if text.contains("SecretCaption")
    )));
}

#[test]
fn imported_node_weight_and_patterns_reach_actual_canvas_and_gpu_border_draws() {
    for (style, width, expected_dash) in [
        ("bold,dashed", 2.0, vec![5.0, 5.0]),
        ("dotted,bold", 2.0, vec![1.0, 3.0]),
        ("solid", 1.5, vec![]),
    ] {
        let ir = fm_parser::parse(&format!(
            r##"digraph {{ A [label="Visible", shape=box, style="{style}", color="#123456"]; }}"##
        )).ir;
        let config = CanvasRenderConfig::default();
        let layout = fm_layout::layout_diagram(&ir);
        let scene = fm_layout::build_render_scene(&ir, &layout);
        for from_scene in [false, true] {
            let mut context = MockCanvas2dContext::new(600.0, 400.0);
            let mut renderer = Canvas2dRenderer::new(config.clone());
            if from_scene {
                renderer.render_scene(&scene, &mut context);
            } else {
                renderer.render(&layout, &ir, &mut context);
            }
            let mut current_width = 0.0;
            let mut current_dash = Vec::new();
            let mut matched = false;
            for operation in context.operations() {
                match operation {
                    DrawOperation::SetLineWidth(value) => current_width = *value,
                    DrawOperation::SetLineDash(value) => current_dash.clone_from(value),
                    DrawOperation::Stroke => {
                        if (current_width - width).abs() < 0.001 && current_dash == expected_dash {
                            matched = true;
                        }
                    }
                    _ => {}
                }
            }
            assert!(matched, "{style}: no matching Canvas border draw (scene={from_scene})");
        }
        let plan = GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config);
        assert!(!plan.node_instances.is_empty());
        if expected_dash.is_empty() {
            assert!(plan.node_instances.iter().any(|node| {
                node.node_index == 0 && (f64::from(node.stroke_width) - width).abs() < 0.001
            }));
        } else {
            assert!(plan.node_instances.iter().all(|node| node.stroke_width == 0.0));
            assert!(!plan.node_border_segments.is_empty());
            assert!(plan.node_border_segments.iter().all(|segment| {
                (f64::from(segment.width) - width).abs() < 0.001
                    && segment.dash == [expected_dash[0] as f32, expected_dash[1] as f32]
            }));
        }
    }
}
