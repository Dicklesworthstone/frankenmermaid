//! DOT node visibility and border style survive both SVG entry paths.

use fm_render_svg::{SvgBackend, SvgRenderConfig, render_scene_to_svg, render_svg_with_config};

fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    tag.split_once(&format!(" {name}=\""))
        .and_then(|(_, value)| value.split_once('"').map(|(value, _)| value))
}

fn property<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    attribute(tag, "style")
        .and_then(|style| {
            style.split(';').find_map(|declaration| {
                let (key, value) = declaration.split_once(':')?;
                (key.trim() == name).then_some(value.trim())
            })
        })
        .or_else(|| attribute(tag, name))
}

fn shape_with_color<'a>(svg: &'a str, color: &str) -> &'a str {
    svg.split('<')
        .filter_map(|tail| tail.split_once('>').map(|(tag, _)| tag))
        .find(|tag| {
            (tag.starts_with("rect ") || tag.starts_with("path "))
                && property(tag, "stroke") == Some(color)
        })
        .unwrap_or_else(|| panic!("missing shape with stroke {color}: {svg}"))
}

fn dash_pattern(tag: &str) -> Vec<f32> {
    property(tag, "stroke-dasharray")
        .filter(|value| *value != "none")
        .map(|value| {
            value
                .split(|ch: char| ch == ',' || ch.is_ascii_whitespace())
                .filter(|value| !value.is_empty())
                .map(|value| value.parse().expect("numeric SVG dash length"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn hidden_node_has_no_shape_label_icon_or_link_but_its_connections_still_render() {
    let mut ir = fm_parser::parse(
        r##"digraph {
            Shown [label="Visible"];
            Hidden [label="SecretCaption", style="filled,invis", fillcolor="#ed1705"];
            Shown -> Hidden [label="Connection"];
        }"##,
    )
    .ir;
    let hidden = ir.nodes.iter().position(|node| node.id == "Hidden").unwrap();
    let interaction = ir.nodes[hidden].interaction_mut();
    interaction.icon = Some(String::from("fa:fa-server"));
    interaction.href = Some(String::from("https://example.com/secret"));
    interaction.tooltip = Some(String::from("SecretTooltip"));
    let layout = fm_layout::layout_diagram(&ir);
    assert_eq!(layout.nodes.len(), 2);
    assert_eq!(layout.edges.len(), 1);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let mut outputs: Vec<_> = [SvgBackend::LegacyLayout, SvgBackend::Scene]
        .into_iter()
        .map(|backend| {
            render_svg_with_config(
                &ir,
                &SvgRenderConfig {
                    backend,
                    ..Default::default()
                },
            )
        })
        .collect();
    outputs.push(render_scene_to_svg(&scene, &SvgRenderConfig::default()));
    for svg in outputs {
        assert!(svg.contains("Visible") && svg.contains("Connection"), "{svg}");
        for omitted in [
            "SecretCaption",
            "SecretTooltip",
            "https://example.com/secret",
            "#ed1705",
        ] {
            assert!(!svg.contains(omitted), "hidden content {omitted} survived: {svg}");
        }
        let hidden_id = fm_core::mermaid_node_element_id("Hidden", hidden);
        assert!(!svg.contains(&format!("id=\"{hidden_id}\"")), "{svg}");
        let marked_edge = svg
            .split("<path ")
            .skip(1)
            .filter_map(|tail| tail.split_once('>').map(|(tag, _)| tag))
            .any(|tag| attribute(tag, "marker-end").is_some());
        assert!(marked_edge, "incident edge lost its marker: {svg}");
    }
    ir.nodes[hidden].hidden = false;
    for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
        let svg = render_svg_with_config(
            &ir,
            &SvgRenderConfig {
                backend,
                ..Default::default()
            },
        );
        assert!(svg.contains("SecretCaption"), "visible control label missing: {svg}");
        assert!(svg.contains("#ed1705"), "visible control shape missing: {svg}");
    }
}

#[test]
fn node_border_weight_and_dash_lists_reach_svg_shapes_and_reset_cleanly() {
    for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
        for (style, pattern) in [
            ("bold,dashed", vec![5.0, 5.0]),
            ("dotted,bold", vec![1.0, 3.0]),
        ] {
            let ir = fm_parser::parse(&format!(
                r##"digraph {{ A [label="Alpha", shape=box, color="#123456", style="{style}"]; }}"##
            ))
            .ir;
            let svg = render_svg_with_config(
                &ir,
                &SvgRenderConfig {
                    backend,
                    ..Default::default()
                },
            );
            let shape = shape_with_color(&svg, "#123456");
            let width: f32 = property(shape, "stroke-width")
                .expect("authored border width")
                .parse()
                .expect("numeric SVG border width");
            assert!((width - 2.0).abs() < 0.001, "{shape}");
            assert_eq!(dash_pattern(shape), pattern, "{shape}");
            for tag in svg
                .split("<text ")
                .skip(1)
                .filter_map(|tail| tail.split_once('>').map(|(tag, _)| tag))
            {
                assert_eq!(property(tag, "stroke-dasharray"), None, "{tag}");
                assert_eq!(property(tag, "stroke-width"), None, "{tag}");
            }
        }
        let reset = fm_parser::parse(
            r##"digraph {
                A [label="Alpha", shape=box, color="#123456", style="bold,dashed,invis"];
                A [style=""];
            }"##,
        )
        .ir;
        let svg = render_svg_with_config(
            &reset,
            &SvgRenderConfig {
                backend,
                ..Default::default()
            },
        );
        let shape = shape_with_color(&svg, "#123456");
        assert!(dash_pattern(shape).is_empty(), "{shape}");
        let width = property(shape, "stroke-width")
            .and_then(|value| value.parse::<f32>().ok());
        assert!(width.is_none_or(|width| (width - 2.0).abs() >= 0.001), "{shape}");
        assert!(svg.contains("Alpha"));
    }
}
