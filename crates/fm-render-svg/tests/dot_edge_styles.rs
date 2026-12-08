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

fn assert_endpoint_marker(svg: &str, path: &str, slot: &str, expected: Option<&str>) {
    let marker = attribute(path, slot);
    let Some(expected) = expected else {
        assert!(marker.is_none(), "unexpected {slot}: {path}");
        return;
    };
    let id = marker
        .and_then(|value| value.strip_prefix("url(#"))
        .and_then(|value| value.strip_suffix(')'))
        .unwrap_or_else(|| panic!("missing {slot}: {path}"));
    let definition = svg
        .split('<')
        .find(|tag| tag.starts_with("marker ") && attribute(tag, "id") == Some(id))
        .unwrap_or_else(|| panic!("undefined {slot}={id}"));
    assert_eq!(svg.matches(&format!("id=\"{id}\"")).count(), 1);
    if expected == "arrow" {
        if slot == "marker-start" {
            assert!(
                id.ends_with("arrow-start") || id.ends_with("arrow-end"),
                "{id}"
            );
            if id.ends_with("arrow-end") {
                assert_eq!(attribute(definition, "orient"), Some("auto-start-reverse"));
            }
        } else {
            assert!(id.ends_with("arrow-end"), "{id}");
        }
    } else {
        assert!(
            id.ends_with(expected),
            "expected {expected} in {slot}, got {id}"
        );
        if slot == "marker-start" && expected == "triangle-open" {
            assert_eq!(attribute(definition, "orient"), Some("auto-start-reverse"));
        }
    }
}

#[test]
fn dot_independent_endpoints_reach_legacy_and_standalone_scene_svg() {
    for (attributes, start, end) in [
        ("dir=none", None, None),
        ("dir=back", Some("arrow"), None),
        ("dir=both", Some("arrow"), Some("arrow")),
        ("dir=back,arrowtail=diamond", Some("diamond"), None),
        ("dir=forward,arrowhead=none", None, None),
        (
            "dir=both,arrowtail=empty,arrowhead=odiamond",
            Some("triangle-open"),
            Some("diamond-open"),
        ),
        (
            "dir=both,arrowtail=dot,arrowhead=empty",
            Some("circle"),
            Some("triangle-open"),
        ),
        (
            "dir=both,arrowtail=odiamond,arrowhead=dot",
            Some("diamond-open"),
            Some("circle"),
        ),
        (
            "dir=both,arrowtail=ediamond,arrowhead=ediamond",
            Some("diamond-open"),
            Some("diamond-open"),
        ),
    ] {
        for label in ["", ",label=Caption"] {
            for style in ["", ",style=\"bold,dashed\",penwidth=3,color=\"#123456\""] {
                let source = format!("digraph G {{ A -> B [{attributes}{label}{style}]; }}");
                let parsed = fm_parser::parse(&source);
                assert!(
                    parsed.warnings.is_empty(),
                    "{source}: {:?}",
                    parsed.warnings
                );
                let layout = fm_layout::layout_diagram(&parsed.ir);
                let scene = fm_layout::build_render_scene(&parsed.ir, &layout);
                // Reconstruct the public scene without relying on the parser IR. Its paint and
                // geometry fields carry everything a detached renderer needs.
                let standalone = fm_layout::RenderScene {
                    bounds: scene.bounds,
                    background: scene.background.clone(),
                    root: scene.root.clone(),
                };
                for variant in 0..4 {
                    let mut config = fm_render_svg::SvgRenderConfig::default();
                    match variant {
                        1 => config.embed_theme_css = false,
                        2 => config.include_source_spans = true,
                        3 => {
                            config.a11y.aria_labels = false;
                            config.a11y.keyboard_nav = false;
                            config.a11y.text_alternatives = false;
                        }
                        _ => {}
                    }
                    for svg in [
                        fm_render_svg::render_svg_with_config(&parsed.ir, &config),
                        fm_render_svg::render_scene_to_svg(&scene, &config),
                        fm_render_svg::render_scene_to_svg(&standalone, &config),
                    ] {
                        let path = edge_path(&svg, 0).expect("edge shaft remains visible");
                        assert_endpoint_marker(&svg, path, "marker-start", start);
                        assert_endpoint_marker(&svg, path, "marker-end", end);
                        if !style.is_empty() {
                            assert_eq!(
                                property(path, "stroke-width")
                                    .unwrap()
                                    .parse::<f32>()
                                    .unwrap(),
                                3.0
                            );
                            assert!(property(path, "stroke-dasharray").is_some());
                        }
                        if !label.is_empty() {
                            assert!(svg.contains("Caption"));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn dot_endpoint_descriptions_match_direction_and_preserve_hidden_strokes() {
    for (attributes, description) in [
        ("dir=none", "A connects to B"),
        ("dir=back", "B points to A"),
        ("dir=both", "A points both ways to B"),
    ] {
        let ir = fm_parser::parse(&format!(
            "digraph G {{ A -> B [{attributes},label=Caption]; }}"
        ))
        .ir;
        // Named relationships require the semantic IR on both rendering backends.
        let description = format!("{description} with label: Caption");
        for backend in [
            fm_render_svg::SvgBackend::LegacyLayout,
            fm_render_svg::SvgBackend::Scene,
        ] {
            let svg = fm_render_svg::render_svg_with_config(
                &ir,
                &fm_render_svg::SvgRenderConfig {
                    backend,
                    ..Default::default()
                },
            );
            let summary = svg
                .split_once("<desc>")
                .and_then(|(_, rest)| rest.split_once("</desc>"))
                .map(|(text, _)| text)
                .expect("accessible document description");
            assert!(
                summary.contains(&description),
                "{backend:?}: missing {description} in {summary}"
            );
            assert!(
                svg.contains(&format!("<title>{description}</title>"))
                    || svg.contains(&format!("aria-label=\"{description}\"")),
                "{backend:?}: the edge must have its own accessible name"
            );
        }

        // A detached scene carries paints and geometry, without endpoint names or diagram type.
        // Its generic accessibility description must remain truthful about the available data.
        let layout = fm_layout::layout_diagram(&ir);
        let scene = fm_layout::build_render_scene(&ir, &layout);
        let detached =
            fm_render_svg::render_scene_to_svg(&scene, &fm_render_svg::SvgRenderConfig::default());
        assert!(detached.contains("<title>Render scene</title>"));
        assert!(detached.contains("<desc>Target-agnostic render scene with "));
        assert!(detached.contains("data-type=\"scene\""));
        assert!(!detached.contains("aria-roledescription=\"flowchart\""));
    }
    for style in ["style=invis", "penwidth=0", "color=none"] {
        let ir = fm_parser::parse(&format!(
            "digraph G {{ A -> B [dir=both,arrowtail=diamond,arrowhead=empty,{style}]; }}"
        ))
        .ir;
        for svg in render_both(&ir) {
            if let Some(path) = edge_path(&svg, 0) {
                assert_endpoint_marker(&svg, path, "marker-start", None);
                assert_endpoint_marker(&svg, path, "marker-end", None);
            }
        }
    }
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
