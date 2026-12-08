//! End-to-end coverage that DOT `rank=same` reaches the layout constraint solver.
//!
//! The solver in `fm-layout` was fully implemented and unit-tested but UNREACHABLE from any input:
//! nothing in the parser ever produced an `IrConstraint`, so `ir.constraints` was always empty and
//! the solver returned at its first guard. These tests exist to keep that path live — they fail if
//! the parser stops emitting the constraint, or if the solver stops honoring it.

use fm_core::IrConstraint;
use fm_layout::{
    ConstraintSolverMode, LayoutAlgorithm, LayoutConfig, layout_diagram,
    layout_diagram_traced_with_config, layout_diagram_with_config,
};
use fm_parser::parse;

/// Every routed point of every edge, for comparing two routing configurations.
fn routed_points(
    ir: &fm_core::MermaidDiagramIr,
    routing: fm_layout::EdgeRouting,
) -> Vec<(f32, f32)> {
    layout_diagram_with_config(
        ir,
        LayoutConfig {
            edge_routing: routing,
            ..LayoutConfig::default()
        },
    )
    .edges
    .iter()
    .flat_map(|edge| {
        edge.points
            .iter()
            .map(|point| (point.x, point.y))
            .collect::<Vec<_>>()
    })
    .collect()
}

#[test]
fn spline_routing_actually_differs_from_orthogonal() {
    // bd-hfaw: requesting `EdgeRouting::Spline` used to produce BYTE-IDENTICAL geometry for every
    // input, because the router inserted segment midpoints and `simplify_polyline` then removed them
    // as axis-aligned-collinear. A config knob that silently does nothing is worse than an absent
    // one, so this pins that it now does something — and that the default is untouched.
    for source in [
        "flowchart TB\n  a-->b\n  a-->c\n  b-->d\n  c-->d",
        "flowchart LR\n  a-->b\n  a-->c\n  b-->d\n  c-->d\n  a-->d",
        "digraph G {\n  a -> b;\n  a -> c;\n  b -> d;\n  c -> d;\n}",
    ] {
        let ir = parse(source).ir;
        let orthogonal = routed_points(&ir, fm_layout::EdgeRouting::Orthogonal);
        let spline = routed_points(&ir, fm_layout::EdgeRouting::Spline);
        assert_ne!(
            orthogonal, spline,
            "spline routing must change the geometry for {source:?}"
        );

        // A chamfer replaces one corner with two points, so a bending route gains points; and the
        // new segment must be DIAGONAL, which is what survives simplification.
        assert!(
            spline.len() > orthogonal.len(),
            "chamfering must add points for {source:?}: {} -> {}",
            orthogonal.len(),
            spline.len()
        );
        assert!(
            spline
                .windows(2)
                .any(|pair| (pair[0].0 - pair[1].0).abs() > 0.01
                    && (pair[0].1 - pair[1].1).abs() > 0.01),
            "at least one segment must be diagonal for {source:?}"
        );
    }
}

#[test]
fn a_source_can_now_select_curved_routing_from_both_dialects() {
    // The pair bd-hfaw left open: `flowchart.curve` was parsed and read by nobody, DOT `splines` was
    // consumed and ignored, and the target they should feed did nothing. With the target fixed, both
    // now change the drawn route. The fixture bends — a straight two-point hop has nothing to curve.
    let bending_mermaid = "flowchart TB\n  a-->b\n  a-->c\n  b-->d\n  c-->d";
    let bending_dot = "digraph G {\n  a -> b;\n  a -> c;\n  b -> d;\n  c -> d;\n}";

    let routed = |source: &str| {
        layout_diagram(&parse(source).ir)
            .edges
            .iter()
            .flat_map(|edge| {
                edge.points
                    .iter()
                    .map(|point| (point.x, point.y))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };

    let mermaid_plain = routed(bending_mermaid);
    let mermaid_curved = routed(&format!(
        "%%{{init: {{\"flowchart\":{{\"curve\":\"basis\"}}}}}}%%\n{bending_mermaid}"
    ));
    assert_ne!(
        mermaid_plain, mermaid_curved,
        "curve=basis must change the routed geometry"
    );

    let dot_plain = routed(bending_dot);
    let dot_curved = routed(&bending_dot.replace("digraph G {", "digraph G {\n  splines=curved;"));
    assert_ne!(
        dot_plain, dot_curved,
        "splines=curved must change the routed geometry"
    );

    // An explicitly ORTHOGONAL request must reproduce the default exactly, or these assertions would
    // pass for any hint rather than for the curved ones specifically.
    assert_eq!(
        routed(&format!(
            "%%{{init: {{\"flowchart\":{{\"curve\":\"linear\"}}}}}}%%\n{bending_mermaid}"
        )),
        mermaid_plain,
        "curve=linear is the default routing"
    );
    assert_eq!(
        routed(&bending_dot.replace("digraph G {", "digraph G {\n  splines=ortho;")),
        dot_plain,
        "splines=ortho is the default routing"
    );
}

#[test]
fn a_routing_request_survives_a_different_dispatch_shape() {
    // Coverage for bd-hfaw's last open item, which turned out NOT to be a defect. fm-layout has
    // several `build_edge_paths(… EdgeRouting::default())` call sites, so the worry was that which
    // routing you get depends on which algorithm the dispatcher picks. It does not, for any flowchart
    // shape I could construct: a WIDE flowchart (one root, many children) dispatches away from
    // Sugiyama — the other tests here use diamonds, whose join node gives it two parents — and it
    // honors the request just the same. The remaining hardcoded sites serve diagram types whose edges
    // are not orthogonally routed at all (gitGraph lanes, and the specialized-layout finalizer).
    //
    // Kept as a regression guard: this is the assertion that would fail if someone re-hardcoded
    // routing on the dispatch path a wide diagram takes.
    let tree =
        "flowchart TB\n  a-->b\n  a-->c\n  a-->d\n  a-->e\n  a-->f\n  a-->g\n  a-->h\n  a-->i";
    let routed = |source: &str| {
        layout_diagram(&parse(source).ir)
            .edges
            .iter()
            .flat_map(|edge| {
                edge.points
                    .iter()
                    .map(|point| (point.x, point.y))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    };

    let plain = routed(tree);
    let curved = routed(&format!(
        "%%{{init: {{\"flowchart\":{{\"curve\":\"basis\"}}}}}}%%\n{tree}"
    ));
    assert_ne!(
        plain, curved,
        "a wide diagram must honor curve=basis, not just the shapes that take the general path"
    );
    assert_eq!(
        routed(&format!(
            "%%{{init: {{\"flowchart\":{{\"curve\":\"linear\"}}}}}}%%\n{tree}"
        )),
        plain,
        "an orthogonal request must still reproduce the default"
    );
}

#[test]
fn the_default_routing_is_unchanged_by_the_spline_fix() {
    // The control that matters for goldens: Orthogonal is the default and every fixture uses it, so
    // it must be byte-identical to what the explicit request produces.
    let ir = parse("flowchart TB\n  a-->b\n  a-->c\n  b-->d\n  c-->d").ir;
    let default_routed = layout_diagram(&ir)
        .edges
        .iter()
        .flat_map(|edge| {
            edge.points
                .iter()
                .map(|point| (point.x, point.y))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        default_routed,
        routed_points(&ir, fm_layout::EdgeRouting::Orthogonal)
    );
}

/// `b` and `c` would land on different ranks by structure — `a -> b -> c` is a chain — so any
/// same-rank agreement in the output has to come from the constraint.
const CHAIN_WITH_RANK_GROUP: &str = "digraph G {\n  { rank=same; b; c; }\n  a -> b;\n  b -> c;\n}";
const CHAIN_WITHOUT_RANK_GROUP: &str = "digraph G {\n  a -> b;\n  b -> c;\n}";

fn node_position(layout: &fm_layout::DiagramLayout, id: &str) -> (f32, f32) {
    let node = layout
        .nodes
        .iter()
        .find(|node| node.node_id == id)
        .unwrap_or_else(|| panic!("node {id} must be laid out"));
    (node.bounds.x, node.bounds.y)
}

#[test]
fn dot_rank_same_produces_a_constraint_the_layout_can_see() {
    let parsed = parse(CHAIN_WITH_RANK_GROUP);
    assert_eq!(
        parsed.ir.constraints.len(),
        1,
        "the parser must hand the solver a constraint: {:?}",
        parsed.ir.constraints
    );
    assert!(matches!(
        &parsed.ir.constraints[0],
        IrConstraint::SameRank { node_ids, .. } if node_ids.len() == 2
    ));

    // Without the group there is nothing for the solver to apply, which is the state every input
    // was in before: a fully implemented solver that never ran.
    assert!(parse(CHAIN_WITHOUT_RANK_GROUP).ir.constraints.is_empty());
}

#[test]
fn dot_rank_same_moves_the_constrained_nodes_onto_one_rank() {
    let constrained = layout_diagram(&parse(CHAIN_WITH_RANK_GROUP).ir);
    let (bx, by) = node_position(&constrained, "b");
    let (cx, cy) = node_position(&constrained, "c");

    // DOT defaults to top-to-bottom, so a shared rank means a shared y.
    assert!(
        (by - cy).abs() < 0.5,
        "rank=same must put b and c on one rank: b=({bx},{by}) c=({cx},{cy})"
    );

    // And the constraint has to be what did it: the same chain without the group must NOT have them
    // level, or this test would pass on a solver that does nothing.
    let unconstrained = layout_diagram(&parse(CHAIN_WITHOUT_RANK_GROUP).ir);
    let (_, plain_by) = node_position(&unconstrained, "b");
    let (_, plain_cy) = node_position(&unconstrained, "c");
    assert!(
        (plain_by - plain_cy).abs() > 0.5,
        "without the group b and c must stay on different ranks, else the assertion above proves \
         nothing: b_y={plain_by} c_y={plain_cy}"
    );
}

#[test]
fn rank_assignment_honors_the_constraint_even_with_the_lp_solver_disabled() {
    // TWO subsystems consume `IrConstraint::SameRank`, and only one of them is gated:
    // `apply_ir_constraints` adjusts RANK ASSIGNMENT unconditionally, while the LP solver that
    // refines coordinates is what `ConstraintSolverMode` switches off. Both were unreachable before
    // the parser emitted a constraint. Pinned here because the distinction is not obvious from the
    // config name, and assuming the mode gates everything is the mistake this test was written
    // after making.
    let ir = parse(CHAIN_WITH_RANK_GROUP).ir;
    let disabled = layout_diagram_with_config(
        &ir,
        LayoutConfig {
            constraint_solver: ConstraintSolverMode::Disabled,
            ..LayoutConfig::default()
        },
    );

    let b = disabled
        .nodes
        .iter()
        .find(|node| node.node_id == "b")
        .expect("b laid out");
    let c = disabled
        .nodes
        .iter()
        .find(|node| node.node_id == "c")
        .expect("c laid out");
    assert_eq!(
        b.rank, c.rank,
        "rank assignment must honor SameRank regardless of the solver mode"
    );

    // And the structural chain really does separate them when no constraint exists, so the equality
    // above is the constraint's doing rather than an artifact of this tiny graph.
    let plain = layout_diagram(&parse(CHAIN_WITHOUT_RANK_GROUP).ir);
    let plain_b = plain
        .nodes
        .iter()
        .find(|node| node.node_id == "b")
        .expect("b laid out");
    let plain_c = plain
        .nodes
        .iter()
        .find(|node| node.node_id == "c")
        .expect("c laid out");
    assert_ne!(plain_b.rank, plain_c.rank);
}

#[test]
fn dot_rank_constraints_survive_auto_tree_selection_on_long_paths() {
    const TAIL: &str = "n1 -> n2 -> n3 -> n4 -> n5 -> n6 -> n7 -> n8 -> n9 -> n10 -> n11;";
    let plain = parse(&format!("digraph G {{ n0 -> n1; {TAIL} }}"));
    assert!(plain.warnings.is_empty(), "{:?}", plain.warnings);
    let unconstrained = layout_diagram_traced_with_config(
        &plain.ir,
        LayoutAlgorithm::Auto,
        LayoutConfig::default(),
    );
    assert_eq!(
        unconstrained.trace.dispatch.selected,
        LayoutAlgorithm::Tree,
        "the control must exercise Auto's topology-selected path specialization"
    );

    for same_rank in [true, false] {
        let first = if same_rank {
            "{ rank=same; n0; n1; } n0 -> n1;"
        } else {
            "n0 -> n1 [minlen=4];"
        };
        for direction in ["TB", "BT", "LR", "RL"] {
            let parsed = parse(&format!(
                "digraph G {{ rankdir={direction}; {first} {TAIL} }}"
            ));
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
            assert_eq!(parsed.ir.nodes.len(), 12);
            assert_eq!(parsed.ir.constraints.len(), 1);
            for solver in [
                ConstraintSolverMode::Disabled,
                ConstraintSolverMode::Optimize,
            ] {
                let traced = layout_diagram_traced_with_config(
                    &parsed.ir,
                    LayoutAlgorithm::Auto,
                    LayoutConfig {
                        constraint_solver: solver,
                        ..LayoutConfig::default()
                    },
                );
                assert_eq!(traced.trace.dispatch.selected, LayoutAlgorithm::Sugiyama);
                let layout = &traced.layout;
                let node = |id: &str| layout.nodes.iter().find(|node| node.node_id == id).unwrap();
                for index in 0..11 {
                    let from = node(&format!("n{index}"));
                    let to = node(&format!("n{}", index + 1));
                    let minimum = if index == 0 {
                        if same_rank { 0 } else { 4 }
                    } else {
                        1
                    };
                    let distance = match direction {
                        "TB" => to.bounds.y - from.bounds.y,
                        "BT" => from.bounds.y - to.bounds.y,
                        "LR" => to.bounds.x - from.bounds.x,
                        "RL" => from.bounds.x - to.bounds.x,
                        _ => unreachable!(),
                    };
                    if minimum == 0 {
                        assert_eq!(from.rank, to.rank, "{direction}/{solver:?}");
                        assert!(distance.abs() < 0.01, "{direction}/{solver:?}: {distance}");
                    } else {
                        assert!(
                            to.rank >= from.rank + minimum && distance > 0.0,
                            "{direction}/{solver:?}/{same_rank}: {} -> {} lost its {minimum}-rank ordering: {:?}",
                            from.node_id,
                            to.node_id,
                            layout.nodes,
                        );
                    }
                }
                assert!(layout.is_geometry_valid());
                assert_eq!(layout.edges.len(), parsed.ir.edges.len());
            }
        }
    }
}

#[test]
fn declaration_order_alone_does_not_change_the_ranks() {
    // The control that makes the two tests above airtight. `{ rank=same; b; c; }` declares b and c
    // BEFORE a, so a skeptic could argue the shared rank comes from declaration order rather than
    // from the constraint. It does not: the same order without a group ranks the chain 0/1/2.
    for source in [
        "digraph G {\n  b;\n  c;\n  a;\n  a -> b;\n  b -> c;\n}",
        "flowchart TD\n  b\n  c\n  a\n  a-->b\n  b-->c",
    ] {
        let layout = layout_diagram(&parse(source).ir);
        let rank = |id: &str| {
            layout
                .nodes
                .iter()
                .find(|node| node.node_id == id)
                .map(|node| node.rank)
                .unwrap_or_else(|| panic!("{id} must be laid out for {source:?}"))
        };
        assert_eq!(rank("a"), 0, "{source:?}");
        assert_eq!(rank("b"), 1, "{source:?}");
        assert_eq!(
            rank("c"),
            2,
            "b -> c must still separate the ranks when nothing constrains them: {source:?}"
        );
    }
}

#[test]
fn dot_minlen_pushes_the_target_further_down_the_ranks() {
    // `MinLength` is the second constraint kind that was implemented and unreachable. A plain
    // `a -> b` puts b one rank below a; `minlen=3` must push it at least three.
    let plain = layout_diagram(&parse("digraph G {\n  a -> b;\n}").ir);
    let stretched = layout_diagram(&parse("digraph G {\n  a -> b [minlen=3];\n}").ir);

    let rank_of = |layout: &fm_layout::DiagramLayout, id: &str| {
        layout
            .nodes
            .iter()
            .find(|node| node.node_id == id)
            .map(|node| node.rank)
            .unwrap_or_else(|| panic!("{id} must be laid out"))
    };

    assert_eq!(rank_of(&plain, "b") - rank_of(&plain, "a"), 1);
    let stretched_span = rank_of(&stretched, "b") - rank_of(&stretched, "a");
    assert!(
        stretched_span >= 3,
        "minlen=3 must span at least three ranks, got {stretched_span}"
    );

    // The vertical distance must grow with it, or the constraint changed a number nobody draws.
    let plain_gap = node_position(&plain, "b").1 - node_position(&plain, "a").1;
    let stretched_gap = node_position(&stretched, "b").1 - node_position(&stretched, "a").1;
    assert!(
        stretched_gap > plain_gap + 1.0,
        "the drawn gap must grow: plain={plain_gap} stretched={stretched_gap}"
    );
}

#[test]
fn dot_minlen_preserves_downstream_order_in_every_rank_direction() {
    for direction in ["TB", "BT", "LR", "RL"] {
        for solver in [
            ConstraintSolverMode::Disabled,
            ConstraintSolverMode::Optimize,
        ] {
            let source = format!(
                "digraph G {{ rankdir={direction}; a; b; c; d; \
                 b -> c [minlen=3]; a -> b [minlen=4]; c -> d; }}"
            );
            let parsed = parse(&source);
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
            let layout = layout_diagram_with_config(
                &parsed.ir,
                LayoutConfig {
                    constraint_solver: solver,
                    ..LayoutConfig::default()
                },
            );
            let node = |id| layout.nodes.iter().find(|node| node.node_id == id).unwrap();
            for (from, to, minimum) in [("a", "b", 4), ("b", "c", 3), ("c", "d", 1)] {
                assert!(
                    node(to).rank >= node(from).rank + minimum,
                    "{direction}, {solver:?}: {from}->{to} must span {minimum} ranks: {:?}",
                    layout.nodes
                );
                let from = node(from).bounds.center();
                let to = node(to).bounds.center();
                let follows_direction = match direction {
                    "TB" => to.y > from.y,
                    "BT" => to.y < from.y,
                    "LR" => to.x > from.x,
                    "RL" => to.x < from.x,
                    _ => unreachable!(),
                };
                assert!(
                    follows_direction,
                    "{direction}, {solver:?}: {from:?} -> {to:?}"
                );
            }
        }
    }
}

#[test]
fn dot_overlapping_rank_groups_are_transitive_and_declaration_order_independent() {
    let groups = ["{ rank=same; b; c; }", "{ rank=same; a; b; }"];
    let mut expected = None;
    for declarations in [
        groups.join(" "),
        groups.into_iter().rev().collect::<Vec<_>>().join(" "),
    ] {
        let source = format!("digraph G {{ a; b; c; d; {declarations} a -> b; b -> c; c -> d; }}");
        let parsed = parse(&source);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let layout = layout_diagram_with_config(
            &parsed.ir,
            LayoutConfig {
                constraint_solver: ConstraintSolverMode::Disabled,
                ..LayoutConfig::default()
            },
        );
        let node = |id| layout.nodes.iter().find(|node| node.node_id == id).unwrap();
        for id in ["b", "c"] {
            assert_eq!(node("a").rank, node(id).rank, "{source}");
            assert!((node("a").bounds.center().y - node(id).bounds.center().y).abs() < 0.5);
        }
        assert!(node("d").rank > node("c").rank, "{source}");
        let ranks: Vec<_> = layout
            .nodes
            .iter()
            .map(|node| (node.node_id.clone(), node.rank))
            .collect();
        if let Some(expected) = &expected {
            assert_eq!(&ranks, expected);
        } else {
            expected = Some(ranks);
        }
    }
}

#[test]
fn dot_rankdir_lr_lays_the_graph_out_left_to_right() {
    // `rankdir=LR` is one of the most common lines in real .dot files and was dropped with every
    // other graph attribute, so a graph asking to flow left-to-right rendered top-to-bottom.
    let top_down = layout_diagram(&parse("digraph G {\n  a -> b;\n}").ir);
    let left_right = layout_diagram(&parse("digraph G {\n  rankdir=LR;\n  a -> b;\n}").ir);

    let (ax, ay) = node_position(&top_down, "a");
    let (bx, by) = node_position(&top_down, "b");
    assert!(
        by > ay + 1.0 && (bx - ax).abs() < 1.0,
        "the default must flow downward: a=({ax},{ay}) b=({bx},{by})"
    );

    let (ax, ay) = node_position(&left_right, "a");
    let (bx, by) = node_position(&left_right, "b");
    assert!(
        bx > ax + 1.0 && (by - ay).abs() < 1.0,
        "rankdir=LR must flow rightward: a=({ax},{ay}) b=({bx},{by})"
    );
}

#[test]
fn dot_default_attribute_statements_do_not_render_phantom_nodes() {
    // `node [shape=box]` sets a default; it is not a node. The node parser used to claim these
    // statements first and add stray boxes labelled graph/node/edge to the drawing.
    let layout = layout_diagram(
        &parse("digraph G {\n  graph [bgcolor=white];\n  node [shape=box];\n  edge [color=red];\n  a -> b;\n}")
            .ir,
    );
    let ids: Vec<&str> = layout
        .nodes
        .iter()
        .map(|node| node.node_id.as_str())
        .collect();
    assert_eq!(
        ids.len(),
        2,
        "only a and b may be drawn, got {ids:?} — a phantom box is a visible defect"
    );
    assert!(!ids.contains(&"graph") && !ids.contains(&"node") && !ids.contains(&"edge"));
}

#[test]
fn dot_colors_reach_the_rendered_svg() {
    // The style refs are only worth emitting if the renderer honors them, so this asserts on the
    // drawn output rather than on the IR. Without it, the parser could be producing style entries
    // nothing consumes — the same unreachable-work trap as an unparsed attribute.
    let parsed = parse("digraph G {\n  a [style=filled, color=red];\n  a -> b [color=blue];\n}");
    let svg = fm_render_svg::render_svg(&parsed.ir);

    // Bare colour NAMES are useless as needles: `red` occurs inside `prefers-reduced-motion` and
    // `blue` inside the `blueprint` theme name, both of which the stylesheet emits unconditionally.
    // Assert the property:value pairs instead.
    assert!(
        svg.contains("fill:red"),
        "the node fill must reach the SVG: {svg:.600}"
    );
    assert!(
        svg.contains("stroke:blue"),
        "the edge stroke must reach the SVG: {svg:.600}"
    );

    // The control, with the same precise needles.
    let plain = fm_render_svg::render_svg(&parse("digraph G {\n  a -> b;\n}").ir);
    assert!(
        !plain.contains("fill:red") && !plain.contains("stroke:blue"),
        "an uncoloured graph must carry neither"
    );
}

#[test]
fn dot_penwidth_and_font_attributes_reach_the_rendered_svg() {
    // Emitting CSS the renderer drops would be work nothing consumes, so this asserts on output.
    // DOT's 18-point font is normalized once to 24 pixels, shared by CSS and the text attribute.
    let parsed = parse(
        "digraph G {\n  a [penwidth=3, fontsize=18, fontname=Georgia];\n  a -> b [penwidth=2];\n}",
    );
    let svg = fm_render_svg::render_svg(&parsed.ir);

    for needle in [
        "stroke-width:3",
        "font-size:24px",
        r#"font-size="24""#,
        "font-family:Georgia",
        "stroke-width:2",
    ] {
        assert!(
            svg.contains(needle),
            "{needle} must reach the SVG: {svg:.600}"
        );
    }

    let plain = fm_render_svg::render_svg(&parse("digraph G {\n  a -> b;\n}").ir);
    for needle in [
        "stroke-width:3",
        "font-size:24px",
        r#"font-size="24""#,
        "font-family:Georgia",
    ] {
        assert!(
            !plain.contains(needle),
            "an unstyled graph must not carry {needle}"
        );
    }
}

#[test]
fn dot_cluster_label_is_drawn_and_adds_no_phantom_box() {
    // `label="…"` inside a subgraph is the standard DOT way to name a cluster. It used to be read as
    // a node id, so a stray box appeared and the title was lost.
    let parsed = parse(
        "digraph G {\n  subgraph cluster_0 {\n    label=\"Backend\";\n    a;\n    b;\n  }\n}",
    );
    let layout = layout_diagram(&parsed.ir);

    let ids: Vec<&str> = layout
        .nodes
        .iter()
        .map(|node| node.node_id.as_str())
        .collect();
    assert_eq!(
        ids.len(),
        2,
        "only a and b may be drawn, got {ids:?} — `label` must not be a node"
    );

    let svg = fm_render_svg::render_svg(&parsed.ir);
    assert!(
        svg.contains("Backend"),
        "the cluster title must reach the drawing: {svg:.400}"
    );
}

#[test]
fn dot_ranksep_and_nodesep_change_the_drawn_gaps() {
    // The hints are only worth carrying if the layout honors them, so this asserts on geometry.
    let plain = layout_diagram(&parse("digraph G {\n  a -> b;\n}").ir);
    let wide = layout_diagram(&parse("digraph G {\n  ranksep=2.0;\n  a -> b;\n}").ir);

    let gap = |layout: &fm_layout::DiagramLayout| {
        node_position(layout, "b").1 - node_position(layout, "a").1
    };
    assert!(
        gap(&wide) > gap(&plain) + 1.0,
        "ranksep must widen the rank gap: plain={} wide={}",
        gap(&plain),
        gap(&wide)
    );

    // nodesep separates nodes WITHIN a rank, so it needs two siblings to be observable.
    let siblings = "digraph G {\n  a -> b;\n  a -> c;\n}";
    let plain = layout_diagram(&parse(siblings).ir);
    let wide =
        layout_diagram(&parse(&siblings.replace("digraph G {", "digraph G {\n  nodesep=2.0;")).ir);
    let sibling_gap = |layout: &fm_layout::DiagramLayout| {
        (node_position(layout, "c").0 - node_position(layout, "b").0).abs()
    };
    assert!(
        sibling_gap(&wide) > sibling_gap(&plain) + 1.0,
        "nodesep must widen the in-rank gap: plain={} wide={}",
        sibling_gap(&plain),
        sibling_gap(&wide)
    );
}

#[test]
fn mermaid_init_spacing_changes_the_drawn_gaps_too() {
    // The same meta hints, reached from the OTHER dialect. Mermaid's own
    // `%%{init: {"flowchart": {"rankSpacing": …}}}%%` was unsupported until now, so this proves the
    // hint fields are not DOT-specific plumbing.
    let plain = layout_diagram(&parse("flowchart TB\n  a-->b").ir);
    let wide = layout_diagram(
        &parse("%%{init: {\"flowchart\":{\"rankSpacing\":200}}}%%\nflowchart TB\n  a-->b").ir,
    );

    let gap = |layout: &fm_layout::DiagramLayout| {
        node_position(layout, "b").1 - node_position(layout, "a").1
    };
    assert!(
        gap(&wide) > gap(&plain) + 1.0,
        "rankSpacing must widen the rank gap: plain={} wide={}",
        gap(&plain),
        gap(&wide)
    );
}

#[test]
fn dot_bgcolor_reaches_the_rendered_background() {
    // bgcolor was one of the attributes bd-mf4d consumed-and-ignored. It maps onto the Mermaid theme
    // variable the SVG renderer already honors, so this asserts on the drawing rather than the IR.
    let svg =
        fm_render_svg::render_svg(&parse("digraph G {\n  bgcolor=lightyellow;\n  a -> b;\n}").ir);
    assert!(
        svg.contains("lightyellow"),
        "the background must reach the SVG: {svg:.500}"
    );

    let plain = fm_render_svg::render_svg(&parse("digraph G {\n  a -> b;\n}").ir);
    assert!(
        !plain.contains("lightyellow"),
        "an unstyled graph must not carry it"
    );
}

#[test]
fn a_realistic_dot_file_draws_only_its_real_nodes() {
    // The shape of an actual graphviz file: a preamble of graph attributes, defaults, a named
    // cluster. Every line of that preamble used to add a stray box — seven phantom nodes here.
    let source = concat!(
        "digraph G {\n",
        "  rankdir=LR;\n",
        "  bgcolor=white;\n",
        "  ratio=fill;\n",
        "  splines=ortho;\n",
        "  nodesep=0.4;\n",
        "  node [shape=box, style=filled, color=lightgrey];\n",
        "  edge [color=grey40];\n",
        "  subgraph cluster_api {\n",
        "    label=\"API\";\n",
        "    handler;\n",
        "    router;\n",
        "  }\n",
        "  client -> router;\n",
        "  router -> handler;\n",
        "}\n"
    );
    let parsed = parse(source);
    let layout = layout_diagram(&parsed.ir);

    let mut ids: Vec<&str> = layout
        .nodes
        .iter()
        .map(|node| node.node_id.as_str())
        .collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        ["client", "handler", "router"],
        "only the three real nodes may be drawn"
    );

    // And the supported attributes still took effect through all that preamble.
    assert_eq!(parsed.ir.direction, fm_core::GraphDirection::LR);
    let svg = fm_render_svg::render_svg(&parsed.ir);
    assert!(svg.contains("API"), "the cluster title must render");
    assert!(
        svg.contains("fill:lightgrey"),
        "the node default fill must render: {svg:.400}"
    );
}

#[test]
fn a_rank_group_inside_a_cluster_keeps_every_node_in_the_cluster() {
    // The brace-scope regression this shipped with: an anonymous `{ … }` group's closing brace used
    // to pop the enclosing cluster, so `d` fell outside it. Checked here at the IR level because a
    // dropped cluster member is a rendering defect, not just a parser detail.
    let parsed = parse(
        "digraph G {\n  subgraph cluster_0 {\n    a;\n    { rank=same; b; c; }\n    d;\n  }\n  a -> d;\n}",
    );

    assert_eq!(parsed.ir.clusters.len(), 1, "{:?}", parsed.ir.clusters);
    let members: Vec<&str> = parsed.ir.clusters[0]
        .members
        .iter()
        .map(|member| parsed.ir.nodes[member.0].id.as_str())
        .collect();
    assert_eq!(members, ["a", "b", "c", "d"]);
    assert_eq!(parsed.ir.constraints.len(), 1);
}

#[test]
fn dot_authored_identifiers_survive_layout_constraints_and_safe_svg_output() {
    let source = r#"digraph G {
        rankdir=LR;
        "service:read" [label="Reader"];
        "service:write" [label="Writer"];
        "service:read":out -> "service:write":in [minlen=3];
        "node 1" -> node_1;
        "Café" -> Cafè;
        "say \"hi\" & <safe>" -> "service:read";
    }"#;
    let parsed = parse(source);
    assert_eq!(parsed.ir.nodes.len(), 7, "{:?}", parsed.warnings);
    assert!(parsed.ir.constraints.iter().any(|constraint| matches!(
        constraint,
        IrConstraint::MinLength { from_id, to_id, min_len: 3, .. }
            if from_id == "service:read" && to_id == "service:write"
    )));
    let layout = layout_diagram(&parsed.ir);
    let expected = parsed
        .ir
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let laid_out = layout
        .nodes
        .iter()
        .map(|node| node.node_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        laid_out, expected,
        "layout must not normalize authored identities again"
    );
    assert_eq!(layout.edges.len(), parsed.ir.edges.len());
    let svg = fm_render_svg::render_svg(&parsed.ir);
    assert_eq!(svg, fm_render_svg::render_svg(&parse(source).ir));
    for (index, node) in parsed.ir.nodes.iter().enumerate() {
        let element_id = fm_core::mermaid_node_element_id(&node.id, index);
        assert!(
            svg.contains(&format!("id=\"{element_id}\"")),
            "missing SVG node {node:?}"
        );
    }
    assert!(svg.contains("say &quot;hi&quot; &amp; &lt;safe&gt;"));
    assert!(
        !svg.contains("<safe>"),
        "authored IDs must remain escaped in SVG"
    );
}
