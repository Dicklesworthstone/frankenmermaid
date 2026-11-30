//! Imported DOT edge styles retain visibility, stroke weight, and dash patterns.

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    tag.split_once(&format!(" {name}=\""))?
        .1
        .split_once('"')
        .map(|pair| pair.0)
}

fn property<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    attribute(tag, "style")
        .and_then(|style| {
            style
                .split(';')
                .filter_map(|item| item.split_once(':'))
                .find_map(|(key, value)| (key.trim() == name).then_some(value.trim()))
        })
        .or_else(|| attribute(tag, name))
}

fn edge_path(svg: &str, index: usize) -> Option<&str> {
    let index = index.to_string();
    svg.split('<')
        .filter_map(|part| part.split_once('>').map(|pair| pair.0))
        .find(|tag| {
            tag.starts_with("path ")
                && (attribute(tag, "data-fm-edge-id") == Some(index.as_str())
                    || (attribute(tag, "data-fm-source-kind") == Some("edge")
                        && attribute(tag, "data-fm-source-index") == Some(index.as_str())))
        })
}

fn render_both(ir: &fm_core::MermaidDiagramIr) -> [String; 2] {
    let layout = fm_layout::layout_diagram(ir);
    let scene = fm_layout::build_render_scene(ir, &layout);
    [
        fm_render_svg::render_svg(ir),
        fm_render_svg::render_scene_to_svg(&scene, &fm_render_svg::SvgRenderConfig::default()),
    ]
}

#[test]
fn dot_combined_styles_preserve_dashes_and_explicit_width_in_both_svg_paths() {
    for (style, dash) in [("bold,dashed", [5.0, 5.0]), ("dotted,bold", [1.0, 3.0])] {
        let ir = fm_parser::parse(&format!(
            "digraph G {{ A -> B [style=\"{style}\", penwidth=7, label=Caption]; }}"
        ))
        .ir;
        assert_eq!(ir.edges[0].arrow, fm_core::ArrowType::ThickArrow);
        for svg in render_both(&ir) {
            let path = edge_path(&svg, 0).expect("visible edge");
            assert_eq!(
                property(path, "stroke-width")
                    .unwrap()
                    .parse::<f32>()
                    .unwrap(),
                7.0
            );
            let actual: Vec<f32> = property(path, "stroke-dasharray")
                .unwrap()
                .split(|c: char| c == ',' || c.is_ascii_whitespace())
                .filter(|part| !part.is_empty())
                .map(|part| part.parse().unwrap())
                .collect();
            assert_eq!(actual, dash, "{style}: {path}");
            assert!(attribute(path, "marker-end").is_some(), "{path}");
            assert!(svg.contains("Caption"));
        }
    }
}

#[test]
fn dot_invisible_edges_keep_layout_connections_but_emit_no_path_marker_or_caption() {
    let ir = fm_parser::parse(
        "digraph G { A -> B [style=\"invis,bold\", label=HiddenCaption, minlen=3]; B -> C [label=Shown]; }"
    ).ir;
    assert_eq!(ir.edges.len(), 2);
    assert_eq!(ir.graph.edges.len(), 2);
    let layout = fm_layout::layout_diagram(&ir);
    assert!(layout.edges.iter().any(|edge| edge.edge_index == 0));
    for svg in render_both(&ir) {
        assert!(edge_path(&svg, 0).is_none(), "hidden edge emitted a path");
        assert!(edge_path(&svg, 1).is_some(), "visible control edge missing");
        assert!(!svg.contains("HiddenCaption"));
        assert!(svg.contains("Shown"));
    }
}

#[test]
fn dot_strict_style_reset_restores_hidden_edges_without_stale_dashes() {
    for reset in ["solid", ""] {
        let ir = fm_parser::parse(&format!(
            "strict digraph G {{ edge [style=invis]; A -> B [label=Restored]; \
             A -> B [style=\"bold,dotted\"]; A -> B [style=\"{reset}\"]; }}"
        ))
        .ir;
        assert_eq!(ir.edges.len(), 1);
        assert_eq!(ir.edges[0].arrow, fm_core::ArrowType::Arrow);
        for svg in render_both(&ir) {
            let path = edge_path(&svg, 0).expect("restored edge");
            assert!(
                matches!(property(path, "stroke-dasharray"), None | Some("none")),
                "{path}"
            );
            assert!(attribute(path, "marker-end").is_some());
            assert!(svg.contains("Restored"));
        }
    }
}
