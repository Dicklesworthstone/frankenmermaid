//! GPU text must preserve the typography and authored rows drawn by Canvas2D.

use fm_core::{FontMetrics, MermaidDiagramIr};
use fm_layout::{DiagramLayout, LayoutConfig};
use fm_render_canvas::{
    Canvas2dRenderer, CanvasRenderConfig, DrawOperation, GlyphFace, GpuRenderPlan, GpuTextQuad,
    GpuTextRun, GpuTextSource, MockCanvas2dContext,
};

struct CanvasRow {
    text: String,
    x: f32,
    y: f32,
    font: String,
}

fn configured_layout(ir: &MermaidDiagramIr, config: &CanvasRenderConfig) -> DiagramLayout {
    fm_layout::layout_diagram_with_config(
        ir,
        LayoutConfig {
            font_metrics: Some(config.font_metrics()),
            ..Default::default()
        },
    )
}

fn canvas_rows(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    config: &CanvasRenderConfig,
) -> Vec<CanvasRow> {
    assert!(!config.auto_fit);
    let mut context = MockCanvas2dContext::new(1600.0, 1200.0);
    Canvas2dRenderer::new(config.clone()).render(layout, ir, &mut context);
    let mut font = String::new();
    let mut rows = Vec::new();
    for operation in context.operations() {
        match operation {
            DrawOperation::SetFont(value) => font.clone_from(value),
            DrawOperation::FillText(text, x, y) => rows.push(CanvasRow {
                text: text.clone(),
                // These fixtures have no graph edge-label collision placement, so the Canvas
                // world offset is exactly its padding minus the shared layout origin.
                x: (*x - config.padding) as f32 + layout.bounds.x,
                y: (*y - config.padding) as f32 + layout.bounds.y,
                font: font.clone(),
            }),
            _ => {}
        }
    }
    rows
}

fn quads<'a>(plan: &'a GpuRenderPlan, run: &GpuTextRun) -> &'a [GpuTextQuad] {
    &plan.text_quads[run.first_quad as usize..(run.first_quad + run.quad_count) as usize]
}

fn run_text(plan: &GpuRenderPlan, run: &GpuTextRun) -> String {
    quads(plan, run)
        .iter()
        .map(|quad| {
            plan.glyph_atlas
                .cells
                .iter()
                .find(|cell| cell.uv_min == quad.uv_min && cell.uv_max == quad.uv_max)
                .map(|cell| {
                    assert_eq!(
                        cell.face_index, run.face_index,
                        "a glyph sampled a different face"
                    );
                    cell.glyph
                })
                .expect("every emitted quad must address its glyph")
        })
        .collect()
}

fn metrics_at_size(config: &CanvasRenderConfig, font_size: f32) -> FontMetrics {
    let mut metrics = config.font_metrics().config().clone();
    metrics.font_size = font_size;
    FontMetrics::new(metrics)
}

fn glyph_width(metrics: &FontMetrics, glyph: char) -> f32 {
    metrics.estimate_width(glyph.encode_utf8(&mut [0; 4]))
}

fn assert_near(actual: f32, expected: f32) {
    assert!(
        (actual - expected).abs() < 0.02,
        "actual {actual}, expected {expected}"
    );
}

fn assert_centered_row(
    plan: &GpuRenderPlan,
    run: &GpuTextRun,
    canvas: &CanvasRow,
    config: &CanvasRenderConfig,
    font_size: f32,
) {
    let text = run_text(plan, run);
    assert_eq!(text, canvas.text);
    assert!(canvas.font.starts_with(&format!("{font_size}px ")));
    let metrics = metrics_at_size(config, font_size);
    let glyphs = quads(plan, run);
    assert_eq!(glyphs.len(), text.chars().count());
    let mut pen_x = canvas.x - metrics.estimate_width(&text) * 0.5;
    for (quad, glyph) in glyphs.iter().zip(text.chars()) {
        let advance = glyph_width(&metrics, glyph);
        assert_near(quad.center[0], pen_x + advance * 0.5);
        assert_near(quad.center[1], canvas.y);
        assert_eq!(quad.half_extent, [font_size * 0.5; 2]);
        pen_x += advance;
    }
}

#[test]
fn configured_xy_bar_values_follow_their_own_signed_marks_on_all_graphical_paths() {
    use fm_layout::TextAlign;
    use fm_render_svg::{SvgBackend, SvgRenderConfig, render_svg_with_layout};

    let config = CanvasRenderConfig {
        auto_fit: false,
        padding: 0.0,
        ..Default::default()
    };
    for orientation in ["", " horizontal"] {
        for outside in [false, true] {
            let source = format!(
                "---\nconfig:\n  xyChart:\n    showDataLabel: true\n    showDataLabelOutsideBar: {outside}\n---\n\
                 xychart-beta{orientation}\nx-axis [A, B]\ny-axis -100 --> 100\n\
                 bar [-73, 37]\nbar [61, 83]\nline [-13, 59]\n",
            );
            let parsed = fm_parser::parse(&source);
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
            let ir = parsed.ir;
            let meta = ir.xy_chart_meta.as_ref().unwrap();
            let mut layout = configured_layout(&ir, &config);
            // A caller can supply a layout with an omitted mark. The next bar keeps its
            // original value and node identity rather than inheriting the omitted value.
            let missing = meta.series[1].nodes[0].0;
            layout.nodes.retain(|node| node.node_index != missing);
            let rows =
                fm_layout::xychart_bar_value_rows(&ir, meta, &layout, &config.font_metrics());
            let values: Vec<_> = rows.iter().map(|row| row.text.as_str()).collect();
            assert_eq!(values, ["-73", "37", "83"]);
            let canvas = canvas_rows(&ir, &layout, &config);
            let gpu = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            let node_runs: Vec<_> = gpu
                .text_runs
                .iter()
                .filter(|run| run.source == GpuTextSource::Node)
                .collect();
            assert_eq!(node_runs.len(), rows.len());

            for (row, run) in rows.iter().zip(node_runs) {
                let bar = layout
                    .nodes
                    .iter()
                    .find(|node| node.node_index == row.index)
                    .unwrap()
                    .bounds;
                let negative = row.text.starts_with('-');
                if meta.horizontal {
                    let right = outside != negative;
                    let align = if right {
                        TextAlign::Start
                    } else {
                        TextAlign::End
                    };
                    assert_eq!(row.align, align);
                    let end = if negative { bar.x } else { bar.x + bar.width };
                    assert_eq!(row.anchor.0 > end, right);
                } else {
                    assert_near(row.anchor.0, bar.center().x);
                    let end = if negative { bar.y + bar.height } else { bar.y };
                    assert_eq!(row.anchor.1 > end, outside == negative);
                }
                assert_eq!(run.node_index as usize, row.index);
                assert_eq!(run_text(&gpu, run), row.text);
                assert!(canvas.iter().any(|painted| painted.text == row.text));
            }

            for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
                let svg = render_svg_with_layout(
                    &ir,
                    &layout,
                    &SvgRenderConfig {
                        backend,
                        ..Default::default()
                    },
                );
                for value in &values {
                    assert!(
                        svg.contains(&format!(">{value}</text>")),
                        "{backend:?}: {value}"
                    );
                }
                assert!(!svg.contains(">61</text>"));
                assert!(!svg.contains(">-13</text>"));
                if backend == SvgBackend::LegacyLayout {
                    assert_eq!(svg.matches("class=\"fm-xychart-bar-value\"").count(), 3);
                    let first_value = svg.find("class=\"fm-xychart-bar-value\"").unwrap();
                    let last_point = svg.rfind("class=\"fm-xychart-point\"").unwrap();
                    assert!(first_value > last_point);
                }
            }
        }
    }
}

#[test]
fn dot_fontcolor_reaches_gpu_node_and_edge_glyphs_with_alpha_once() {
    let ir = fm_parser::parse(
        r##"digraph G {
            node [fontcolor="#ff000080"];
            A [label="Alpha"];
            B [label="Beta", fontcolor="#00ff00"];
            A -> B [label="Caption", fontcolor="#0000ff40", color="#ff00ff"];
        }"##,
    )
    .ir;
    let config = CanvasRenderConfig {
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let plan = GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config);
    for (source, index, label, color) in [
        (
            GpuTextSource::Node,
            0,
            "Alpha",
            [1.0, 0.0, 0.0, 128.0 / 255.0],
        ),
        (GpuTextSource::Node, 1, "Beta", [0.0, 1.0, 0.0, 1.0]),
        (
            GpuTextSource::Edge,
            0,
            "Caption",
            [0.0, 0.0, 1.0, 64.0 / 255.0],
        ),
    ] {
        let run = plan
            .text_runs
            .iter()
            .find(|run| run.source == source && run.node_index == index)
            .unwrap_or_else(|| panic!("missing GPU label {label}"));
        assert_eq!(run_text(&plan, run), label);
        let glyphs = quads(&plan, run);
        assert!(!glyphs.is_empty());
        for glyph in glyphs {
            for (actual, expected) in glyph.color.into_iter().zip(color) {
                assert!(
                    (actual - expected).abs() < 1e-6,
                    "{label}: {:?}",
                    glyph.color
                );
            }
        }
    }
}

#[test]
fn dot_point_sizes_reach_layout_canvas_and_both_gpu_paths_in_pixels() {
    let ir = fm_parser::parse(
        r#"digraph G {
            D [label="Control"];
            node [fontsize="18.75pt", fontname="monospace"];
            A [label="MMMMMMMM"];
            B [label="Beta", fontsize=9];
            A -> B [label="Caption", fontsize="12.375pt", fontname="monospace"];
        }"#,
    )
    .ir;
    let config = CanvasRenderConfig {
        font_family: "monospace".into(),
        font_size: 11.0,
        line_height: 1.6,
        auto_fit: false,
        ..Default::default()
    };
    let metrics = config.font_metrics();
    let layout = configured_layout(&ir, &config);
    let scene = fm_layout::build_render_scene_with_metrics(&ir, &layout, &metrics);
    let canvas = canvas_rows(&ir, &layout, &config);
    let expected_nodes = [
        ("A", "MMMMMMMM", 25.0),
        ("B", "Beta", 12.0),
        ("D", "Control", 11.0),
    ];
    for (id, label, size) in expected_nodes {
        let index = ir.nodes.iter().position(|node| node.id == id).unwrap();
        assert_near(
            ir.effective_node_font_metrics(index, &metrics).font_size(),
            size,
        );
        let expected_metrics = metrics_at_size(&config, size);
        let bounds = layout
            .nodes
            .iter()
            .find(|node| node.node_index == index)
            .unwrap()
            .bounds;
        assert!(
            bounds.width >= expected_metrics.estimate_width(label),
            "{label} is wider than its layout box after converting DOT points"
        );
        assert!(bounds.height >= expected_metrics.estimate_height(label));
        let painted = canvas.iter().find(|row| row.text == label).unwrap();
        assert!(
            painted.font.starts_with(&format!("{size}px ")),
            "{label}: {}",
            painted.font
        );
    }
    let caption = canvas.iter().find(|row| row.text == "Caption").unwrap();
    assert!(caption.font.starts_with("16.5px "), "{}", caption.font);

    for plan in [
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
        GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
    ] {
        for (id, label, size) in expected_nodes {
            let index = ir.nodes.iter().position(|node| node.id == id).unwrap();
            let run = plan
                .text_runs
                .iter()
                .find(|run| run.source == GpuTextSource::Node && run.node_index as usize == index)
                .unwrap();
            assert_eq!(run_text(&plan, run), label);
            assert!(
                quads(&plan, run)
                    .iter()
                    .all(|quad| quad.half_extent == [size * 0.5; 2]),
                "GPU must draw {label} at {size}px"
            );
        }
        let run = plan
            .text_runs
            .iter()
            .find(|run| run.source == GpuTextSource::Edge && run.node_index == 0)
            .unwrap();
        assert_eq!(run_text(&plan, run), "Caption");
        assert!(
            quads(&plan, run)
                .iter()
                .all(|quad| quad.half_extent == [16.5 * 0.5; 2])
        );
    }
}

#[test]
fn gpu_multiline_nodes_match_canvas_with_blank_rows_and_declared_sizes() {
    let ir = fm_parser::parse(
        "flowchart TB\n A[\"First 界<br/><br/>Last line\"] --> B[\"Other<br/>Lines\"]\n \
         classDef emphasis font-size:32px\n class A emphasis\n",
    )
    .ir;
    assert!(
        ir.labels
            .iter()
            .any(|label| label.text == "First 界\n\nLast line")
    );
    let config = CanvasRenderConfig {
        font_size: 18.0,
        line_height: 1.75,
        padding: 13.0,
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let plan = GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config);
    let canvas = canvas_rows(&ir, &layout, &config);
    for (node_id, expected, size, row_steps) in [
        ("A", ["First 界", "Last line"], 32.0, 2.0),
        ("B", ["Other", "Lines"], 18.0, 1.0),
    ] {
        let index = ir.nodes.iter().position(|node| node.id == node_id).unwrap();
        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == GpuTextSource::Node && run.node_index as usize == index)
            .collect();
        assert_eq!(runs.len(), expected.len(), "one run for each visible row");
        for (run, text) in runs.iter().zip(expected) {
            let reference = canvas.iter().find(|row| row.text == text).unwrap();
            assert_centered_row(&plan, run, reference, &config, size);
        }
        assert_near(
            quads(&plan, runs[1])[0].center[1] - quads(&plan, runs[0])[0].center[1],
            size * config.line_height as f32 * row_steps,
        );
    }
    for (index, run) in plan.text_runs.iter().enumerate() {
        assert!(
            run.quad_count > 0,
            "blank rows reserve space without empty draw calls"
        );
        assert!(
            quads(&plan, run)
                .iter()
                .all(|quad| quad.run_index as usize == index)
        );
    }
    assert!(
        plan.glyph_atlas
            .cells
            .iter()
            .all(|cell| !cell.glyph.is_control())
    );
    for quad in &plan.text_quads {
        assert!(quad.center[0] - quad.half_extent[0] >= plan.bounds.x - 0.001);
        assert!(quad.center[1] - quad.half_extent[1] >= plan.bounds.y - 0.001);
        assert!(quad.center[0] + quad.half_extent[0] <= plan.bounds.x + plan.bounds.width + 0.001);
        assert!(quad.center[1] + quad.half_extent[1] <= plan.bounds.y + plan.bounds.height + 0.001);
    }
}

#[test]
fn gpu_long_unicode_labels_use_the_configured_monospace_or_proportional_metrics() {
    let label = ["iiiiWWWW 東京 é narrow and WIDE"; 5].join(" ");
    let ir = fm_parser::parse(&format!("flowchart LR\n A[\"{label}\"]\n")).ir;
    for family in ["monospace", "serif", "sans-serif"] {
        for size in [11.0, 31.0] {
            let config = CanvasRenderConfig {
                font_family: family.to_string(),
                font_size: size,
                auto_fit: false,
                ..Default::default()
            };
            let layout = configured_layout(&ir, &config);
            let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            let run = plan
                .text_runs
                .iter()
                .find(|run| run.source == GpuTextSource::Node)
                .unwrap();
            let rows = canvas_rows(&ir, &layout, &config);
            // 1e0dc058 composes long node labels into wrapped paragraphs, so the label can
            // span several canvas rows. Match the reference to the Node run under test (its
            // first row) instead of the whole label, keeping the centring + glyph-metric checks.
            let run_glyphs = run_text(&plan, run);
            let reference = rows.iter().find(|row| row.text == run_glyphs).unwrap();
            assert_centered_row(&plan, run, reference, &config, size as f32);
            assert!(reference.font.ends_with(family));
            let glyphs = quads(&plan, run);
            let narrow_step = glyphs[1].center[0] - glyphs[0].center[0];
            let wide_step = glyphs[6].center[0] - glyphs[5].center[0];
            if family == "monospace" {
                assert_near(narrow_step, wide_step);
            } else {
                assert!(wide_step > narrow_step * 2.0);
            }
            if size > 15.0 {
                assert!(
                    plan.glyph_atlas.cell_px > 32,
                    "large configured fonts need sharp atlas cells"
                );
            }
        }
    }
}

#[test]
fn gpu_sequence_notes_keep_measured_wrapping_and_configured_line_height() {
    let ir = fm_parser::parse(
        "sequenceDiagram\n participant A\n participant B\n \
         Note left of A: Customer checks the current account balance before approving a payment<br/><br/>Finish\n \
         A->>B: Continue\n",
    )
    .ir;
    let config = CanvasRenderConfig {
        font_family: "monospace".to_string(),
        font_size: 22.0,
        line_height: 1.75,
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let note = &layout.extensions.sequence_notes[0];
    assert!(
        note.text.lines().count() > 3,
        "the fixture must exercise automatic wrapping"
    );
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    let rows = canvas_rows(&ir, &layout, &config);
    let runs: Vec<_> = plan
        .text_runs
        .iter()
        .filter(|run| run.source == GpuTextSource::SequenceNote)
        .collect();
    let expected: Vec<_> = note.text.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(runs.len(), expected.len());
    let font_size = config.font_size as f32 * fm_layout::LayoutSequenceNote::FONT_SCALE;
    let metrics = metrics_at_size(&config, font_size);
    for (run, text) in runs.into_iter().zip(expected) {
        assert_eq!(run_text(&plan, run), text);
        let reference = rows.iter().find(|row| row.text == text).unwrap();
        let first = &quads(&plan, run)[0];
        assert_near(
            first.center[0] - glyph_width(&metrics, text.chars().next().unwrap()) * 0.5,
            reference.x,
        );
        assert_near(first.center[1] - font_size * 0.5, reference.y);
        assert_near(first.half_extent[1] * 2.0, font_size);
    }
}

#[test]
fn gpu_multiline_sequence_messages_match_canvas_secondary_text() {
    let ir = fm_parser::parse(
        "sequenceDiagram\n participant A\n participant B\n A->>B: First<br/><br/>Last\n",
    )
    .ir;
    let config = CanvasRenderConfig {
        font_family: "monospace".to_string(),
        font_size: 20.0,
        line_height: 1.8,
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    let rows = canvas_rows(&ir, &layout, &config);
    let runs: Vec<_> = plan
        .text_runs
        .iter()
        .filter(|run| run.source == GpuTextSource::Edge)
        .collect();
    assert_eq!(runs.len(), 2);
    for (run, text) in runs.into_iter().zip(["First", "Last"]) {
        let reference = rows.iter().find(|row| row.text == text).unwrap();
        assert_centered_row(&plan, run, reference, &config, 17.0);
    }
}

#[test]
fn edge_faces_follow_the_cascade_on_every_graphical_text_path() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig, render_svg_with_layout};

    let config = CanvasRenderConfig {
        font_family: "sans-serif".into(),
        font_size: 20.0,
        auto_fit: false,
        ..Default::default()
    };
    for body in [
        "flowchart LR\nA -->|Styled| B\nB -->|FamilyOnly| C\nC -->|Inherited| D\n",
        "sequenceDiagram\nA->>B: Styled\nB->>C: FamilyOnly\nC->>D: Inherited\n",
    ] {
        let mut ir = fm_parser::parse(&format!(
            "{body}linkStyle default font-family:serif,font-weight:400\n\
             linkStyle 0 font-family:monospace,font-weight:700,font-style:italic,font-size:24px\n\
             linkStyle 1 font-family:monospace\n"
        ))
        .ir;
        ir.edges[0].inline_style = Some(Box::new(fm_core::parse_style_string(
            "font-weight:600;font-style:oblique",
        )));
        let layout = configured_layout(&ir, &config);
        let scene =
            fm_layout::build_render_scene_with_metrics(&ir, &layout, &config.font_metrics());
        let canvas = canvas_rows(&ir, &layout, &config);
        let expected = [
            ("Styled", "monospace", "600", "oblique", 24.0),
            ("FamilyOnly", "monospace", "400", "normal", 17.0),
            ("Inherited", "serif", "400", "normal", 17.0),
        ];
        for plan in [
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
        ] {
            for (index, &(text, family, weight, style, size)) in expected.iter().enumerate() {
                let row = canvas.iter().find(|row| row.text == text).unwrap();
                let run = plan
                    .text_runs
                    .iter()
                    .find(|run| {
                        run.source == GpuTextSource::Edge && run.node_index as usize == index
                    })
                    .unwrap();
                assert_face_matches_canvas(&plan, run, row);
                let face = &plan.glyph_atlas.faces[run.face_index as usize];
                assert_eq!(
                    (&*face.family, &*face.weight, &*face.style),
                    (family, weight, style)
                );
                assert!(
                    quads(&plan, run)
                        .iter()
                        .all(|quad| quad.half_extent == [size * 0.5; 2])
                );
            }
        }

        let mut context = MockCanvas2dContext::new(1600.0, 1200.0);
        Canvas2dRenderer::new(config.clone()).render_scene(&scene, &mut context);
        let mut font = String::new();
        let mut found = 0;
        for operation in context.operations() {
            match operation {
                DrawOperation::SetFont(value) => font.clone_from(value),
                DrawOperation::FillText(text, _, _) if expected.iter().any(|row| row.0 == text) => {
                    let direct = canvas.iter().find(|row| row.text == *text).unwrap();
                    assert_eq!(font, direct.font, "Scene Canvas font for {text}");
                    found += 1;
                }
                _ => {}
            }
        }
        assert_eq!(found, expected.len());

        for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
            for embed_theme_css in [false, true] {
                let svg = render_svg_with_layout(
                    &ir,
                    &layout,
                    &SvgRenderConfig {
                        backend,
                        embed_theme_css,
                        font_family: config.font_family.clone(),
                        font_size: config.font_size as f32,
                        ..Default::default()
                    },
                );
                for (text, family, weight, style, size) in expected {
                    let end = svg.find(&format!(">{text}</text>")).unwrap();
                    let start = svg[..end].rfind("<text ").unwrap();
                    let tag = &svg[start..end];
                    for (property, value) in [
                        ("font-family", family.to_string()),
                        ("font-weight", weight.to_string()),
                        ("font-size", size.to_string()),
                    ] {
                        assert!(
                            tag.contains(&format!("{property}=\"{value}\""))
                                || tag.contains(&format!("{property}:{value}")),
                            "{backend:?}: missing {property}={value} on {tag}"
                        );
                    }
                    if style != "normal" {
                        assert!(
                            tag.contains(&format!("font-style=\"{style}\""))
                                || tag.contains(&format!("font-style:{style}")),
                            "{backend:?}: missing {style} on {tag}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn edge_font_family_changes_rank_spacing_and_sequence_wrapping() {
    let config = CanvasRenderConfig {
        font_family: "sans-serif".into(),
        font_size: 20.0,
        auto_fit: false,
        ..Default::default()
    };
    for sequence in [false, true] {
        let caption = "iiiiiiiiiiii ".repeat(12);
        let body = if sequence {
            format!("sequenceDiagram\nA->>B: {caption}\n")
        } else {
            format!("flowchart LR\nA -->|{caption}| B\n")
        };
        let normal = configured_layout(&fm_parser::parse(&body).ir, &config);
        let monospace = configured_layout(
            &fm_parser::parse(&format!("{body}linkStyle 0 font-family:monospace\n")).ir,
            &config,
        );
        if sequence {
            let normal = normal.extensions.sequence_message(0).unwrap();
            let monospace = monospace.extensions.sequence_message(0).unwrap();
            assert_eq!(normal.font_size, monospace.font_size);
            assert!(monospace.text.lines().count() > normal.text.lines().count());
            assert!(monospace.bounds.height > normal.bounds.height);
        } else {
            assert!(monospace.bounds.width > normal.bounds.width);
        }
    }
}

#[test]
fn c4_edge_technology_keeps_its_italic_face_without_poisoning_the_canvas_font() {
    let config = CanvasRenderConfig {
        auto_fit: false,
        ..Default::default()
    };
    for style in ["normal", "italic", "oblique"] {
        let mut ir = fm_parser::parse(
            "C4Container\nSystem(a, \"Producer\")\nSystem(b, \"Consumer\")\nRel(a, b, \"Sends\", \"AMQP\")\n",
        ).ir;
        ir.edges[0].inline_style = Some(Box::new(fm_core::parse_style_string(&format!(
            "font-family:monospace;font-size:24px;font-weight:700;font-style:{style}"
        ))));
        let layout = configured_layout(&ir, &config);
        let scene =
            fm_layout::build_render_scene_with_metrics(&ir, &layout, &config.font_metrics());
        let canvas = canvas_rows(&ir, &layout, &config);
        let technology = canvas.iter().find(|row| row.text == "[AMQP]").unwrap();
        assert_eq!(technology.font, "italic 700 24px monospace");
        for plan in [
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
        ] {
            let runs: Vec<_> = plan
                .text_runs
                .iter()
                .filter(|run| run.source == GpuTextSource::Edge)
                .collect();
            assert_eq!(runs.len(), 2);
            for run in runs {
                let text = run_text(&plan, run);
                let row = canvas.iter().find(|row| row.text == text).unwrap();
                assert_face_matches_canvas(&plan, run, row);
            }
        }
    }
}

#[test]
fn malformed_edge_font_components_keep_valid_components_and_do_not_leak() {
    let mut ir = fm_parser::parse("flowchart LR\nA -->|Styled| B\nB -->|Control| C\n").ir;
    ir.edges[0].inline_style = Some(Box::new(fm_core::parse_style_string(
        "font-family:123 invalid;font-style:slanted;font-weight:700;font-size:24px",
    )));
    let config = CanvasRenderConfig {
        font_family: "sans-serif".into(),
        font_size: 20.0,
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let canvas = canvas_rows(&ir, &layout, &config);
    assert_eq!(
        canvas.iter().find(|row| row.text == "Styled").unwrap().font,
        "700 24px sans-serif"
    );
    assert_eq!(
        canvas
            .iter()
            .find(|row| row.text == "Control")
            .unwrap()
            .font,
        "17px sans-serif"
    );
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    for run in plan
        .text_runs
        .iter()
        .filter(|run| run.source == GpuTextSource::Edge)
    {
        let text = run_text(&plan, run);
        let row = canvas.iter().find(|row| row.text == text).unwrap();
        assert_face_matches_canvas(&plan, run, row);
    }
}

#[test]
fn gpu_node_faces_follow_the_style_cascade_and_share_cells_across_sizes() {
    let ir = fm_parser::parse(
        "flowchart LR\n A[Shared]:::emphasis\n B[Shared]:::secondary\n C[Shared]\n D[Shared]:::emphasis\n \
         classDef default font-family:serif,font-weight:400\n \
         classDef emphasis font-family:monospace,font-weight:700,font-style:italic\n \
         classDef secondary font-weight:600\n \
         style B font-family:sans-serif,font-style:oblique\n style D font-size:32px\n",
    ).ir;
    assert_eq!(ir.nodes.len(), 4);
    let config = CanvasRenderConfig {
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    let canvas = canvas_rows(&ir, &layout, &config);
    let expected = [
        ("A", "monospace", "700", "italic", 15.0),
        ("B", "sans-serif", "600", "oblique", 15.0),
        ("C", "serif", "400", "normal", 15.0),
        ("D", "monospace", "700", "italic", 32.0),
    ];
    let mut ids = Vec::new();
    for (id, family, weight, style, size) in expected {
        let index = ir.nodes.iter().position(|node| node.id == id).unwrap();
        let run = plan
            .text_runs
            .iter()
            .find(|run| run.source == GpuTextSource::Node && run.node_index as usize == index)
            .unwrap();
        assert_eq!(run_text(&plan, run), "Shared");
        assert_eq!(
            plan.glyph_atlas.faces[run.face_index as usize],
            GlyphFace {
                family: family.into(),
                weight: weight.into(),
                style: style.into()
            }
        );
        let prefix = if style == "normal" {
            String::new()
        } else {
            format!("{style} ")
        };
        let font = format!("{prefix}{weight} {size}px {family}");
        assert!(
            canvas
                .iter()
                .any(|row| row.text == "Shared" && row.font == font),
            "Canvas must draw the same declared face: {font}"
        );
        assert!(
            quads(&plan, run)
                .iter()
                .all(|quad| quad.half_extent == [size as f32 * 0.5; 2])
        );
        ids.push(run.face_index);
    }
    assert_eq!(ids[0], ids[3], "size does not create another raster face");
    assert_ne!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    assert_eq!(plan.glyph_atlas.faces.len(), 3);
    assert_eq!(
        plan.glyph_atlas.cells.len(),
        "Shared".chars().count() * 3,
        "duplicate labels and unrequested default faces add no cells"
    );
    assert_eq!(
        plan,
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
    );
}

fn assert_face_matches_canvas(plan: &GpuRenderPlan, run: &GpuTextRun, row: &CanvasRow) {
    let (prefix, family) = row
        .font
        .split_once("px ")
        .expect("Canvas font has a pixel size");
    let mut parts: Vec<_> = prefix.split_whitespace().collect();
    let size: f32 = parts.pop().unwrap().parse().unwrap();
    let style = parts
        .iter()
        .copied()
        .find(|part| matches!(*part, "italic" | "oblique"))
        .unwrap_or("normal");
    let weight = parts
        .iter()
        .copied()
        .find(|part| !matches!(*part, "normal" | "italic" | "oblique"))
        .unwrap_or("normal");
    let face = &plan.glyph_atlas.faces[run.face_index as usize];
    assert_eq!(
        (&*face.family, &*face.weight, &*face.style),
        (family, weight, style),
        "font mismatch for {}",
        row.text
    );
    assert_eq!(run_text(plan, run), row.text);
    for quad in quads(plan, run) {
        assert_near(quad.half_extent[1] * 2.0, size);
    }
}

#[test]
fn gpu_card_faces_keep_semantic_emphasis_and_declared_component_overrides() {
    let fixtures = [
        "classDiagram\n class Repository~T~ {\n <<interface>>\n +String identifier\n +fetch() List~T~\n +save()*\n }\n",
        "erDiagram\n CUSTOMER {\n string identifier PK\n int age\n }\n",
        "C4Context\n System(api, \"Catalog\", \"Stores product data\")\n",
        "requirementDiagram\n functionalRequirement Secure {\n id: SEC-007\n text: Preserve data\n risk: high\n verifymethod: test\n }\n",
    ];
    let config = CanvasRenderConfig {
        font_family: "serif".into(),
        auto_fit: false,
        ..Default::default()
    };
    for source in fixtures {
        // Both direct parsed sources and typed IR styling are public renderer inputs. The latter
        // must override row defaults independently, without changing their measured font sizes.
        for declared in [
            None,
            Some("font-weight:400;font-style:normal;font-family:monospace"),
            Some("font-weight:800;font-style:oblique;font-size:27px"),
        ] {
            let mut ir = fm_parser::parse(source).ir;
            assert_eq!(ir.nodes.len(), 1, "fixture must isolate one card");
            if let Some(style) = declared {
                ir.nodes[0].inline_style = Some(Box::new(fm_core::parse_style_string(style)));
            }
            let layout = configured_layout(&ir, &config);
            let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            let rows = canvas_rows(&ir, &layout, &config);
            let runs: Vec<_> = plan
                .text_runs
                .iter()
                .filter(|run| run.source == GpuTextSource::Node)
                .collect();
            assert!(
                runs.len() >= 2,
                "fixture must exercise multiple card roles: {source}"
            );
            for run in runs {
                let text = run_text(&plan, run);
                let row = rows.iter().find(|row| row.text == text).unwrap();
                assert_face_matches_canvas(&plan, run, row);
            }
            if declared.is_none() {
                assert!(
                    plan.glyph_atlas.faces.len() >= 2,
                    "semantic emphasis needs distinct faces"
                );
            } else {
                assert_eq!(
                    plan.glyph_atlas.faces.len(),
                    1,
                    "an explicit component overrides every row default"
                );
            }
        }
    }
}

#[test]
fn event_model_names_and_code_rows_keep_their_faces_across_all_text_paths() {
    let mut ir = fm_parser::parse(
        "eventmodeling\ntf 01 cmd Submit {\n  id: 商品\n    detail: WWWiii😀\n}\ntf 02 evt Saved\n",
    )
    .ir;
    assert_eq!(ir.nodes.len(), 2);
    ir.nodes[0].inline_style = Some(Box::new(fm_core::parse_style_string(
        "font-size:24px;font-family:sans-serif;font-weight:300;font-style:italic",
    )));
    let config = CanvasRenderConfig {
        font_family: "serif".into(),
        font_size: 19.0,
        line_height: 1.6,
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let scene = fm_layout::build_render_scene_with_metrics(&ir, &layout, &config.font_metrics());
    let labels = scene
        .root
        .children
        .iter()
        .find_map(|item| match item {
            fm_layout::RenderItem::Group(group) if group.id.as_deref() == Some("labels") => {
                Some(group)
            }
            _ => None,
        })
        .unwrap();
    let canvas = canvas_rows(&ir, &layout, &config);
    let expected = [
        ("Submit", 0, 24.0, "sans-serif", "700", "italic"),
        ("id: 商品", 0, 24.0, "monospace", "300", "italic"),
        ("  detail: WWWiii😀", 0, 24.0, "monospace", "300", "italic"),
        ("Saved", 1, 19.0, "serif", "700", "normal"),
    ];
    let mut shared_canvas = MockCanvas2dContext::new(1600.0, 1200.0);
    Canvas2dRenderer::new(config.clone()).render_scene(&scene, &mut shared_canvas);
    let mut shared_font = String::new();
    let mut shared_rows = 0;
    for operation in shared_canvas.operations() {
        match operation {
            DrawOperation::SetFont(font) => shared_font.clone_from(font),
            DrawOperation::FillText(text, _, _) if expected.iter().any(|row| row.0 == text) => {
                let direct = canvas.iter().find(|row| row.text == *text).unwrap();
                assert_eq!(shared_font, direct.font, "Scene Canvas font for {text}");
                shared_rows += 1;
            }
            _ => {}
        }
    }
    assert_eq!(shared_rows, expected.len());
    for plan in [
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
        GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
    ] {
        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == GpuTextSource::Node)
            .collect();
        assert_eq!(runs.len(), expected.len(), "no frame row may disappear");
        for (text, index, size, family, weight, style) in expected {
            let painted = canvas.iter().find(|row| row.text == text).unwrap();
            let primitive = labels
                .children
                .iter()
                .find_map(|item| match item {
                    fm_layout::RenderItem::Text(row)
                        if row.source == fm_layout::RenderSource::Node(index)
                            && row.text == text =>
                    {
                        Some(row)
                    }
                    _ => None,
                })
                .expect("the standalone Scene keeps each complete authored row");
            assert_eq!(
                primitive.font.family().unwrap_or(&config.font_family),
                family
            );
            assert_eq!(primitive.font.weight(), Some(weight));
            assert_eq!(primitive.font.style().unwrap_or("normal"), style);
            assert_near(primitive.font_size, size);
            assert_near(primitive.x, painted.x);
            assert_near(primitive.y, painted.y);
            let run = runs
                .iter()
                .find(|run| run.node_index as usize == index && run_text(&plan, run) == text)
                .unwrap();
            assert_face_matches_canvas(&plan, run, painted);
            let face = &plan.glyph_atlas.faces[run.face_index as usize];
            assert_eq!(
                (&*face.family, &*face.weight, &*face.style),
                (family, weight, style)
            );
            let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
                font_size: size,
                preset: fm_core::FontPreset::from_family(family),
                ..config.font_metrics().config().clone()
            });
            let mut pen_x = painted.x - metrics.estimate_width(text) * 0.5;
            for (quad, glyph) in quads(&plan, run).iter().zip(text.chars()) {
                let advance = glyph_width(&metrics, glyph);
                assert_near(quad.center[0], pen_x + advance * 0.5);
                assert_near(quad.center[1], painted.y);
                pen_x += advance;
            }
        }
    }
}

#[test]
fn gpu_and_canvas_sequence_mirrors_keep_the_participants_declared_face_and_rows() {
    let mut ir = fm_parser::parse(
        "%%{init: {\"sequence\": {\"mirrorActors\": true}}}%%\n\
         sequenceDiagram\n\
         participant A as First<br/><br/>Last\n\
         participant B as Other\n\
         A->>B: Send\n",
    )
    .ir;
    assert_eq!(ir.meta.init.config.sequence_mirror_actors, Some(true));
    let participant = ir.nodes.iter().position(|node| node.id == "A").unwrap();
    ir.nodes[participant].inline_style = Some(Box::new(fm_core::parse_style_string(
        "font-size:26px;font-family:monospace;font-weight:700;font-style:italic",
    )));
    let config = CanvasRenderConfig {
        font_size: 18.0,
        line_height: 1.75,
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    assert_eq!(layout.extensions.sequence_mirror_headers.len(), 2);
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    let canvas = canvas_rows(&ir, &layout, &config);
    let head: Vec<_> = plan
        .text_runs
        .iter()
        .filter(|run| run.source == GpuTextSource::Node && run.node_index as usize == participant)
        .collect();
    let mirror: Vec<_> = plan
        .text_runs
        .iter()
        .filter(|run| {
            run.source == GpuTextSource::MirrorHeader && run.node_index as usize == participant
        })
        .collect();
    assert_eq!((head.len(), mirror.len()), (2, 2));
    for (head, mirror) in head.iter().zip(&mirror) {
        assert_eq!(head.face_index, mirror.face_index);
        let text = run_text(&plan, head);
        assert_eq!(text, run_text(&plan, mirror));
        let painted: Vec<_> = canvas.iter().filter(|row| row.text == text).collect();
        assert_eq!(painted.len(), 2, "both participant rows render {text}");
        for run in [*head, *mirror] {
            let row = painted
                .iter()
                .min_by(|a, b| {
                    (a.y - quads(&plan, run)[0].center[1])
                        .abs()
                        .total_cmp(&(b.y - quads(&plan, run)[0].center[1]).abs())
                })
                .unwrap();
            assert_face_matches_canvas(&plan, run, row);
            assert_near(quads(&plan, run)[0].center[1], row.y);
        }
    }
    assert_near(
        quads(&plan, mirror[1])[0].center[1] - quads(&plan, mirror[0])[0].center[1],
        26.0 * 1.75 * 2.0,
    );
}

#[test]
fn markdown_node_runs_keep_faces_color_alignment_and_strike_on_both_raster_paths() {
    let parsed = fm_parser::parse(
        "flowchart LR\n\
         A[\"`**Bold** *slant* `code` ~~old~~<br/>base`\"]\n\
         B[Control]\n\
         style A font-size:18px,font-family:serif,font-weight:300,font-style:oblique,color:#123456,opacity:0.4\n",
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let ir = parsed.ir;
    let config = CanvasRenderConfig {
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let canvas = canvas_rows(&ir, &layout, &config);
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    assert_eq!(
        plan,
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
    );
    let index = ir.nodes.iter().position(|node| node.id == "A").unwrap();
    let center = layout
        .nodes
        .iter()
        .find(|node| node.node_index == index)
        .unwrap()
        .bounds
        .center();

    for (text, family, weight, style) in [
        ("Bold", "serif", "700", "oblique"),
        ("slant", "serif", "300", "italic"),
        ("code", "monospace", "300", "oblique"),
        ("old", "serif", "300", "oblique"),
        ("base", "serif", "300", "oblique"),
    ] {
        let painted = canvas
            .iter()
            .find(|row| row.text == text)
            .expect("styled Canvas run");
        let run = plan
            .text_runs
            .iter()
            .find(|run| run_text(&plan, run) == text)
            .expect("styled GPU run");
        assert_eq!(run.node_index as usize, index);
        assert_face_matches_canvas(&plan, run, painted);
        let face = &plan.glyph_atlas.faces[run.face_index as usize];
        assert_eq!(
            (
                face.family.as_str(),
                face.weight.as_str(),
                face.style.as_str()
            ),
            (family, weight, style)
        );
        for quad in quads(&plan, run) {
            assert_eq!(quad.half_extent, [9.0; 2]);
            assert_near(quad.color[3], 0.4);
            for (actual, expected) in quad.color[..3].iter().zip([0x12, 0x34, 0x56]) {
                assert_near(*actual, expected as f32 / 255.0);
            }
        }
        assert_near(quads(&plan, run)[0].center[1], painted.y);
    }

    let first_row: Vec<_> = canvas
        .iter()
        .filter(|row| row.text != "Control" && row.text != "base")
        .collect();
    assert_eq!(
        first_row
            .iter()
            .map(|row| row.text.as_str())
            .collect::<String>(),
        "Bold slant code old"
    );
    for pair in first_row.windows(2) {
        assert_near(
            pair[1].x,
            pair[0].x + pair[0].text.len() as f32 * 18.0 * 0.57,
        );
        assert_near(pair[0].y, pair[1].y);
    }
    let last = first_row.last().unwrap();
    assert_near(
        (first_row[0].x + last.x + last.text.len() as f32 * 18.0 * 0.57) * 0.5,
        center.x,
    );
    assert_near(
        (first_row[0].y + canvas.iter().find(|row| row.text == "base").unwrap().y) * 0.5,
        center.y,
    );

    let old = plan
        .text_runs
        .iter()
        .find(|run| run_text(&plan, run) == "old")
        .unwrap();
    let old_y = quads(&plan, old)[0].center[1];
    let strike = plan
        .node_border_segments
        .iter()
        .find(|line| {
            (line.from[1] - old_y).abs() < 0.01 && line.color[3] == 0.4 && line.from[0] < line.to[0]
        })
        .expect("GPU strike decoration");
    let mut context = MockCanvas2dContext::new(1600.0, 1200.0);
    Canvas2dRenderer::new(config.clone()).render(&layout, &ir, &mut context);
    assert!(context.operations().windows(4).any(|operations| matches!(operations, [
        DrawOperation::BeginPath,
        DrawOperation::MoveTo(_, y1),
        DrawOperation::LineTo(_, y2),
        DrawOperation::Stroke,
    ] if (y1 - y2).abs() < 0.01 && (*y1 - config.padding + f64::from(layout.bounds.y) - f64::from(old_y)).abs() < 0.01)));
    assert!(strike.to[0] > strike.from[0]);

    let control = plan
        .text_runs
        .iter()
        .find(|run| run_text(&plan, run) == "Control")
        .unwrap();
    let control_face = &plan.glyph_atlas.faces[control.face_index as usize];
    assert_eq!(control_face, &GlyphFace::new(&config.font_family));
    assert_eq!(
        quads(&plan, control)[0].color[3],
        1.0,
        "rich label opacity leaked"
    );
}

#[test]
fn markdown_wrapping_retains_every_row_and_does_not_restore_replaced_text() {
    let parsed = fm_parser::parse(
        "flowchart TD\nA[\"`**Publish the verified release artifacts with complete source maps** and preserve every authored word in this deployment description.<br/><br/>*Tail*`\"]\n",
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let mut ir = parsed.ir;
    let config = CanvasRenderConfig {
        auto_fit: false,
        line_height: 1.6,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let metrics = ir
        .effective_node_font_metrics(0, &config.font_metrics())
        .into_owned();
    let paragraph = ir.node_layout_text(&ir.nodes[0], &metrics).into_owned();
    assert!(
        paragraph.lines().count() > 3,
        "fixture must exercise soft wrapping"
    );
    assert!(
        paragraph.contains("\n\n"),
        "fixture must preserve an empty row"
    );
    let canvas = canvas_rows(&ir, &layout, &config);
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    let center = layout.nodes[0].bounds.center();
    let first_y = center.y
        - paragraph.lines().count().saturating_sub(1) as f32 * metrics.line_height_px() * 0.5;
    for (row_index, expected) in paragraph.lines().enumerate() {
        let y = first_y + row_index as f32 * metrics.line_height_px();
        let drawn: String = canvas
            .iter()
            .filter(|row| (row.y - y).abs() < 0.01)
            .map(|row| row.text.as_str())
            .collect();
        assert_eq!(drawn, expected, "Canvas paragraph row {row_index}");
        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| (quads(&plan, run)[0].center[1] - y).abs() < 0.01)
            .collect();
        let recovered: String = runs.iter().map(|run| run_text(&plan, run)).collect();
        assert_eq!(recovered, expected, "GPU paragraph row {row_index}");
        for run in runs {
            let text = run_text(&plan, run);
            let painted = canvas
                .iter()
                .find(|row| row.text == text && (row.y - y).abs() < 0.01)
                .unwrap();
            assert_face_matches_canvas(&plan, run, painted);
        }
    }
    assert!(
        canvas.iter().filter(|row| row.font.contains("700")).count() > 1,
        "bold span must survive a soft break"
    );

    let label = ir.nodes[0].label.unwrap();
    ir.labels[label.0].text = "Changed".into();
    let layout = configured_layout(&ir, &config);
    let canvas = canvas_rows(&ir, &layout, &config);
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    assert_eq!(canvas.len(), 1);
    assert_eq!(canvas[0].text, "Changed");
    assert_eq!(plan.text_runs.len(), 1);
    assert_eq!(run_text(&plan, &plan.text_runs[0]), "Changed");
    assert!(!canvas[0].font.contains("700"));
}

#[test]
fn entirely_emphasized_labels_need_no_unused_base_face_in_the_gpu_atlas() {
    let ir = fm_parser::parse("flowchart TD\nA[\"`**Only**`\"]\n").ir;
    let config = CanvasRenderConfig {
        auto_fit: false,
        ..Default::default()
    };
    let layout = configured_layout(&ir, &config);
    let canvas = canvas_rows(&ir, &layout, &config);
    let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
    assert_eq!(canvas.len(), 1);
    assert_eq!(plan.text_runs.len(), 1);
    assert_eq!(plan.glyph_atlas.faces.len(), 1);
    assert_eq!(run_text(&plan, &plan.text_runs[0]), "Only");
    assert_eq!(plan.glyph_atlas.faces[0].weight, "700");
    assert_face_matches_canvas(&plan, &plan.text_runs[0], &canvas[0]);
}
