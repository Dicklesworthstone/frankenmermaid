//! Every property mermaid treats as a LABEL style must reach the label (bd-jyg4s).
//!
//! REFERENCE, transcribed from the pinned mermaid 11.15.0 bundle. `styles2String` splits a `style`
//! declaration list with `isLabelStyle`, applying what it accepts to the label and everything else
//! to the shape:
//!
//! ```text
//! isLabelStyle = e => e === "color" || e === "font-size" || e === "font-family"
//!   || e === "font-weight" || e === "font-style" || e === "text-decoration"
//!   || e === "text-align" || e === "text-transform" || e === "line-height"
//!   || e === "letter-spacing" || e === "word-spacing" || e === "text-shadow"
//!   || e === "text-overflow" || e === "white-space" || e === "word-wrap"
//!   || e === "word-break" || e === "overflow-wrap" || e === "hyphens"
//! ```
//!
//! EIGHTEEN properties. Our security allowlist accepted SIX of them, so `style a
//! letter-spacing:3px` was discarded before the splitter ever ran and produced no styling at all —
//! not on the label, not on the shape, nowhere. bd-xfmm had just fixed the splitter itself; this is
//! the half that gives it something to split.
//!
//! ⚠️ TWO COPIES OF ONE LIST IS WHAT CAUSED THIS. fm-render-svg carried its own six-entry
//! `TEXT_STYLE_PROPERTIES` beside fm-core's allowlist, and neither knew the other existed. They are
//! one list now, and `the_allowlist_admits_every_label_property` fails if they diverge again.

/// The opening tag of the first `tag` element whose attributes contain `needle`.
fn element_containing<'a>(svg: &'a str, tag: &str, needle: &str) -> &'a str {
    let mut rest = svg;
    while let Some(start) = rest.find(tag) {
        rest = &rest[start..];
        let end = rest.find('>').expect("unterminated element") + 1;
        let element = &rest[..end];
        if element.contains(needle) {
            return element;
        }
        rest = &rest[end..];
    }
    panic!("no {tag} element containing {needle} in:\n{svg}");
}

/// The opening tag of the `<text>` whose CONTENT is `content`.
///
/// Separate from `element_containing` because the label is identified by what it DRAWS, not by an
/// attribute — searching the opening tag for `>Alpha<` finds nothing, since that text lives after
/// the tag closes.
fn text_element_drawing<'a>(svg: &'a str, content: &str) -> &'a str {
    let mut rest = svg;
    while let Some(start) = rest.find("<text") {
        rest = &rest[start..];
        let open_end = rest.find('>').expect("unterminated <text>") + 1;
        let close = rest.find("</text>").expect("unterminated <text>");
        if rest[open_end..close].trim() == content {
            return &rest[..open_end];
        }
        rest = &rest[close + "</text>".len()..];
    }
    panic!("no <text> drawing {content:?} in:\n{svg}");
}

/// The value of an element's `style` attribute, or `""` when it has none.
fn style_attribute(element: &str) -> &str {
    let Some(start) = element.find(" style=\"") else {
        return "";
    };
    let rest = &element[start + " style=\"".len()..];
    let end = rest.find('"').unwrap_or(rest.len());
    &rest[..end]
}

/// A one-node flowchart with `property:value` declared on the node.
fn render_with(property: &str, value: &str) -> String {
    let source = format!("flowchart TD\n  a[Alpha]-->b[Beta]\n  style a {property}:{value}\n");
    fm_render_svg::render_svg(&fm_parser::parse(&source).ir)
}

/// A representative value per property — every one legal CSS for it, so a rejection is about the
/// PROPERTY and never about the value being malformed.
const CASES: &[(&str, &str)] = &[
    ("color", "#123456"),
    ("font-size", "20px"),
    ("font-family", "serif"),
    ("font-weight", "bold"),
    ("font-style", "italic"),
    ("text-decoration", "underline"),
    ("text-align", "center"),
    ("text-transform", "uppercase"),
    ("line-height", "2"),
    ("letter-spacing", "3px"),
    ("word-spacing", "4px"),
    ("text-shadow", "1px 1px red"),
    ("text-overflow", "ellipsis"),
    ("white-space", "nowrap"),
    ("word-wrap", "break-word"),
    ("word-break", "break-all"),
    ("overflow-wrap", "anywhere"),
    ("hyphens", "auto"),
];

/// THE LIST-CONSISTENCY GUARD. A label property the allowlist refuses is dropped before the split,
/// which is the defect this bead is about — and it is invisible from either list alone.
#[test]
fn the_allowlist_admits_every_label_property() {
    for property in fm_core::MERMAID_LABEL_STYLE_PROPERTIES {
        assert!(
            fm_core::is_allowed_style_property(property),
            "{property:?} is a mermaid label style but the security allowlist refuses it, so it is \
             discarded before the label/shape split ever sees it"
        );
    }
    assert_eq!(
        fm_core::MERMAID_LABEL_STYLE_PROPERTIES.len(),
        18,
        "mermaid's isLabelStyle names eighteen properties; this list has drifted from the bundle"
    );
    assert_eq!(
        CASES.len(),
        fm_core::MERMAID_LABEL_STYLE_PROPERTIES.len(),
        "every label property needs a rendering case, or this file certifies only some of them"
    );
}

#[test]
fn every_label_property_reaches_the_label() {
    for (property, value) in CASES {
        let svg = render_with(property, value);
        let label = text_element_drawing(&svg, "Alpha");
        // `color` is the one that changes name: SVG text has no `color` presentation attribute, so
        // the splitter maps it to `fill`.
        let expected = if *property == "color" {
            format!("fill:{value}")
        } else {
            format!("{property}:{value}")
        };
        assert!(
            label.contains(&expected),
            "{property}:{value} never reached the label; drew {label}"
        );
    }
}

/// ⚠️ THE NEGATIVE HALF, and the one a wrong implementation fails.
///
/// Adding these to the security allowlist WITHOUT adding them to the label list admits them and
/// then puts them on the `<rect>`, where a text-layout property does nothing — the same dead
/// declaration bd-xfmm removed for `color`. Every assertion in `every_label_property_reaches_the_label`
/// is about the label and none of them would notice.
#[test]
fn no_label_property_lands_on_the_shape() {
    for (property, value) in CASES {
        let svg = render_with(property, value);
        let shape = element_containing(&svg, "<rect", "fm-node");
        assert!(
            !shape.contains(&format!("{property}:")),
            "{property} is a LABEL style and does nothing on a shape, but the rect carries it: \
             {shape}"
        );
    }
}

/// CONTROL: a shape property must still go to the shape. Without this, an implementation that
/// routed EVERY declaration to the label would pass both tests above.
#[test]
fn a_shape_property_still_reaches_the_shape() {
    let svg = render_with("stroke-width", "4px");
    let shape = element_containing(&svg, "<rect", "fm-node");
    assert!(
        shape.contains("stroke-width:4px"),
        "a shape property stopped reaching the shape: {shape}"
    );
    let label = text_element_drawing(&svg, "Alpha");
    assert!(
        !label.contains("stroke-width:"),
        "a shape property leaked onto the label: {label}"
    );
}

/// CONTROL ON THE SANITIZER: widening the property allowlist must not widen VALUE screening.
///
/// `sanitize_style_value` is property-independent — it rejects `url(`, CSS comment markers,
/// `javascript:`, event-handler names, `<`/`>`, `{`/`}`, backslashes, control characters and
/// `expression(` whatever property carries them. This proves that held for the newly-admitted
/// properties rather than assuming it.
///
/// ⚠️ ASSERTED ON THE STYLED ELEMENTS, NOT ON THE DOCUMENT. `url(` appears in every diagram this
/// renderer produces — `fill="url(#fm-node-gradient)"` is its own gradient reference — so a
/// document-wide search for it fails on correct output and proves nothing about the injected value.
/// The question is whether the ATTACKER'S value survived, so the attacker's value is what is looked
/// for, on the two elements it could have reached.
#[test]
fn the_new_properties_do_not_admit_dangerous_values() {
    for property in ["letter-spacing", "text-shadow", "white-space", "hyphens"] {
        for value in [
            "url(javascript:alert(1))",
            "red;} body{display:none",
            "expression(alert(1))",
            "<script>",
        ] {
            let source =
                format!("flowchart TD\n  a[Alpha]-->b[Beta]\n  style a {property}:{value}\n");
            let svg = fm_render_svg::render_svg(&fm_parser::parse(&source).ir);
            let label = text_element_drawing(&svg, "Alpha");
            let shape = element_containing(&svg, "<rect", "fm-node");
            for element in [label, shape] {
                // The `style` attribute is the only thing a `style` directive can reach, and it is
                // the only place these markers would be an injection. `fill="url(#fm-node-gradient)"`
                // is the renderer's own gradient reference and lives on the same element.
                let styled = style_attribute(element);
                assert!(
                    !styled.contains(value),
                    "{property}:{value} survived sanitisation into style={styled:?}"
                );
                for marker in ["javascript:", "expression(", "<script", "url("] {
                    assert!(
                        !styled.contains(marker),
                        "{property}:{value} let {marker:?} through into style={styled:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn repeated_dot_node_annotations_render_current_labels_and_explicit_blanks() {
    let parsed = fm_parser::parse(
        r#"digraph {
            rankdir=LR;
            Renamed [label="Retired",shape=circle];
            Blank [label="Removed",shape=diamond];
            Peer [label="Peer"];
            Renamed -> Peer;
            Blank -> Peer;
            Renamed [label="Updated",shape=box];
            Blank [label="",shape=box];
            Renamed;
            Blank;
        }"#,
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    assert_eq!(parsed.ir.nodes.len(), 3);
    assert_eq!(parsed.ir.nodes[0].shape, fm_core::NodeShape::Rect);
    assert_eq!(parsed.ir.nodes[1].shape, fm_core::NodeShape::Rect);
    for backend in [
        fm_render_svg::SvgBackend::LegacyLayout,
        fm_render_svg::SvgBackend::Scene,
    ] {
        let svg = fm_render_svg::render_svg_with_config(
            &parsed.ir,
            &fm_render_svg::SvgRenderConfig {
                backend,
                ..Default::default()
            },
        );
        text_element_drawing(&svg, "Updated");
        text_element_drawing(&svg, "Peer");
        for (index, id) in [(0, "Renamed"), (1, "Blank")] {
            match backend {
                fm_render_svg::SvgBackend::LegacyLayout => {
                    let id = fm_core::mermaid_node_element_id(id, index);
                    let start = svg.find(&format!("id=\"{id}\"")).expect("node group");
                    let node = svg[start..].split("</g>").next().expect("node contents");
                    assert!(node.contains("fm-node-shape-rect"), "{node}");
                    assert!(
                        node.contains("<rect"),
                        "updated node is not drawn as a box: {node}"
                    );
                    assert!(
                        !node.contains("<circle") && !node.contains("<polygon"),
                        "{node}"
                    );
                }
                fm_render_svg::SvgBackend::Scene => {
                    let source_index = format!("data-fm-source-index=\"{index}\"");
                    let node_path = svg
                        .split("<path")
                        .skip(1)
                        .filter_map(|tail| tail.split_once('>').map(|(tag, _)| tag))
                        .find(|tag| {
                            tag.contains("data-fm-source-kind=\"node\"")
                                && tag.contains(&source_index)
                        })
                        .expect("node geometry");
                    let data = node_path.split_once(" d=\"").expect("node path data").1;
                    let data = data
                        .split('"')
                        .next()
                        .expect("path attribute closing quote");
                    let commands: String = data.chars().filter(char::is_ascii_alphabetic).collect();
                    assert_eq!(
                        commands, "MLQLQLQLQZ",
                        "expected the box's four straight sides and rounded corners: {node_path}"
                    );
                }
            }
        }
        for element in svg.split("<text").skip(1) {
            let (_, contents) = element.split_once('>').expect("text opening tag");
            let (contents, _) = contents.split_once("</text>").expect("text closing tag");
            for stale in ["Retired", "Removed", "Blank", "Renamed"] {
                assert!(
                    !contents.contains(stale),
                    "{backend:?} drew obsolete text or a cleared node's ID: {contents}"
                );
            }
        }
    }
}

#[test]
fn dot_fontcolor_reaches_node_and_edge_text_in_both_svg_paths() {
    let ir = fm_parser::parse(
        r##"digraph G {
            A [label="Alpha", fontcolor="#123456", fillcolor="#ddeeff", color="#445566"];
            B [label="Beta"];
            A -> B [label="Caption", fontcolor="#abcdef", color="#fedcba"];
        }"##,
    )
    .ir;
    let direct = fm_render_svg::render_svg(&ir);
    let layout = fm_layout::layout_diagram(&ir);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let from_scene =
        fm_render_svg::render_scene_to_svg(&scene, &fm_render_svg::SvgRenderConfig::default());

    for svg in [&direct, &from_scene] {
        for (label, color) in [("Alpha", "#123456"), ("Caption", "#abcdef")] {
            let element = text_element_drawing(svg, label);
            let style = style_attribute(element).replace(' ', "");
            assert!(
                style
                    .split(';')
                    .any(|property| property == format!("fill:{color}")),
                "{label} did not receive its DOT fontcolor: {element}"
            );
        }
        let control = text_element_drawing(svg, "Beta");
        assert!(!control.contains("#123456") && !control.contains("#abcdef"));
    }

    let shape = element_containing(&direct, "<rect", "fm-node");
    let shape_style = style_attribute(shape).replace(' ', "");
    assert!(shape_style.contains("fill:#ddeeff"), "{shape}");
    assert!(shape_style.contains("stroke:#445566"), "{shape}");
    assert!(
        !shape_style.contains("#123456"),
        "text color repainted the shape"
    );
}

#[test]
fn dot_point_sizes_reach_node_and_edge_text_in_both_svg_paths_as_pixels() {
    let ir = fm_parser::parse(
        r#"digraph G {
            node [fontsize="18.75pt", fontname="monospace"];
            A [label="Alpha"];
            B [label="Beta", fontsize=9];
            A -> B [label="Caption", fontsize="12.375pt"];
        }"#,
    )
    .ir;
    let direct = fm_render_svg::render_svg(&ir);
    let layout = fm_layout::layout_diagram(&ir);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let from_scene =
        fm_render_svg::render_scene_to_svg(&scene, &fm_render_svg::SvgRenderConfig::default());

    for svg in [&direct, &from_scene] {
        for (label, expected) in [("Alpha", 25.0), ("Beta", 12.0), ("Caption", 16.5)] {
            let element = text_element_drawing(svg, label);
            let style = style_attribute(element).replace(' ', "");
            let declared_size = style.split(';').find_map(|property| {
                property
                    .strip_prefix("font-size:")
                    .map(|value| value.trim_end_matches("!important"))
                    .and_then(|value| value.strip_suffix("px"))
                    .and_then(|value| value.parse::<f32>().ok())
            });
            let attribute_size = element
                .split_once(" font-size=\"")
                .and_then(|(_, rest)| rest.split_once('"'))
                .and_then(|(value, _)| value.parse::<f32>().ok());
            let actual = declared_size.or(attribute_size).expect("SVG font size");
            assert!(
                (actual - expected).abs() < 0.001,
                "{label} did not use the shared pixel size {expected}: {element}"
            );
            assert!(
                !style.contains("pt"),
                "{label} retained DOT points after layout consumed CSS pixels: {element}"
            );
        }
    }
}

#[test]
fn source_palette_survives_standalone_scene_svg_and_backend_theme_adaptation() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig, ThemePreset};

    fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
        tag.split_once(&format!(" {name}=\""))
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(value, _)| value)
    }
    fn source_path<'a>(svg: &'a str, kind: &str, index: usize) -> &'a str {
        let index = index.to_string();
        svg.split("<path")
            .skip(1)
            .filter_map(|part| part.split_once('>').map(|(tag, _)| tag))
            .find(|tag| {
                attribute(tag, "data-fm-source-kind") == Some(kind)
                    && attribute(tag, "data-fm-source-index") == Some(index.as_str())
            })
            .expect("source-owned path")
    }

    let ir = fm_parser::parse(
        r##"%%{init:{themeVariables:{primaryColor:'#123456',primaryBorderColor:'#abcdef',primaryTextColor:'#fedcba',lineColor:'#789abc',clusterBkg:'#102030',clusterBorder:'#aabbcc',background:'#203040'}}}%%
flowchart LR
subgraph G[Container]
A[Alpha]:::special -->|request| B[Beta]
end
classDef default fill-opacity:0.5,stroke-opacity:0.25
classDef special fill:#ffffff,stroke:#ffffff,color:#0f172a
style A opacity:0.4
style G opacity:0.5,fill-opacity:0.6,stroke-opacity:0.8
linkStyle 0 opacity:0.5,stroke-opacity:0.4
"##,
    ).ir;
    let layout = fm_layout::layout_diagram(&ir);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let alpha = ir.nodes.iter().position(|node| node.id == "A").unwrap();
    let beta = ir.nodes.iter().position(|node| node.id == "B").unwrap();
    for theme in [ThemePreset::Default, ThemePreset::Dark] {
        for embed_theme_css in [false, true] {
            let config = SvgRenderConfig {
                backend: SvgBackend::Scene,
                theme,
                embed_theme_css,
                semantic_colors: false,
                ..Default::default()
            };
            for svg in [
                fm_render_svg::render_scene_to_svg(&scene, &config),
                fm_render_svg::render_svg_with_layout(&ir, &layout, &config),
            ] {
                for (tag, property, expected) in [
                    (source_path(&svg, "node", alpha), "fill", "#ffffff"),
                    (source_path(&svg, "node", alpha), "stroke", "#ffffff"),
                    (source_path(&svg, "node", beta), "fill", "#123456"),
                    (source_path(&svg, "node", beta), "stroke", "#abcdef"),
                    (source_path(&svg, "edge", 0), "stroke", "#789abc"),
                    (source_path(&svg, "cluster", 0), "fill", "#102030"),
                    (source_path(&svg, "cluster", 0), "stroke", "#aabbcc"),
                    (text_element_drawing(&svg, "Alpha"), "fill", "#0f172a"),
                    (text_element_drawing(&svg, "Beta"), "fill", "#fedcba"),
                    (text_element_drawing(&svg, "Container"), "fill", "#fedcba"),
                    (text_element_drawing(&svg, "request"), "fill", "#fedcba"),
                ] {
                    assert_eq!(attribute(tag, property), Some(expected), "{tag}");
                    assert!(
                        style_attribute(tag).contains(&format!("{property}:{expected}")),
                        "source paint must win over embedded theme CSS: {tag}"
                    );
                }
                for (tag, property, expected) in [
                    (source_path(&svg, "node", alpha), "fill-opacity", 0.2_f32),
                    (source_path(&svg, "node", alpha), "stroke-opacity", 0.1),
                    (source_path(&svg, "edge", 0), "stroke-opacity", 0.2),
                    (source_path(&svg, "cluster", 0), "fill-opacity", 0.3),
                    (source_path(&svg, "cluster", 0), "stroke-opacity", 0.4),
                    (text_element_drawing(&svg, "Alpha"), "fill-opacity", 0.4),
                ] {
                    let actual: f32 = attribute(tag, property).unwrap().parse().unwrap();
                    assert!((actual - expected).abs() < 1e-6, "{tag}");
                    assert_eq!(
                        attribute(tag, "opacity"),
                        None,
                        "source alpha applied twice"
                    );
                }
                let edge = source_path(&svg, "edge", 0);
                let marker_id = attribute(edge, "marker-end")
                    .and_then(|value| value.strip_prefix("url(#"))
                    .and_then(|value| value.strip_suffix(')'))
                    .expect("edge marker");
                let marker = svg
                    .split("<marker ")
                    .find(|part| part.starts_with(&format!("id=\"{marker_id}\"")))
                    .and_then(|part| part.split_once("</marker>"))
                    .map(|(marker, _)| marker)
                    .expect("marker definition");
                assert!(
                    marker.contains("fill=\"#789abc\""),
                    "shaft and endpoint disagree: {marker}"
                );
            }
        }
    }
}

#[test]
fn named_source_palettes_and_document_surfaces_survive_scene_detachment() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig, ThemePreset};

    for (name, background, text, fill, stroke, edge) in [
        (
            "DaRk", "#0f172a", "#f8fafc", "#1e293b", "#64748b", "#94a3b8",
        ),
        (
            "forest", "#f5f5dc", "#2d4a22", "#d4edbc", "#4a7c31", "#6b8e23",
        ),
        (
            "classic", "#ffffff", "#333333", "#ECECFF", "#9370DB", "#333333",
        ),
        (
            "BLUEPRINT",
            "#00264d",
            "#ffffff",
            "#003366",
            "#ffffff",
            "#ffffff",
        ),
    ] {
        let source = format!(
            "%%{{init:{{theme:'{name}'}}}}%%\nflowchart LR\nA[Alpha] -->|request| B[Beta]\n"
        );
        let parsed = fm_parser::parse(&source);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let layout = fm_layout::layout_diagram(&parsed.ir);
        let scene = fm_layout::build_render_scene(&parsed.ir, &layout);
        assert_eq!(scene.background.as_deref(), Some(background));
        for embed_theme_css in [false, true] {
            let config = SvgRenderConfig {
                backend: SvgBackend::Scene,
                // A caller palette must not replace an explicit source palette, even once
                // the semantic IR has been discarded by a scene-based integration.
                theme: ThemePreset::Neon,
                embed_theme_css,
                semantic_colors: false,
                padding: 37.0,
                ..Default::default()
            };
            for svg in [
                fm_render_svg::render_scene_to_svg(&scene, &config),
                fm_render_svg::render_svg_with_layout(&parsed.ir, &layout, &config),
            ] {
                let node = element_containing(&svg, "<path", "data-fm-source-kind=\"node\"");
                for (element, property, expected) in [
                    (node, "fill", fill),
                    (node, "stroke", stroke),
                    (
                        element_containing(&svg, "<path", "data-fm-source-kind=\"edge\""),
                        "stroke",
                        edge,
                    ),
                    (text_element_drawing(&svg, "Alpha"), "fill", text),
                    (text_element_drawing(&svg, "request"), "fill", text),
                ] {
                    assert!(
                        element.contains(&format!(" {property}=\"{expected}\"")),
                        "{name} lost its {property} in {element}"
                    );
                    assert!(style_attribute(element).contains(&format!("{property}:{expected}")));
                }
                if embed_theme_css {
                    assert!(
                        svg.replace(' ', "")
                            .contains(&format!("--fm-bg:{background};"))
                    );
                } else {
                    let surface = element_containing(&svg, "<rect", "fm-background");
                    assert!(
                        surface.contains(&format!(" fill=\"{background}\"")),
                        "{surface}"
                    );
                    let width = scene.bounds.width + 74.0;
                    let actual_width: f32 = surface
                        .split_once(" width=\"")
                        .unwrap()
                        .1
                        .split('"')
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    assert!(
                        (actual_width - width).abs() < 0.01,
                        "background must include padding: {surface}"
                    );
                }
            }
        }
    }
}

#[test]
fn source_background_precedence_transparency_and_invalid_paints_are_explicit() {
    use fm_render_svg::{SvgRenderConfig, ThemePreset};

    for (theme, variable, expected) in [
        (Some("dark"), None, Some("#0f172a")),
        (Some("dark"), Some("#20406080"), Some("#20406080")),
        (Some("dark"), Some("NoNe"), Some("transparent")),
        (
            Some("dark"),
            Some("url(https://invalid.example/paint)"),
            Some("#0f172a"),
        ),
        (Some("unknown"), None, None),
        (None, Some("not-a-color"), None),
        (None, Some("none"), Some("transparent")),
        (None, None, None),
    ] {
        let mut ir = fm_parser::parse("flowchart LR\nA[Alpha]-->B[Beta]").ir;
        ir.meta.theme_overrides.theme = theme.map(str::to_owned);
        if let Some(background) = variable {
            ir.meta
                .theme_overrides
                .theme_variables
                .insert("background".into(), background.into());
        }
        let layout = fm_layout::layout_diagram(&ir);
        let mut scene = fm_layout::build_render_scene(&ir, &layout);
        assert_eq!(
            scene.background.as_deref(),
            expected,
            "{theme:?}, {variable:?}"
        );
        let config = SvgRenderConfig {
            theme: ThemePreset::Forest,
            embed_theme_css: false,
            ..Default::default()
        };
        let svg = fm_render_svg::render_scene_to_svg(&scene, &config);
        let surface = element_containing(&svg, "<rect", "fm-background");
        assert!(surface.contains(&format!("fill=\"{}\"", expected.unwrap_or("#f5f5dc"))));
        // RenderScene is public and can also come from an external author. Its new background
        // field must pass the same paint sanitizer as source-derived palette variables.
        for (paint, expected) in [
            ("none", "transparent"),
            ("rgba(12,34,56,0.4)", "rgba(12,34,56,0.4)"),
            ("not-a-color", "#f5f5dc"),
            ("rgb(NaN,0,0)", "#f5f5dc"),
            ("rgb(1,2)", "#f5f5dc"),
            ("red;stroke:url(https://invalid.example/paint)", "#f5f5dc"),
        ] {
            scene.background = Some(paint.into());
            let svg = fm_render_svg::render_scene_to_svg(&scene, &config);
            let surface = element_containing(&svg, "<rect", "fm-background");
            assert!(
                surface.contains(&format!("fill=\"{expected}\"")),
                "{paint}: {surface}"
            );
            assert!(!svg.contains("invalid.example"));
        }
    }
}

#[test]
fn invalid_source_palette_variables_preserve_named_theme_across_svg_paths() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig};

    for source in [
        "flowchart LR\nsubgraph G[Container]\nA{Decision} -->|request| B[Beta]\nend\n",
        "pie\n\"Alpha\" : 3\n\"Beta\" : 2\n",
        "sankey-beta\nAlpha,Beta,3\nAlpha,Gamma,2\n",
    ] {
        let mut baseline_ir = fm_parser::parse(source).ir;
        baseline_ir.meta.theme_overrides.theme = Some("dark".into());
        let layout = fm_layout::layout_diagram(&baseline_ir);
        let baseline_scene = fm_layout::build_render_scene(&baseline_ir, &layout);
        for invalid in ["notacolor", "rgb(1,2)", "rgb(NaN,0,0)", "hsl(15,25,35)"] {
            let mut ir = baseline_ir.clone();
            for key in [
                "background",
                "primaryColor",
                "primaryBorderColor",
                "primaryTextColor",
                "lineColor",
                "clusterBkg",
                "clusterBorder",
                "pie1",
                "pie2",
            ] {
                ir.meta
                    .theme_overrides
                    .theme_variables
                    .insert(key.into(), invalid.into());
            }
            let scene = fm_layout::build_render_scene(&ir, &layout);
            for embed_theme_css in [false, true] {
                for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
                    let config = SvgRenderConfig {
                        backend,
                        embed_theme_css,
                        ..Default::default()
                    };
                    assert_eq!(
                        fm_render_svg::render_svg_with_layout(&ir, &layout, &config),
                        fm_render_svg::render_svg_with_layout(&baseline_ir, &layout, &config),
                        "invalid {invalid:?} changed the {backend:?} palette for {source}"
                    );
                }
                let config = SvgRenderConfig {
                    embed_theme_css,
                    ..Default::default()
                };
                assert_eq!(
                    fm_render_svg::render_scene_to_svg(&scene, &config),
                    fm_render_svg::render_scene_to_svg(&baseline_scene, &config),
                    "invalid {invalid:?} survived scene detachment for {source}"
                );
            }
        }
    }
}

#[test]
fn source_palette_none_disables_generic_and_accent_paints() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig};

    fn assert_disabled(element: &str, property: &str) {
        assert!(
            ["none", "transparent"]
                .iter()
                .any(|paint| element.contains(&format!(" {property}=\"{paint}\""))),
            "source none was replaced by a visible {property}: {element}"
        );
    }

    for source in [
        "flowchart LR\nsubgraph G[Container]\nA[Alpha] -->|request| B[Beta]\nend\n",
        "pie\n\"Alpha\" : 3\n\"Beta\" : 2\n",
    ] {
        let mut ir = fm_parser::parse(source).ir;
        ir.meta.theme_overrides.theme = Some("forest".into());
        for key in [
            "background",
            "primaryColor",
            "primaryBorderColor",
            "primaryTextColor",
            "lineColor",
            "clusterBkg",
            "clusterBorder",
            "pie1",
            "pie2",
        ] {
            ir.meta
                .theme_overrides
                .theme_variables
                .insert(key.into(), " NoNe ".into());
        }
        let layout = fm_layout::layout_diagram(&ir);
        let scene = fm_layout::build_render_scene(&ir, &layout);
        assert_eq!(scene.background.as_deref(), Some("transparent"));
        let config = SvgRenderConfig {
            embed_theme_css: false,
            semantic_colors: false,
            ..Default::default()
        };
        for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
            let config = SvgRenderConfig {
                backend,
                ..config.clone()
            };
            let direct = fm_render_svg::render_svg_with_layout(&ir, &layout, &config);
            let detached = fm_render_svg::render_scene_to_svg(&scene, &config);
            for (svg, from_scene) in [(&direct, backend == SvgBackend::Scene), (&detached, true)] {
                assert_disabled(element_containing(svg, "<rect", "fm-background"), "fill");
                if ir.diagram_type == fm_core::DiagramType::Flowchart {
                    let node = if from_scene {
                        element_containing(svg, "<path", "data-fm-source-kind=\"node\"")
                    } else {
                        element_containing(svg, "<rect", "fm-node")
                    };
                    assert_disabled(node, "fill");
                    assert_disabled(node, "stroke");
                    let edge = element_containing(
                        svg,
                        "<path",
                        if from_scene {
                            "data-fm-source-kind=\"edge\""
                        } else {
                            "fm-edge"
                        },
                    );
                    assert_disabled(edge, "stroke");
                    let cluster = if from_scene {
                        element_containing(svg, "<path", "data-fm-source-kind=\"cluster\"")
                    } else {
                        element_containing(svg, "<rect", "fm-cluster")
                    };
                    assert_disabled(cluster, "fill");
                    assert_disabled(cluster, "stroke");
                    for label in ["Alpha", "Beta", "Container", "request"] {
                        assert_disabled(text_element_drawing(svg, label), "fill");
                    }
                } else {
                    let slice = element_containing(
                        svg,
                        "<path",
                        if from_scene {
                            "data-fm-source-kind=\"node\""
                        } else {
                            "fm-pie-slice"
                        },
                    );
                    assert_disabled(slice, "fill");
                    assert_disabled(slice, "stroke");
                }
            }
        }
    }
}

#[test]
fn source_theme_keeps_detached_sequence_annotations_on_the_same_surface() {
    let parsed = fm_parser::parse(
        "%%{init:{theme:'dark'}}%%\nsequenceDiagram\nautonumber\nparticipant A as Alice\nparticipant B as Bob\nloop retry\nA->>+B: request\nNote over A,B: annotated\nB-->>-A: reply\nend\n",
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let layout = fm_layout::layout_diagram(&parsed.ir);
    let scene = fm_layout::build_render_scene(&parsed.ir, &layout);
    let svg =
        fm_render_svg::render_scene_to_svg(&scene, &fm_render_svg::SvgRenderConfig::default());
    for label in ["Alice", "Bob", "request", "reply", "annotated", "loop"] {
        let element = text_element_drawing(&svg, label);
        assert!(
            element.contains("fill=\"#f8fafc\""),
            "dark sequence label lost contrast: {element}"
        );
    }
    for label in ["1", "2"] {
        let element = text_element_drawing(&svg, label);
        assert!(
            element.contains("fill=\"#0f172a\""),
            "counter must retain its inverted foreground: {element}"
        );
    }
    let numbers = svg
        .split("id=\"sequence-numbers\"")
        .nth(1)
        .unwrap()
        .split("</g>")
        .next()
        .unwrap();
    assert!(
        numbers.contains("fill=\"#94a3b8\""),
        "counter background was replaced: {numbers}"
    );
}
