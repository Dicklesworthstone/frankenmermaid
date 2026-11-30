//! DOT node styles are independent of topology and inherited only at node creation.

use fm_core::{ArrowType, MermaidDiagramIr};

fn index(ir: &MermaidDiagramIr, id: &str) -> usize {
    ir.nodes.iter().position(|node| node.id == id).unwrap()
}

fn property(ir: &MermaidDiagramIr, id: &str, name: &str) -> Option<String> {
    ir.resolved_node_style(index(ir, id)).remove(name)
}

#[test]
fn scoped_styles_reach_implicit_nodes_and_explicit_lists_replace_inherited_styles() {
    let parsed = fm_parser::parse(
        r##"digraph G {
            node [style="filled,dashed,bold,invis", color="#123456", fillcolor="#abcdef"];
            A -> B;
            subgraph cluster_local {
                node [style=dotted, color="#778899"];
                C -> D;
                A;
            }
            E;
            A [style=""];
            B [penwidth=3];
            C [style="bold,solid,dashed,dotted"];
        }"##,
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let ir = parsed.ir;
    assert_eq!(ir.nodes.len(), 5);
    assert_eq!(ir.edges.len(), 2);
    assert_eq!(ir.graph.edges.len(), 2);
    for (id, hidden, dash, width) in [
        ("A", false, "none", None),
        ("B", true, "5 5", Some("3")),
        ("C", false, "1 3", Some("2")),
        ("D", false, "1 3", None),
        ("E", true, "5 5", Some("2")),
    ] {
        assert_eq!(ir.nodes[index(&ir, id)].hidden, hidden, "{id}");
        assert_eq!(property(&ir, id, "stroke-dasharray").as_deref(), Some(dash), "{id}");
        assert_eq!(property(&ir, id, "stroke-width").as_deref(), width, "{id}");
        assert_eq!(property(&ir, id, "fill").as_deref(), Some("#abcdef"), "{id}");
    }
    assert_eq!(property(&ir, "A", "stroke").as_deref(), Some("#123456"));
    assert_eq!(property(&ir, "D", "stroke").as_deref(), Some("#778899"));
    assert_eq!(property(&ir, "E", "stroke").as_deref(), Some("#123456"));
    assert!(ir.edges.iter().all(|edge| edge.arrow == ArrowType::Arrow));
}

#[test]
fn redeclarations_preserve_explicit_attributes_and_clear_obsolete_visuals() {
    let ir = fm_parser::parse(
        r##"digraph {
            node [style="filled,bold,invis", color="#123456"];
            A [label="First"];
            node [style=dotted, color="#abcdef"];
            A [label="Current", style="", shape=diamond];
            B [style="bold,dashed", penwidth=0.75];
            A -> B;
            A;
        }"##,
    )
    .ir;
    let a = &ir.nodes[index(&ir, "A")];
    assert!(!a.hidden);
    assert_eq!(a.shape, fm_core::NodeShape::Diamond);
    assert_eq!(ir.node_display_text(a), "Current");
    assert_eq!(property(&ir, "A", "stroke-dasharray").as_deref(), Some("none"));
    assert_eq!(property(&ir, "A", "stroke").as_deref(), Some("#123456"));
    assert_eq!(property(&ir, "A", "stroke-width"), None);
    assert_eq!(property(&ir, "A", "fill"), None);
    assert_eq!(property(&ir, "B", "stroke-width").as_deref(), Some("0.75"));
    assert_eq!(property(&ir, "B", "stroke-dasharray").as_deref(), Some("5 5"));
    assert_eq!(ir.nodes.len(), 2);
    assert_eq!(ir.edges.len(), 1);
}

#[test]
fn unsupported_style_tokens_are_diagnosed_without_losing_supported_parts() {
    let parsed = fm_parser::parse(
        r#"digraph { A [style="invisible,bold,dotted,striped"]; A -> B; }"#,
    );
    assert!(parsed.ir.nodes[0].hidden);
    assert_eq!(property(&parsed.ir, "A", "stroke-width").as_deref(), Some("2"));
    assert_eq!(property(&parsed.ir, "A", "stroke-dasharray").as_deref(), Some("1 3"));
    assert!(parsed.warnings.iter().any(|warning| {
        warning.contains("unsupported DOT node style") && warning.contains("striped")
    }));
    assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
}

#[test]
fn style_order_combines_weight_with_the_last_line_pattern() {
    for styles in ["bold,dashed", "dashed,bold", "solid,dotted,bold,dashed"] {
        let ir = fm_parser::parse(&format!("digraph {{ A [style=\"{styles}\"]; }}")).ir;
        assert_eq!(property(&ir, "A", "stroke-width").as_deref(), Some("2"));
        assert_eq!(property(&ir, "A", "stroke-dasharray").as_deref(), Some("5 5"));
        assert!(!ir.nodes[0].hidden);
    }
}
