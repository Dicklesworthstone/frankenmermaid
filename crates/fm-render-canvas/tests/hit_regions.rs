//! bd-2u0.2: the canvas can finally express `click`, and it must agree with the SVG arm about which
//! nodes are interactive and what they carry.
//!
//! bd-bk7h established that `fm-render-canvas` referenced `href`, `callback` and `tooltip` NOWHERE,
//! so the whole `click` family was unreachable from any raster surface. These tests pin the export
//! that closes it, and they join to the SVG backend on `data-id` — the same node id the SVG puts on
//! its group — so a disagreement about which nodes are interactive fails rather than being invisible.

use fm_render_canvas::{hit_regions, hit_test};

fn plan(source: &str) -> (fm_core::MermaidDiagramIr, fm_layout::DiagramLayout) {
    let ir = fm_parser::parse(source).ir;
    let layout = fm_layout::layout_diagram(&ir);
    (ir, layout)
}

/// SAME-IR COMPARISON: every node the SVG decorates with a tooltip has a hit region carrying that
/// same text, joined on the node id both backends use.
#[test]
fn every_tooltip_the_svg_emits_has_a_hit_region_with_the_same_text() {
    let source = "flowchart LR\n  A[Alpha] --> B[Beta]\n  B --> C[Gamma]\n  \
                  click A \"https://example.com\" \"Alpha tip\"\n  \
                  click B call doThing() \"Beta tip\"\n";
    let (ir, layout) = plan(source);
    let regions = hit_regions(&ir, &layout);

    let svg = fm_render_svg::render_svg(&ir);

    // CONTROL ON THE REFERENCE ARM: if the SVG never emitted the tooltips, the `click` declarations
    // did not reach the IR and every assertion below would hold vacuously — which is precisely the
    // shape that let this field sit dead in three renderers until bd-bk7h measured it.
    for tip in ["Alpha tip", "Beta tip"] {
        assert!(
            svg.contains(&format!("title=\"{tip}\"")),
            "CONTROL FAILED: the SVG backend emitted no title={tip:?}, so `click` never reached the \
             IR and this fixture cannot compare the two backends"
        );
    }

    assert_eq!(
        regions.len(),
        2,
        "expected exactly the two interactive nodes, got {:?}",
        regions.iter().map(|r| &r.node_id).collect::<Vec<_>>()
    );

    let alpha = regions
        .iter()
        .find(|r| r.node_id == "A")
        .expect("node A is interactive in both backends");
    assert_eq!(alpha.tooltip.as_deref(), Some("Alpha tip"));
    assert_eq!(alpha.href.as_deref(), Some("https://example.com"));
    assert!(
        alpha.callback.is_none(),
        "A declared an href, not a callback"
    );

    let beta = regions
        .iter()
        .find(|r| r.node_id == "B")
        .expect("node B is interactive in both backends");
    assert_eq!(beta.tooltip.as_deref(), Some("Beta tip"));
    assert!(
        beta.callback.is_some(),
        "B declared `call doThing()` and the callback was dropped"
    );

    // C is NOT interactive, and must have no region. Without this the export could return a region
    // per node and every assertion above would still pass, while the host saw the whole diagram as
    // clickable.
    assert!(
        !regions.iter().any(|r| r.node_id == "C"),
        "a node with no `click` declaration was given a hit region"
    );
    assert!(
        !svg.contains("title=\"Gamma"),
        "CONTROL FAILED: the SVG gave C a tooltip, so C is not the negative case this assumes"
    );
}

/// THE RENDER RESULT CARRIES THE REGIONS, and they describe the layout that was actually drawn.
///
/// A host can call `hit_regions` itself — it is public — but nothing then stops it passing a layout
/// other than the one on screen, and the regions would sit where the nodes used to be. That is a
/// defect with no visible symptom until somebody clicks. Returning them from the render is what makes
/// the mismatch unrepresentable, so this asserts the coupling rather than the function.
#[test]
fn the_render_result_carries_regions_for_the_layout_it_drew() {
    let source =
        "flowchart LR\n  A[Alpha] --> B[Beta]\n  click A \"https://example.com\" \"tip\"\n";
    let (ir, layout) = plan(source);

    let mut ctx = fm_render_canvas::MockCanvas2dContext::new(1200.0, 800.0);
    let result = fm_render_canvas::render_to_canvas_with_layout(
        &ir,
        &layout,
        &mut ctx,
        &fm_render_canvas::CanvasRenderConfig {
            link_mode: fm_core::MermaidLinkMode::Inline,
            ..Default::default()
        },
    );

    // NON-VACUITY: the render must actually have drawn something, or "the regions match what was
    // drawn" is a statement about an empty picture.
    assert!(
        result.nodes_drawn > 0,
        "CONTROL FAILED: the renderer drew no nodes"
    );

    assert_eq!(
        result.hit_regions,
        hit_regions(&ir, &layout),
        "the result's regions differ from the ones this exact layout produces"
    );
    assert_eq!(result.hit_regions.len(), 1, "only A declared a click");
    assert_eq!(result.hit_regions[0].node_id, "A");
    assert_eq!(result.hit_regions[0].tooltip.as_deref(), Some("tip"));
}

/// THE WEBGPU PATH REPORTS THE SAME REGIONS AS THE CANVAS2D PATH, for the same IR.
///
/// Pixels cannot tell a host that the box at (x, y) carries a URL, so before this the GPU surface
/// had no way to surface `click` at all. The two backends must not disagree about which nodes are
/// interactive — a host that swapped renderers and got different clickable areas would be a defect
/// nobody would look for in the renderer.
///
/// Joined to the SVG arm as well, so all three agree rather than just the two raster ones.
#[cfg(feature = "webgpu")]
#[test]
fn the_webgpu_path_reports_the_same_regions_as_canvas_and_agrees_with_the_svg() {
    use fm_render_canvas::gpu_device::{
        DiagramPipelines, DiagramSource, GpuDevice, GpuDeviceError,
        render_diagram_with_interactions_blocking,
    };

    let source = "flowchart LR\n  A[Alpha] --> B[Beta]\n  B --> C[Gamma]\n  \
                  click A \"https://example.com\" \"Alpha tip\"\n";
    let (ir, layout) = plan(source);
    let config = fm_render_canvas::CanvasRenderConfig {
        link_mode: fm_core::MermaidLinkMode::Inline,
        ..Default::default()
    };
    let plan_gpu = fm_render_canvas::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);

    let gpu = match GpuDevice::headless() {
        Ok(gpu) => gpu,
        Err(GpuDeviceError::NoAdapter(why)) => {
            // Reported, never silent: a test that returns quietly on a GPU-less box is
            // indistinguishable from one that passed.
            eprintln!("[gpu] SKIPPED: no adapter ({why})");
            return;
        }
        Err(other) => panic!("wgpu present but unusable: {other}"),
    };

    let pipelines = DiagramPipelines::new(&gpu);
    let rendered = render_diagram_with_interactions_blocking(
        &gpu,
        &pipelines,
        DiagramSource {
            ir: &ir,
            layout: &layout,
            plan: &plan_gpu,
        },
        None,
        256,
        256,
    )
    .expect("render");

    // The GPU path and the free function must agree, and both must agree with what Canvas2D
    // returns from its own render — otherwise "the same diagram" means two different things.
    assert_eq!(rendered.hit_regions, hit_regions(&ir, &layout));

    let mut ctx = fm_render_canvas::MockCanvas2dContext::new(1200.0, 800.0);
    let canvas = fm_render_canvas::render_to_canvas_with_layout(&ir, &layout, &mut ctx, &config);
    assert_eq!(
        rendered.hit_regions, canvas.hit_regions,
        "the WebGPU and Canvas2D surfaces disagree about which nodes are clickable"
    );

    // And the SVG arm, joined on the id it publishes.
    let svg = fm_render_svg::render_svg(&ir);
    assert!(
        svg.contains("title=\"Alpha tip\""),
        "CONTROL FAILED: the SVG emitted no tooltip, so `click` never reached the IR"
    );
    assert_eq!(rendered.hit_regions.len(), 1);
    assert_eq!(rendered.hit_regions[0].node_id, "A");
}

/// A diagram with no `click` at all must export NO regions.
#[test]
fn a_diagram_without_click_exports_no_regions() {
    let (ir, layout) = plan("flowchart LR\n  A[Alpha] --> B[Beta]\n");
    assert!(
        !ir.nodes.is_empty(),
        "CONTROL FAILED: no nodes, so an empty region list proves nothing"
    );
    assert!(
        hit_regions(&ir, &layout).is_empty(),
        "a diagram with no interactions exported hit regions"
    );
}

#[test]
fn sequence_actor_menus_reach_raster_regions_without_a_click_directive() {
    let (ir, layout) = plan(
        "sequenceDiagram\nparticipant A as Alpha\nparticipant B as Beta\n\
         A->>B: request\nlink A: Docs @ https://example.com/docs\n\
         links A: {\"Status\": \"https://example.com/status\"}\n",
    );
    assert!(ir.nodes[0].interaction.is_none());
    assert_eq!(ir.nodes[0].menu_links.len(), 2);
    let svg = fm_render_svg::render_svg(&ir);
    assert!(svg.contains("data-menu-links="));
    let regions = hit_regions(&ir, &layout);
    assert_eq!(regions.len(), 1);
    assert_eq!(regions[0].node_id, "A");
    assert_eq!(regions[0].menu_links, ir.nodes[0].menu_links);
    assert!(regions[0].href.is_none());
    assert!(regions[0].callback.is_none());
    assert!(regions[0].tooltip.is_none());

    let mut context = fm_render_canvas::MockCanvas2dContext::new(800.0, 400.0);
    let result = fm_render_canvas::render_to_canvas_with_layout(
        &ir,
        &layout,
        &mut context,
        &fm_render_canvas::CanvasRenderConfig::default(),
    );
    assert_eq!(result.nodes_drawn, 2);
    assert_eq!(result.hit_regions, regions);
}

#[test]
fn raster_links_apply_the_same_sanitization_to_programmatic_ir_as_svg() {
    use fm_core::{IrMenuLink, MermaidSanitizeMode};
    let (mut ir, layout) = plan("flowchart LR\nA-->B\nB-->C");
    ir.nodes[0].menu_links = vec![
        IrMenuLink {
            label: "Docs".into(),
            url: "https://example.com/docs".into(),
        },
        IrMenuLink {
            label: "Unsafe".into(),
            url: "javascript:alert(1)".into(),
        },
    ];
    ir.nodes[0].interaction_mut().href = Some("javascript:alert(2)".into());
    ir.nodes[0].interaction_mut().tooltip = Some("Keep this tooltip".into());
    ir.nodes[1].menu_links = vec![IrMenuLink {
        label: "Unsafe only".into(),
        url: "%6aavascript:alert(3)".into(),
    }];
    ir.nodes[2].interaction_mut().href = Some("javascript:alert(4)".into());

    ir.meta.init.config.sanitize_mode = MermaidSanitizeMode::Strict;
    let regions = hit_regions(&ir, &layout);
    assert_eq!(regions.len(), 1, "unsafe-only nodes are not actionable");
    assert!(regions[0].href.is_none());
    assert_eq!(regions[0].menu_links, ir.nodes[0].menu_links[..1]);
    assert_eq!(regions[0].tooltip.as_deref(), Some("Keep this tooltip"));
    let svg = fm_render_svg::render_svg(&ir);
    assert!(svg.contains("https://example.com/docs"));
    assert!(!svg.contains("javascript:") && !svg.contains("Unsafe"));

    ir.meta.init.config.sanitize_mode = MermaidSanitizeMode::Lenient;
    let regions = hit_regions(&ir, &layout);
    assert_eq!(regions.len(), 3);
    assert_eq!(regions[0].menu_links, ir.nodes[0].menu_links);
    assert_eq!(regions[0].href.as_deref(), Some("javascript:alert(2)"));
}

#[test]
fn configured_link_modes_match_svg_and_keep_hover_callbacks_and_safe_menus() {
    use fm_core::{IrMenuLink, MermaidLinkMode};
    use fm_render_canvas::{CanvasRenderConfig, GpuRenderPlan, MockCanvas2dContext};

    let (mut ir, layout) = plan(
        "flowchart LR\nA[URL only]-->B[Hover]\nB-->C[Callback]\nC-->D[Unsafe]\n\
         click A \"https://example.com/a\"\n\
         click B \"https://example.com/b\" \"Keep this tooltip\" _self\n\
         click C call inspect() \"Inspect details\"\n",
    );
    ir.nodes[2].menu_links = vec![
        IrMenuLink {
            label: "Docs".into(),
            url: "https://example.com/docs".into(),
        },
        IrMenuLink {
            label: "Unsafe menu".into(),
            url: "javascript:alert(1)".into(),
        },
    ];
    ir.nodes[3].interaction_mut().href = Some("javascript:alert(2)".into());
    let raw = hit_regions(&ir, &layout);
    assert_eq!(raw.len(), 3);
    assert_eq!(raw[0].href.as_deref(), Some("https://example.com/a"));
    let mut drawing = None;

    for mode in [
        MermaidLinkMode::Off,
        MermaidLinkMode::Inline,
        MermaidLinkMode::Footnote,
    ] {
        let config = CanvasRenderConfig {
            link_mode: mode,
            ..Default::default()
        };
        let mut context = MockCanvas2dContext::new(800.0, 600.0);
        let result =
            fm_render_canvas::render_to_canvas_with_layout(&ir, &layout, &mut context, &config);
        let gpu = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        assert_eq!(gpu.link_mode, mode, "cached GPU plans retain their policy");
        assert_eq!(
            result.hit_regions,
            fm_render_canvas::hit_regions_with_link_mode(&ir, &layout, gpu.link_mode)
        );
        assert_eq!(result.nodes_drawn, 4);
        assert_eq!(
            result.hit_regions.len(),
            if mode == MermaidLinkMode::Off { 2 } else { 3 }
        );
        assert_eq!(
            result
                .hit_regions
                .iter()
                .any(|region| region.node_id == "A"),
            mode != MermaidLinkMode::Off
        );
        let hover = result
            .hit_regions
            .iter()
            .find(|region| region.node_id == "B")
            .unwrap();
        assert_eq!(hover.tooltip.as_deref(), Some("Keep this tooltip"));
        assert_eq!(
            hover.href.as_deref(),
            (mode != MermaidLinkMode::Off).then_some("https://example.com/b")
        );
        assert_eq!(
            hover.link_target.as_deref(),
            (mode != MermaidLinkMode::Off).then_some("_self")
        );
        let callback = result
            .hit_regions
            .iter()
            .find(|region| region.node_id == "C")
            .unwrap();
        assert_eq!(callback.callback.as_deref(), Some("inspect"));
        assert_eq!(callback.menu_links, ir.nodes[2].menu_links[..1]);
        assert!(
            !result
                .hit_regions
                .iter()
                .any(|region| region.node_id == "D")
        );

        let svg = fm_render_svg::render_svg_with_layout(
            &ir,
            &layout,
            &fm_render_svg::SvgRenderConfig {
                link_mode: mode,
                ..Default::default()
            },
        );
        assert_eq!(
            svg.contains("href=\"https://example.com/a\""),
            mode == MermaidLinkMode::Inline
        );
        assert_eq!(
            svg.contains("data-link=\"https://example.com/a\""),
            mode == MermaidLinkMode::Footnote
        );
        assert_eq!(svg.contains("https://example.com/b"), hover.href.is_some());
        assert!(svg.contains("title=\"Keep this tooltip\""));
        assert!(svg.contains("data-callback=\"inspect\""));
        assert!(svg.contains("https://example.com/docs"));
        assert!(!svg.contains("javascript:"));

        if let Some(expected) = &drawing {
            assert_eq!(
                context.operations(),
                expected,
                "link policy must not change drawing geometry"
            );
        } else {
            drawing = Some(context.operations().to_vec());
        }
        assert_eq!(
            hit_regions(&ir, &layout),
            raw,
            "raw metadata stays backward compatible"
        );
    }
}

#[test]
fn changing_link_policy_invalidates_stale_actions_without_changing_selection() {
    use fm_core::MermaidLinkMode;
    use fm_render_canvas::{CanvasRenderConfig, CanvasSession, MockCanvas2dContext};

    let (ir, layout) =
        plan("flowchart LR\nA[Link]-->B[Other]\nclick A \"https://example.com/a\"\n");
    let center = layout
        .nodes
        .iter()
        .find(|node| ir.nodes[node.node_index].id == "A")
        .unwrap()
        .bounds
        .center();
    let mut session = CanvasSession::default();
    let mut config = CanvasRenderConfig {
        link_mode: MermaidLinkMode::Inline,
        ..Default::default()
    };
    session.set_diagram(ir, std::sync::Arc::new(layout), config.clone());
    assert!(session.select_node("A"));
    let mut context = MockCanvas2dContext::new(800.0, 600.0);
    let viewport = session.redraw(&mut context).unwrap().viewport;
    let (x, y) = viewport.diagram_to_canvas(f64::from(center.x), f64::from(center.y));
    assert!(
        session
            .hit_test_interaction(x, y, [800.0, 600.0])
            .unwrap()
            .href
            .is_some()
    );

    for mode in [
        MermaidLinkMode::Off,
        MermaidLinkMode::Footnote,
        MermaidLinkMode::Inline,
    ] {
        config.link_mode = mode;
        session.set_render_config(config.clone());
        assert!(session.hit_test_interaction(x, y, [800.0, 600.0]).is_none());
        context.clear();
        let result = session.redraw(&mut context).unwrap();
        assert_eq!(result.viewport, viewport);
        assert_eq!(session.selected_node_id(), Some("A"));
        assert_eq!(session.hit_test_node(x, y, [800.0, 600.0]), Some("A"));
        let href = session
            .hit_test_interaction(x, y, [800.0, 600.0])
            .and_then(|hit| hit.href.as_deref());
        assert_eq!(
            href,
            (mode != MermaidLinkMode::Off).then_some("https://example.com/a")
        );
    }
}

#[test]
fn specialized_canvas_and_gpu_plans_keep_the_configured_link_policy() {
    use fm_core::MermaidLinkMode;
    use fm_render_canvas::{CanvasRenderConfig, GpuRenderPlan, MockCanvas2dContext};

    for source in [
        "pie\n\"Alpha\": 3\n\"Beta\": 2\n",
        "quadrantChart\nAlpha: [0.2, 0.7]\nBeta: [0.8, 0.3]\n",
        "xychart-beta\nx-axis [A, B]\ny-axis 0 --> 10\nbar [3, 7]\n",
    ] {
        let (mut ir, layout) = plan(source);
        assert!(
            !layout.nodes.is_empty(),
            "fixture must place nodes: {source}"
        );
        let node_index = layout.nodes[0].node_index;
        let interaction = ir.nodes[node_index].interaction_mut();
        interaction.href = Some("https://example.com/details".into());
        interaction.tooltip = Some("Retain hover".into());
        for mode in [
            MermaidLinkMode::Off,
            MermaidLinkMode::Inline,
            MermaidLinkMode::Footnote,
        ] {
            let config = CanvasRenderConfig {
                link_mode: mode,
                ..Default::default()
            };
            let mut context = MockCanvas2dContext::new(800.0, 600.0);
            let result =
                fm_render_canvas::render_to_canvas_with_layout(&ir, &layout, &mut context, &config);
            assert!(result.nodes_drawn > 0, "fixture must draw nodes: {source}");
            let region = result
                .hit_regions
                .iter()
                .find(|region| region.node_index == node_index)
                .unwrap();
            assert_eq!(region.tooltip.as_deref(), Some("Retain hover"));
            assert_eq!(
                region.href.as_deref(),
                (mode != MermaidLinkMode::Off).then_some("https://example.com/details")
            );
            let gpu = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            assert_eq!(gpu.link_mode, mode, "{source}");
        }
    }
}

/// The region must land where the renderer draws the node, or the host's pointer maths is right and
/// the answer is still wrong.
#[test]
fn a_region_covers_the_node_centre_and_hit_test_finds_it() {
    let source =
        "flowchart LR\n  A[Alpha] --> B[Beta]\n  click A \"https://example.com\" \"tip\"\n";
    let (ir, layout) = plan(source);
    let regions = hit_regions(&ir, &layout);
    let region = regions.first().expect("A is interactive");

    // Taken from the LAYOUT, not from the region, or this would assert the region against itself.
    let placed = layout
        .nodes
        .iter()
        .find(|n| n.node_index == region.node_index)
        .expect("the region indexes a placed node");
    let centre_x = placed.bounds.x + placed.bounds.width * 0.5;
    let centre_y = placed.bounds.y + placed.bounds.height * 0.5;

    assert!(
        region.contains(centre_x, centre_y),
        "the region does not contain its own node's centre"
    );
    assert_eq!(
        hit_test(&regions, centre_x, centre_y).map(|r| r.node_id.as_str()),
        Some("A"),
        "hit_test missed a point inside the only interactive node"
    );

    // Far outside every node: the host must be told there is nothing there, not handed the nearest
    // thing.
    let far_x = placed.bounds.x + placed.bounds.width + 10_000.0;
    assert!(
        hit_test(&regions, far_x, centre_y).is_none(),
        "hit_test returned a region for a point far outside every node"
    );
}

/// Abutting regions must not both claim their shared edge.
///
/// `contains` is half-open on the far edges for this reason. Closed-closed would make the winner
/// depend on iteration order, which is the kind of ambiguity that shows up as a click landing on the
/// wrong node only sometimes.
#[test]
fn the_far_edge_belongs_to_the_next_region_not_this_one() {
    let source =
        "flowchart LR\n  A[Alpha] --> B[Beta]\n  click A \"https://example.com\" \"tip\"\n";
    let (ir, layout) = plan(source);
    let regions = hit_regions(&ir, &layout);
    let region = regions.first().expect("A is interactive");

    let right = region.bounds.x + region.bounds.width;
    let bottom = region.bounds.y + region.bounds.height;
    let inside_y = region.bounds.y + region.bounds.height * 0.5;
    let inside_x = region.bounds.x + region.bounds.width * 0.5;

    assert!(
        region.contains(region.bounds.x, region.bounds.y),
        "the near corner must be inside: the range is half-OPEN, not exclusive at both ends"
    );
    assert!(
        !region.contains(right, inside_y),
        "the right edge is claimed by this region as well as the next one"
    );
    assert!(
        !region.contains(inside_x, bottom),
        "the bottom edge is claimed by this region as well as the next one"
    );
}
