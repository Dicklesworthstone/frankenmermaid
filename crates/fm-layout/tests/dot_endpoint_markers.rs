//! Authored DOT endpoints survive layout cycle removal and retain semantic precedence.

use fm_core::{ArrowType, IrEdgeEndpointMarker as E, IrEdgeEndpointMarkers, MermaidDiagramIr};
use fm_layout::{
    DiagramLayout, MarkerKind as M, RenderGroup, RenderItem, build_render_scene, edge_marker_kinds,
    layout_diagram,
};

fn edge_layer(ir: &MermaidDiagramIr, layout: &DiagramLayout) -> RenderGroup {
    build_render_scene(ir, layout)
        .root
        .children
        .into_iter()
        .find_map(|item| match item {
            RenderItem::Group(group) if group.id.as_deref() == Some("edges") => Some(group),
            _ => None,
        })
        .expect("the public render scene contains the edge layer")
}

#[test]
fn dot_independent_endpoint_markers_survive_cycle_removal() {
    for (attributes, start, end) in [
        ("dir=none", M::None, M::None),
        ("dir=back", M::Arrow, M::None),
        ("dir=both", M::Arrow, M::Arrow),
        ("dir=back,arrowtail=diamond", M::Diamond, M::None),
        ("dir=forward,arrowhead=odiamond", M::None, M::DiamondOpen),
        (
            "dir=both,arrowtail=dot,arrowhead=diamond",
            M::Circle,
            M::Diamond,
        ),
        (
            "dir=both,arrowtail=odiamond,arrowhead=dot",
            M::DiamondOpen,
            M::Circle,
        ),
        (
            "dir=both,arrowtail=empty,arrowhead=empty",
            M::TriangleOpenStart,
            M::TriangleOpen,
        ),
    ] {
        for style in ["solid", "dashed", "bold"] {
            let source = format!(
                "digraph G {{ edge [{attributes},style={style}]; a -> b; b -> c; c -> a; }}"
            );
            let parsed = fm_parser::parse(&source);
            assert!(
                parsed.warnings.is_empty(),
                "{source}: {:?}",
                parsed.warnings
            );
            let ir = parsed.ir;
            let mut layout = layout_diagram(&ir);
            assert!(layout.edges.iter().any(|edge| edge.reversed), "{source}");
            let layer = edge_layer(&ir, &layout);
            for edge in &ir.edges {
                assert_eq!(edge_marker_kinds(edge, false), (start, end), "{source}");
                assert_eq!(edge_marker_kinds(edge, true), (start, end), "{source}");
            }
            for edge in &mut layout.edges {
                edge.reversed = false;
            }
            let unhighlighted = edge_layer(&ir, &layout);
            assert_eq!(layer, unhighlighted, "cycle highlighting changed {source}");
            let paths: Vec<_> = layer
                .children
                .iter()
                .filter_map(|item| match item {
                    RenderItem::Path(path) => Some(path),
                    _ => None,
                })
                .collect();
            assert_eq!(paths.len(), 3, "{source}");
            for path in paths {
                assert_eq!(
                    (path.marker_start, path.marker_end),
                    (start, end),
                    "{source}"
                );
            }
        }
    }
}

#[test]
fn explicit_endpoint_markers_respect_hidden_edges_and_er_cardinalities() {
    let mut edge = fm_core::IrEdge::default();
    edge.extras_mut().endpoint_markers = Some(IrEdgeEndpointMarkers {
        source: E::Diamond,
        target: E::Circle,
    });
    edge.extras_mut().co_arrow = Some(ArrowType::InheritanceReverse);
    assert_eq!(edge_marker_kinds(&edge, true), (M::Diamond, M::Circle));
    edge.extras_mut().er_notation = Some("||--o{".to_owned());
    assert_eq!(
        edge_marker_kinds(&edge, true),
        (M::ErOnlyOneStart, M::ErZeroOrMoreEnd)
    );
    edge.arrow = ArrowType::Invisible;
    assert_eq!(edge_marker_kinds(&edge, true), (M::None, M::None));
}
