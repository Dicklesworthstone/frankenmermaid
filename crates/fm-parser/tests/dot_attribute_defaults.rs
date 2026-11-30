//! DOT attribute/default semantics exercised through the public format-detection entry point.

use std::collections::BTreeMap;

use fm_core::{ArrowType, GraphDirection, IrConstraint, IrStyleTarget, NodeShape};
use fm_parser::parse;

#[test]
fn graph_attribute_lists_match_supported_bare_assignments() {
    let assignments = parse(
        r#"digraph { label="System Overview"; rankdir=LR; nodesep=0.5;
            ranksep="0.75 equally"; splines=ortho; bgcolor=lightyellow; a -> b; }"#,
    );
    let attributes = parse(
        r#"digraph { graph [label="System Overview",rankdir=LR,nodesep=0.5,
            ranksep="0.75 equally",splines=ortho,bgcolor=lightyellow]; a -> b; }"#,
    );
    for parsed in [&assignments, &attributes] {
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.ir.nodes.len(), 2);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.meta.title.as_deref(), Some("System Overview"));
        assert_eq!(parsed.ir.direction, GraphDirection::LR);
        assert_eq!(parsed.ir.meta.node_spacing, Some(36));
        assert_eq!(parsed.ir.meta.rank_spacing, Some(54));
        assert_eq!(
            parsed.ir.meta.edge_routing,
            Some(fm_core::MermaidEdgeRoutingHint::Orthogonal)
        );
        assert_eq!(
            parsed
                .ir
                .meta
                .theme_overrides
                .theme_variables
                .get("background")
                .map(String::as_str),
            Some("lightyellow")
        );
    }
}

#[test]
fn graph_attribute_lists_preserve_group_titles_rank_sets_and_diagnostics() {
    let parsed = parse(
        r#"digraph {
            graph [label="Diagram",bgcolor=white];
            subgraph cluster_outer {
                graph [label="Outer",bgcolor=red];
                { graph [rank=same]; a; b; }
                subgraph cluster_inner { graph [label="Inner"]; c; }
            }
            graph [ratio=fill,size="6,6"];
            a -> c;
        }"#,
    );
    assert_eq!(parsed.ir.meta.title.as_deref(), Some("Diagram"));
    assert_eq!(parsed.ir.nodes.len(), 3);
    assert_eq!(parsed.ir.edges.len(), 1);
    assert_eq!(parsed.ir.clusters.len(), 2);
    for (index, expected) in [(0, "Outer"), (1, "Inner")] {
        let title = parsed.ir.clusters[index].title.unwrap();
        assert_eq!(parsed.ir.labels[title.0].text, expected);
        assert_eq!(parsed.ir.graph.clusters[index].title, Some(title));
        assert_eq!(parsed.ir.graph.subgraphs[index].title, Some(title));
    }
    assert!(matches!(
        parsed.ir.constraints.as_slice(),
        [IrConstraint::SameRank { node_ids, .. }] if node_ids == &["a", "b"]
    ));
    assert_eq!(
        parsed
            .ir
            .meta
            .theme_overrides
            .theme_variables
            .get("background")
            .map(String::as_str),
        Some("white"),
        "a cluster attribute must not replace the canvas background"
    );
    assert_eq!(parsed.warnings.len(), 3, "{:?}", parsed.warnings);
    for key in ["bgcolor", "ratio", "size"] {
        assert!(parsed.warnings.iter().any(|warning| warning.contains(key)));
    }

    let cleared = parse(
        r#"digraph { graph [label="Diagram"]; graph [label=""];
            subgraph cluster_a { graph [label="Group"]; label=""; a; } }"#,
    );
    assert!(cleared.ir.meta.title.is_none());
    assert!(cleared.ir.clusters[0].title.is_none());
    assert!(cleared.ir.graph.clusters[0].title.is_none());
    assert!(cleared.ir.graph.subgraphs[0].title.is_none());
}

#[test]
fn dot_node_label_defaults_follow_creation_scope_and_name_expansion() {
    let parsed = parse(
        r#"digraph {
            before;
            node [label="Outer \N",shape=circle];
            a -> b;
            node [label=""];
            blank;
            subgraph cluster_inner {
                node [label="Inner \N"];
                a;
                "id:東京" -> " node ";
                before [label="Explicit \N"];
            }
            after;
            a [color=red];
            node [label="\\N"];
            literal;
            node [label="\N"];
            named;
            blank [label="\N"];
        }"#,
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let labels = parsed
        .ir
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), parsed.ir.node_display_text(node)))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        labels,
        BTreeMap::from([
            ("before", "Explicit before"),
            ("a", "Outer a"),
            ("b", "Outer b"),
            ("blank", "blank"),
            ("id:東京", "Inner id:東京"),
            (" node ", "Inner  node "),
            ("after", ""),
            ("literal", "\\N"),
            ("named", "named"),
        ])
    );
    assert_eq!(parsed.ir.nodes[0].shape, NodeShape::Rect);
    assert_eq!(parsed.ir.nodes[1].shape, NodeShape::Circle);
    assert_eq!(parsed.ir.edges.len(), 2);
    assert_eq!(parsed.ir.graph.edges.len(), 2);
}

#[test]
fn dot_edge_label_and_minlen_defaults_follow_scopes_chains_and_sets() {
    let parsed = parse(
        r#"digraph {
            old -> first;
            edge [label="Outer",minlen=3];
            a -> b -> c;
            subgraph cluster_inner {
                edge [label="Inner",minlen=5];
                d -> {e f};
                e -> f [label="",minlen=1];
            }
            g -> h;
            edge [label="",minlen=1];
            i -> j;
        }"#,
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let captions = parsed
        .ir
        .edges
        .iter()
        .map(|edge| edge.label.map(|id| parsed.ir.labels[id.0].text.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        captions,
        [
            None,
            Some("Outer"),
            Some("Outer"),
            Some("Inner"),
            Some("Inner"),
            None,
            Some("Outer"),
            None
        ]
    );
    let spans = parsed
        .ir
        .constraints
        .iter()
        .filter_map(|constraint| {
            if let IrConstraint::MinLength {
                from_id,
                to_id,
                min_len,
                ..
            } = constraint
            {
                Some((from_id.as_str(), to_id.as_str(), *min_len))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        spans,
        [
            ("a", "b", 3),
            ("b", "c", 3),
            ("d", "e", 5),
            ("d", "f", 5),
            ("g", "h", 3)
        ]
    );
}

#[test]
fn strict_dot_edge_defaults_never_rewrite_existing_edges() {
    for (header, operator, repeated) in [
        ("strict digraph", "->", "a -> b"),
        ("strict graph", "--", "b -- a"),
    ] {
        let parsed = parse(&format!(
            r#"{header} {{
                edge [label="First",minlen=3]; a {operator} b; a {operator} c;
                edge [label="Second",minlen=5]; {repeated};
                subgraph cluster_inner {{
                    edge [label="Inner",minlen=7]; {repeated} [color=red];
                    a {operator} c [label="",minlen=1]; c {operator} d;
                }}
                e {operator} f;
            }}"#
        ));
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.ir.edges.len(), 4, "{header}");
        assert_eq!(parsed.ir.graph.edges.len(), 4);
        let captions = parsed
            .ir
            .edges
            .iter()
            .map(|edge| edge.label.map(|id| parsed.ir.labels[id.0].text.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            captions,
            [Some("First"), None, Some("Inner"), Some("Second")]
        );
        let spans = parsed
            .ir
            .constraints
            .iter()
            .filter_map(|constraint| {
                if let IrConstraint::MinLength {
                    from_id,
                    to_id,
                    min_len,
                    ..
                } = constraint
                {
                    Some((from_id.as_str(), to_id.as_str(), *min_len))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(spans, [("a", "b", 3), ("c", "d", 7), ("e", "f", 5)]);
    }
}

#[test]
fn invalid_dot_minlen_defaults_warn_once_and_preserve_usable_defaults() {
    let parsed = parse(
        r#"digraph { edge [minlen=3]; edge [minlen=0]; a -> {b c};
            edge [minlen=invalid]; d -> e; }"#,
    );
    assert_eq!(parsed.ir.edges.len(), 3);
    assert_eq!(parsed.ir.constraints.len(), 3);
    assert!(
        parsed
            .ir
            .constraints
            .iter()
            .all(|constraint| { matches!(constraint, IrConstraint::MinLength { min_len: 3, .. }) })
    );
    assert_eq!(parsed.warnings.len(), 2, "{:?}", parsed.warnings);
    assert!(parsed.warnings[0].contains("minlen=0"));
    assert!(parsed.warnings[1].contains("minlen=invalid"));
}

#[test]
fn dot_attribute_lists_use_rightmost_values_and_semicolon_separators() {
    let parsed = parse(
        r#"digraph {
            graph ["label"="Old";label="Final";rankdir=TB][rankdir=LR];
            node [shape=circle;shape=diamond;label="Old"][label="Default \N"];
            edge [label="Old";minlen=2][label="Default edge";minlen=3];
            a [shape=box;shape=hexagon;label="Old"][label="Final; [a] {b} -> c"];
            a -> b [label="Old";label="Final edge; [] {} ->";minlen=2]
                [minlen=4;color=blue][color=red;style=dotted];
            b -> c;
        }"#,
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    assert_eq!(parsed.ir.nodes.len(), 3);
    assert_eq!(parsed.ir.edges.len(), 2);
    assert_eq!(parsed.ir.meta.title.as_deref(), Some("Final"));
    assert_eq!(parsed.ir.direction, GraphDirection::LR);
    assert_eq!(parsed.ir.nodes[0].shape, NodeShape::Hexagon);
    assert_eq!(parsed.ir.nodes[1].shape, NodeShape::Diamond);
    assert_eq!(
        parsed.ir.node_display_text(&parsed.ir.nodes[0]),
        "Final; [a] {b} -> c"
    );
    assert_eq!(
        parsed.ir.node_display_text(&parsed.ir.nodes[1]),
        "Default b"
    );
    assert_eq!(
        parsed.ir.node_display_text(&parsed.ir.nodes[2]),
        "Default c"
    );
    assert_eq!(
        parsed.ir.labels[parsed.ir.edges[0].label.unwrap().0].text,
        "Final edge; [] {} ->"
    );
    assert_eq!(
        parsed.ir.labels[parsed.ir.edges[1].label.unwrap().0].text,
        "Default edge"
    );
    assert_eq!(parsed.ir.edges[0].arrow, ArrowType::DottedArrow);
    let styles = parsed
        .ir
        .style_refs
        .iter()
        .filter(|style| matches!(style.target, IrStyleTarget::Link(0)))
        .collect::<Vec<_>>();
    assert_eq!(styles.len(), 1);
    assert!(
        styles[0].style.contains("stroke:red"),
        "{}",
        styles[0].style
    );
    assert!(!styles[0].style.contains("blue"));
    assert!(matches!(
        parsed.ir.constraints.as_slice(),
        [
            IrConstraint::MinLength { min_len: 4, .. },
            IrConstraint::MinLength { min_len: 3, .. }
        ]
    ));
}

#[test]
fn multiline_dot_attribute_lists_preserve_statement_boundaries() {
    let parsed = parse(
        r#"digraph {
            graph
            [label="Whole graph";
                nodesep=0.5;
                ranksep=1.0]
            [splines=ortho];
            node [
                label="Node \N";
                shape=diamond
            ];
            a
            [label="Quoted; [brackets] {braces}"]
            [shape=hexagon];
            a -> b [
                label="Edge; [] {} ->";
                minlen=3
            ];
            c;
        }"#,
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    assert_eq!(parsed.ir.nodes.len(), 3);
    assert_eq!(parsed.ir.edges.len(), 1);
    assert_eq!(parsed.ir.meta.title.as_deref(), Some("Whole graph"));
    assert_eq!(parsed.ir.meta.node_spacing, Some(36));
    assert_eq!(parsed.ir.meta.rank_spacing, Some(72));
    assert_eq!(parsed.ir.nodes[0].shape, NodeShape::Hexagon);
    assert_eq!(
        parsed.ir.node_display_text(&parsed.ir.nodes[0]),
        "Quoted; [brackets] {braces}"
    );
    assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[1]), "Node b");
    assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[2]), "Node c");
    assert_eq!(
        parsed.ir.labels[parsed.ir.edges[0].label.unwrap().0].text,
        "Edge; [] {} ->"
    );
    assert!(matches!(
        parsed.ir.constraints.as_slice(),
        [IrConstraint::MinLength { min_len: 3, .. }]
    ));
}
