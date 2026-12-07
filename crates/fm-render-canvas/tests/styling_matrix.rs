//! THE STYLING MATRIX: which SURFACE honours which PROPERTY, enumerated (bd-lvj3).
//!
//! bd-lvj3 has looked finished three times, and each probe wave found more missing channels. The
//! reason is that the gaps are not a list — they are a MATRIX with holes. Each drawing surface
//! reads only the properties someone happened to add to it, so "is styling supported?" has no
//! single answer; it has one answer per (surface, property) pair.
//!
//! This file enumerates the pairs and asserts reality matches the table, IN BOTH DIRECTIONS:
//!
//!   * `Honoured` that stops working is a REGRESSION and fails here.
//!   * `KnownGap` that starts working also FAILS, demanding the row be flipped. That direction is
//!     the one that keeps this file honest: without it the table rots into a list of stale
//!     excuses, every gap stays "known" forever, and the file quietly stops describing the code.
//!
//! It is deliberately a coarse instrument. It asks only "did the declared value reach the
//! operation stream at all" — not whether it landed on the right shape, in the right order, or
//! got restored afterwards. Those are the dedicated tests in node_styling.rs, edge_label_color.rs,
//! node_dash.rs, cluster_border.rs and the rest, which is where the real controls live. This is
//! the map, not the territory: its job is to make the SHAPE of the remaining work visible and to
//! stop the bead being declared done off a sample.
//!
//! Each case declares EXACTLY ONE property, which is what makes a shared needle unambiguous — if
//! only `color` is declared, a `SetFillStyle("#ff00ff")` can only have come from the text.
//!
//! ⚠️ HOW MUCH OF THE RENDERER THIS TABLE ACTUALLY COVERS — read this before concluding from a
//! green run that canvas styling is finished. Every row is `Honoured`, and that means every pair
//! ENUMERATED here works. It does not mean the renderer honours styling.
//!
//! Measured by auditing which `draw_*` method in `renderer.rs` consults any `resolve_*` helper:
//! THREE of NINETEEN do.
//!
//!     consults styling   draw_nodes, draw_edges, draw_clusters
//!     consults none      draw_pie_wedges, draw_sequence_fragments, draw_sequence_notes,
//!                        draw_sequence_mirror_headers, draw_sequence_lifecycle_markers,
//!                        draw_activation_bars, draw_state_notes, draw_gantt_today_marker,
//!                        draw_quadrant_axis_labels, draw_packet_field_continuations,
//!                        draw_bands, draw_axis_ticks, draw_cluster_dividers, draw_marker,
//!                        draw_path_markers, draw_generic_diagram_title
//!
//! So a pie wedge, a gantt marker or a state note cannot honour a declared anything — there is no
//! code path from the merge chain to those surfaces at all. The three surfaces this table covers
//! are the three that were wired; the others were never asked.
//!
//! ⚠️ ONE CORRECTION TO THAT COUNT, because `resolve_*` usage is not the same question as "honours
//! styling". `draw_sequence_fragments` consults no resolver and DOES honour user styling: it reads
//! `fragment.color` straight off the IR and sanitises it, which is how a sequence `rect rgb(...)`
//! reaches the canvas. So the honest tally is THREE surfaces on the merge chain plus ONE honouring
//! a single channel by a direct field read.
//!
//! The rest genuinely have nothing: their colours come from `self.config` (checked — `draw_bands`
//! uses `config.node_stroke`, `draw_gantt_today_marker` uses `config.gantt_today`,
//! `draw_state_notes` uses `config.edge_stroke`) or from a hardcoded palette (`draw_pie_wedges`
//! picks from an `accent_colors` array). A config read is a theme, not an author's declaration.
//!
//! ⚠️ BUT AN UNSTYLED SURFACE IS NOT AUTOMATICALLY A DEFECT, and reading the earlier note as a
//! sixteen-item backlog would be wrong. This bead is about the canvas ignoring styling THE SVG ARM
//! HONOURS. Where both engines are theme-only, they agree, and there is nothing to fix. Two spot
//! checks against `fm-render-svg`:
//!
//!   pie wedges    both engines take `accent_colors[i % len]` from the same hardcoded palette.
//!                 Identical behaviour — a shared limitation, not a canvas gap.
//!   state notes   the SVG emits CSS classes (`fm-state-note`) styled by the theme sheet and
//!                 consults `style_refs` / `inline_style` / `classes` ZERO times for notes.
//!                 Theme-only on both sides.
//!
//! So the honest frontier is smaller than "sixteen surfaces". THE REMAINING SURFACES ARE UNCHECKED
//! — I verified two, not fifteen — and each needs the same question asked before it is called a
//! defect: does the SVG arm honour a user DECLARATION here, or is it theme-only there too? That
//! check is what separates a parity bug from a feature neither engine has.
//!
//! ⚠️ The first version of that audit reported `draw_pie_wedges` as consulting EVERY resolver. It
//! was an artifact: the scan ran past the end of the `impl` block and swept in the free `resolve_*`
//! functions defined below it. Bounded to the impl, pie wedges consult none. Recorded because the
//! wrong answer was the flattering one, and it would have shrunk this list by the single most
//! interesting entry.

use fm_core::DiagramType;
use fm_render_canvas::{CanvasRenderConfig, MockCanvas2dContext, render_to_canvas};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Support {
    /// The declared value reaches the canvas today.
    Honoured,
    /// It does not. Confirmed against the SVG arm, which emits it — so this is a real
    /// disagreement between the two renderers, not a property nobody supports.
    ///
    /// Currently unconstructed in `cases()`, because every row is `Honoured`. KEPT DELIBERATELY: this variant
    /// is the vocabulary for recording the next gap someone finds, and the bidirectional check in
    /// `the_styling_matrix_matches_the_table` is built around it. Deleting it to silence a
    /// dead-code warning would mean the next person has to rebuild the mechanism before they can
    /// record a fact — which is how a gap ends up in a commit message instead of a gate.
    KnownGap,
}

struct Case {
    surface: &'static str,
    property: &'static str,
    source: &'static str,
    needle: &'static str,
    expected: Support,
}

const SUBGRAPH_HEAD: &str = "flowchart TD\n  subgraph one[One]\n    a[Alpha]\n  end\n";

fn cases() -> Vec<Case> {
    use Support::Honoured;
    vec![
        // ── node ──────────────────────────────────────────────────────────────────────────
        Case {
            surface: "node",
            property: "fill",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a fill:#ff00ff\n",
            needle: "SetFillStyle(\"#ff00ff\")",
        },
        Case {
            surface: "node",
            property: "stroke",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a stroke:#ff00ff\n",
            needle: "SetStrokeStyle(\"#ff00ff\")",
        },
        Case {
            surface: "node",
            property: "stroke-width",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a stroke-width:4px\n",
            needle: "SetLineWidth(4.0)",
        },
        Case {
            surface: "node",
            property: "stroke-dasharray",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a stroke-dasharray:5 5\n",
            needle: "SetLineDash([5.0, 5.0])",
        },
        Case {
            surface: "node",
            property: "color",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a color:#ff00ff\n",
            needle: "SetFillStyle(\"#ff00ff\")",
        },
        Case {
            surface: "node",
            property: "font-size",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a font-size:32px\n",
            needle: "SetFont(\"32px",
        },
        Case {
            surface: "node",
            property: "font-weight",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a font-weight:bold\n",
            needle: "SetFont(\"bold",
        },
        Case {
            surface: "node",
            property: "opacity",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a opacity:0.5\n",
            needle: "SetGlobalAlpha(0.5)",
        },
        Case {
            surface: "node",
            property: "font-style",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a font-style:italic\n",
            needle: "italic",
        },
        Case {
            surface: "node",
            property: "font-family",
            expected: Honoured,
            source: "flowchart TD\n  a[Alpha]\n  style a font-family:Courier\n",
            needle: "Courier",
        },
        // ── edge ──────────────────────────────────────────────────────────────────────────
        Case {
            surface: "edge",
            property: "stroke",
            expected: Honoured,
            source: "flowchart TD\n  a[A] --> b[B]\n  linkStyle 0 stroke:#ff00ff\n",
            needle: "SetStrokeStyle(\"#ff00ff\")",
        },
        Case {
            surface: "edge",
            property: "stroke-width",
            expected: Honoured,
            source: "flowchart TD\n  a[A] --> b[B]\n  linkStyle 0 stroke-width:4px\n",
            needle: "SetLineWidth(4.0)",
        },
        Case {
            surface: "edge",
            property: "stroke-dasharray",
            expected: Honoured,
            source: "flowchart TD\n  a[A] --> b[B]\n  linkStyle 0 stroke-dasharray:7 3\n",
            needle: "SetLineDash([7.0, 3.0])",
        },
        Case {
            surface: "edge",
            property: "color",
            expected: Honoured,
            source: "flowchart TD\n  a[A] -->|hi| b[B]\n  linkStyle 0 color:#ff00ff\n",
            needle: "SetFillStyle(\"#ff00ff\")",
        },
        Case {
            surface: "edge",
            property: "opacity",
            expected: Honoured,
            source: "flowchart TD\n  a[A] --> b[B]\n  linkStyle 0 opacity:0.5\n",
            needle: "SetGlobalAlpha(0.5)",
        },
        Case {
            surface: "edge",
            property: "font-size",
            expected: Honoured,
            source: "flowchart TD\n  a[A] -->|hi| b[B]\n  linkStyle 0 font-size:22px\n",
            needle: "SetFont(\"22px",
        },
        // ── cluster ───────────────────────────────────────────────────────────────────────
        Case {
            surface: "cluster",
            property: "fill",
            expected: Honoured,
            source: "flowchart TD\n  subgraph one[One]\n    a[Alpha]\n  end\n  style one fill:#ff00ff\n",
            needle: "SetFillStyle(\"#ff00ff\")",
        },
        Case {
            surface: "cluster",
            property: "stroke",
            expected: Honoured,
            source: "flowchart TD\n  subgraph one[One]\n    a[Alpha]\n  end\n  style one stroke:#ff00ff\n",
            needle: "SetStrokeStyle(\"#ff00ff\")",
        },
        Case {
            surface: "cluster",
            property: "stroke-width",
            expected: Honoured,
            source: "flowchart TD\n  subgraph one[One]\n    a[Alpha]\n  end\n  style one stroke-width:5px\n",
            needle: "SetLineWidth(5.0)",
        },
        Case {
            surface: "cluster",
            property: "stroke-dasharray",
            expected: Honoured,
            source: "flowchart TD\n  subgraph one[One]\n    a[Alpha]\n  end\n  style one stroke-dasharray:9 4\n",
            needle: "SetLineDash([9.0, 4.0])",
        },
        Case {
            surface: "cluster",
            property: "color",
            expected: Honoured,
            source: "flowchart TD\n  subgraph one[One]\n    a[Alpha]\n  end\n  style one color:#ff00ff\n",
            needle: "SetFillStyle(\"#ff00ff\")",
        },
        Case {
            surface: "cluster",
            property: "opacity",
            expected: Honoured,
            source: "flowchart TD\n  subgraph one[One]\n    a[Alpha]\n  end\n  style one opacity:0.5\n",
            needle: "SetGlobalAlpha(0.5)",
        },
        // ── class-diagram compartment ─────────────────────────────────────────────────────
        // The compartment labels derive their own smaller fonts and are not rescaled, so a
        // font-size on a class node disagrees with the SVG arm, which cascades it to the whole
        // element. Recorded when the node font-size landed, deliberately not half-fixed there.
        Case {
            surface: "compartment",
            property: "font-size",
            expected: Honoured,
            source: "classDiagram\n  class A {\n    +int x\n  }\n  style A font-size:30px\n",
            needle: "SetFont(\"30px",
        },
    ]
}

fn canvas_ops(source: &str) -> String {
    let ir = fm_parser::parse(source).ir;
    let mut context = MockCanvas2dContext::new(1400.0, 1000.0);
    render_to_canvas(&ir, &mut context, &CanvasRenderConfig::default());
    format!("{:?}", context.operations())
}

/// Every (surface, property) pair matches its recorded support, in both directions.
#[test]
fn the_styling_matrix_matches_the_table() {
    let mut wrong: Vec<String> = Vec::new();

    for case in cases() {
        let ops = canvas_ops(case.source);
        let reached = ops.to_lowercase().contains(&case.needle.to_lowercase());

        match (case.expected, reached) {
            (Support::Honoured, false) => wrong.push(format!(
                "REGRESSION: {} / {} is recorded Honoured but the declared value no longer \
                 reaches the canvas (needle {:?})",
                case.surface, case.property, case.needle
            )),
            (Support::KnownGap, true) => wrong.push(format!(
                "FIXED, UPDATE THE TABLE: {} / {} is recorded KnownGap but now reaches the \
                 canvas (needle {:?}). Flip it to Honoured.",
                case.surface, case.property, case.needle
            )),
            _ => {}
        }
    }

    assert!(
        wrong.is_empty(),
        "styling matrix is out of date:\n  {}",
        wrong.join("\n  ")
    );
}

/// CONTROL: every case renders a real diagram.
///
/// Every assertion above is a substring scan, and a case whose source failed to parse would render
/// a stub — making a `KnownGap` row pass by having nothing to find. That is the failure mode this
/// file is least able to notice on its own, because a stub looks exactly like an unsupported
/// property.
#[test]
fn every_matrix_case_renders_something_real() {
    for case in cases() {
        let ops = canvas_ops(case.source);

        assert!(
            ops.len() > 200,
            "{} / {}: rendered only {} bytes, so its matrix row proves nothing",
            case.surface,
            case.property,
            ops.len()
        );
        assert!(
            ops.contains("FillText("),
            "{} / {}: nothing was drawn as text, so the source probably did not parse",
            case.surface,
            case.property
        );
    }
}

/// CONTROL: the table covers every surface, and no row is duplicated.
///
/// A matrix whose rows silently collapsed to one surface would still pass the test above while
/// describing almost nothing.
#[test]
fn the_table_covers_every_surface_without_duplicates() {
    let all = cases();

    let mut seen: Vec<(&str, &str)> = all.iter().map(|c| (c.surface, c.property)).collect();
    seen.sort_unstable();
    let before = seen.len();
    seen.dedup();
    assert_eq!(
        before,
        seen.len(),
        "the matrix lists a (surface, property) pair twice"
    );

    for surface in ["node", "edge", "cluster", "compartment"] {
        assert!(
            all.iter().any(|c| c.surface == surface),
            "the matrix has no rows for the {surface} surface"
        );
    }
    // THIS ASSERTION USED TO REQUIRE A `KnownGap` ROW, and it fired when the last one closed —
    // which is exactly what it was for: "either this bead is closeable or the table rotted, and
    // both deserve a human look". It was the first, so the check is replaced rather than deleted.
    //
    // What guards the table now is its SIZE. Every row is `Honoured`, so the bidirectional check
    // has only one direction left to catch, and a table that silently lost rows would pass
    // everything while asserting less and less. A floor makes shrinkage a failure.
    assert!(
        all.len() >= 23,
        "the styling matrix shrank to {} rows; rows may be removed only when the property itself \
         is gone, never to make a failure go away",
        all.len()
    );
    assert!(
        all.iter()
            .all(|c| c.expected == Support::Honoured && c.expected != Support::KnownGap),
        "a KnownGap row reappeared — record why in the bead before letting this stand"
    );
}

/// The subgraph fixture is shared by several rows; keep it referenced so it cannot drift unused.
#[test]
fn the_subgraph_fixture_parses() {
    let ops = canvas_ops(SUBGRAPH_HEAD);
    assert!(
        ops.contains("FillText(\"Alpha\""),
        "the shared subgraph fixture did not render"
    );
}

// Capture paint at the drawing operation, not just a preceding setter. Save/restore
// matters: a correct color with alpha inherited from another object is still wrong.
fn canvas_paints(context: &MockCanvas2dContext) -> Vec<(String, String, f64)> {
    use fm_render_canvas::DrawOperation;

    let mut fill = String::new();
    let mut stroke = String::new();
    let mut alpha = 1.0;
    let mut stack = Vec::new();
    let mut samples = Vec::new();
    for operation in context.operations() {
        match operation {
            DrawOperation::Save => stack.push((fill.clone(), stroke.clone(), alpha)),
            DrawOperation::Restore => {
                (fill, stroke, alpha) = stack.pop().expect("balanced paint state");
            }
            DrawOperation::SetFillStyle(value) => fill.clone_from(value),
            DrawOperation::SetStrokeStyle(value) => stroke.clone_from(value),
            DrawOperation::SetGlobalAlpha(value) => alpha = *value,
            DrawOperation::Fill | DrawOperation::FillRect(..) => {
                samples.push(("fill".to_owned(), fill.clone(), alpha));
            }
            DrawOperation::Stroke | DrawOperation::StrokeRect(..) => {
                samples.push(("stroke".to_owned(), stroke.clone(), alpha));
            }
            DrawOperation::FillText(text, ..) => {
                samples.push((text.clone(), fill.clone(), alpha));
            }
            _ => {}
        }
    }
    samples
}

#[test]
fn source_theme_variables_survive_standalone_scenes_and_author_overrides() {
    use fm_render_canvas::Canvas2dRenderer;

    let source = r##"%%{init:{theme:'dark',themeVariables:{primaryColor:'#123456',primaryBorderColor:'#abcdef',primaryTextColor:'#fedcba',textColor:'#000000',lineColor:'#789abc',clusterBkg:'#102030',clusterBorder:'#aabbcc',background:'#203040'}}}%%
flowchart LR
subgraph G[Container]
    A[Alpha]:::special -->|request| B[Beta]
    B -->|response| C[Gamma]
end
classDef default fill-opacity:0.5,stroke-opacity:0.25
classDef special fill:#ffffff,stroke:#ffffff,color:#112233
style A fill:#fefefe,opacity:0.4
style G opacity:0.5,fill-opacity:0.6,stroke-opacity:0.8
linkStyle 0 opacity:0.5,stroke-opacity:0.4
"##;
    let ir = fm_parser::parse(source).ir;
    assert_eq!(
        (ir.nodes.len(), ir.edges.len(), ir.clusters.len()),
        (3, 2, 1)
    );
    let config = CanvasRenderConfig {
        auto_fit: false,
        semantic_colors: false,
        ..Default::default()
    };
    let layout = fm_layout::layout_diagram(&ir);
    let scene = fm_layout::build_render_scene_with_metrics(&ir, &layout, &config.font_metrics());
    assert_eq!(
        scene,
        fm_layout::build_render_scene_with_metrics(&ir, &layout, &config.font_metrics()),
        "source palette resolution must be deterministic"
    );
    let mut direct = MockCanvas2dContext::new(1400.0, 1000.0);
    let mut projected = MockCanvas2dContext::new(1400.0, 1000.0);
    let mut renderer = Canvas2dRenderer::new(config.clone());
    renderer.render(&layout, &ir, &mut direct);
    renderer.render_scene(&scene, &mut projected);
    for (name, samples) in [
        ("direct", canvas_paints(&direct)),
        ("scene", canvas_paints(&projected)),
    ] {
        for (channel, color, opacity) in [
            ("fill", "#203040", 1.0),
            ("fill", "#123456", 0.5),
            ("stroke", "#abcdef", 0.25),
            ("fill", "#fefefe", 0.2),
            ("stroke", "#ffffff", 0.1),
            ("stroke", "#789abc", 0.2),
            ("fill", "#102030", 0.3),
            ("stroke", "#aabbcc", 0.4),
            ("Alpha", "#112233", 0.4),
            ("Beta", "#fedcba", 1.0),
            ("Container", "#fedcba", 0.5),
            ("request", "#fedcba", 0.5),
            ("response", "#fedcba", 1.0),
        ] {
            assert!(
                samples
                    .iter()
                    .any(|(actual_channel, actual_color, actual_opacity)| {
                        actual_channel == channel
                            && actual_color == color
                            && (actual_opacity - opacity).abs() < 1e-6
                    }),
                "{name} lost {channel} {color} at opacity {opacity}: {samples:?}"
            );
        }
    }

    let plain = fm_parser::parse("flowchart LR\nX[Unstyled] --> Y[Control]\n").ir;
    let plain_scene = fm_layout::build_render_scene(&plain, &fm_layout::layout_diagram(&plain));
    let mut reused = MockCanvas2dContext::new(1400.0, 1000.0);
    renderer.render_scene(&plain_scene, &mut reused);
    let mut fresh = MockCanvas2dContext::new(1400.0, 1000.0);
    Canvas2dRenderer::new(config).render_scene(&plain_scene, &mut fresh);
    assert_eq!(
        reused.operations(),
        fresh.operations(),
        "source colors leaked into the next frame"
    );
}

#[test]
fn named_source_themes_reach_canvas_detached_scenes_and_both_gpu_planners() {
    use fm_render_canvas::{Canvas2dRenderer, GpuRenderPlan, parse_paint_rgba};

    for (name, background, node, text, edge) in [
        ("DARK", "#0f172a", "#1e293b", "#f8fafc", "#94a3b8"),
        ("Forest", "#f5f5dc", "#d4edbc", "#2d4a22", "#6b8e23"),
        (
            "mermaid-classic",
            "#ffffff",
            "#ECECFF",
            "#333333",
            "#333333",
        ),
        ("blueprint", "#00264d", "#003366", "#ffffff", "#ffffff"),
    ] {
        let ir = fm_parser::parse(&format!(
            "%%{{init:{{theme:'{name}'}}}}%%\nflowchart LR\n\
             subgraph G[Container]\nA[Alpha] -->|request| B[Beta]\nend\n"
        ))
        .ir;
        assert_eq!(ir.meta.theme_overrides.theme.as_deref(), Some(name));
        assert_eq!(
            (ir.nodes.len(), ir.edges.len(), ir.clusters.len()),
            (2, 1, 1)
        );
        let config = CanvasRenderConfig {
            font_family: "monospace".into(),
            font_size: 23.0,
            line_height: 1.7,
            auto_fit: false,
            padding: 31.0,
            background: Some("#fedcba".into()),
            node_fill: "#123456".into(),
            label_color: "#654321".into(),
            semantic_colors: false,
            ..Default::default()
        };
        let layout = fm_layout::layout_diagram(&ir);
        let scene =
            fm_layout::build_render_scene_with_metrics(&ir, &layout, &config.font_metrics());
        assert_eq!(scene.background.as_deref(), Some(background));
        let mut renderer = Canvas2dRenderer::new(config.clone());
        let mut direct = MockCanvas2dContext::new(1400.0, 1000.0);
        let mut detached = MockCanvas2dContext::new(1400.0, 1000.0);
        renderer.render(&layout, &ir, &mut direct);
        renderer.render_scene(&scene, &mut detached);
        for (surface, samples) in [
            ("canvas", canvas_paints(&direct)),
            ("detached", canvas_paints(&detached)),
        ] {
            assert_eq!(samples[0], ("fill".into(), background.into(), 1.0));
            for (channel, color) in [
                ("fill", node),
                ("Alpha", text),
                ("Beta", text),
                ("Container", text),
                ("request", text),
                ("stroke", edge),
            ] {
                assert!(
                    samples
                        .iter()
                        .any(|sample| sample == &(channel.into(), color.into(), 1.0)),
                    "{name} {surface} lost {channel} {color}: {samples:?}"
                );
            }
        }
        assert!(direct.operations().iter().any(|op| {
            matches!(op, fm_render_canvas::DrawOperation::SetFont(font) if font.contains("23px monospace"))
        }), "source theme changed caller typography");

        for with_scene in [false, true] {
            let build_plan = || {
                if with_scene {
                    GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config)
                } else {
                    GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
                }
            };
            let plan = build_plan();
            assert_eq!(plan.background, parse_paint_rgba(background));
            assert_eq!(plan.node_instances.len(), 2);
            assert!(
                plan.node_instances
                    .iter()
                    .all(|instance| instance.fill == parse_paint_rgba(node).unwrap())
            );
            assert!(!plan.edge_segments.is_empty());
            assert!(
                plan.edge_segments
                    .iter()
                    .all(|segment| segment.color == parse_paint_rgba(edge).unwrap())
            );
            assert!(!plan.arrowheads.is_empty());
            assert!(
                plan.arrowheads
                    .iter()
                    .all(|marker| marker.color == parse_paint_rgba(edge).unwrap())
            );
            assert!(!plan.text_quads.is_empty());
            assert!(
                plan.text_quads
                    .iter()
                    .all(|quad| quad.color == parse_paint_rgba(text).unwrap())
            );
            assert_eq!(plan, build_plan(), "palette planning must be deterministic");
        }

        let plain = fm_parser::parse("flowchart LR\nA[Plain] --> B[Control]\n").ir;
        let plain_layout = fm_layout::layout_diagram(&plain);
        let plain_scene = fm_layout::build_render_scene(&plain, &plain_layout);
        for projected in [false, true] {
            let mut reused = MockCanvas2dContext::new(1400.0, 1000.0);
            let mut fresh = MockCanvas2dContext::new(1400.0, 1000.0);
            let mut clean_renderer = Canvas2dRenderer::new(config.clone());
            if projected {
                renderer.render_scene(&plain_scene, &mut reused);
                clean_renderer.render_scene(&plain_scene, &mut fresh);
            } else {
                renderer.render(&plain_layout, &plain, &mut reused);
                clean_renderer.render(&plain_layout, &plain, &mut fresh);
            }
            assert_eq!(
                reused.operations(),
                fresh.operations(),
                "{name} leaked to an unthemed frame"
            );
        }
        assert_eq!(config.background.as_deref(), Some("#fedcba"));
        assert_eq!(config.node_fill, "#123456");
    }
}

#[test]
fn scene_backgrounds_remain_optional_safe_and_explicitly_transparent() {
    use fm_render_canvas::{Canvas2dRenderer, DrawOperation, GpuRenderPlan, parse_paint_rgba};

    let ir = fm_parser::parse("flowchart LR\nA[Alpha]\n").ir;
    let layout = fm_layout::layout_diagram(&ir);
    let mut scene = fm_layout::build_render_scene(&ir, &layout);
    let config = CanvasRenderConfig {
        background: Some("#203040".into()),
        ..Default::default()
    };
    let mut renderer = Canvas2dRenderer::new(config.clone());
    for (background, expected) in [
        (None, "#203040"),
        (Some("none"), "transparent"),
        (Some("rgba(12,34,56,0.4)"), "rgba(12,34,56,0.4)"),
        (Some("url(https://example.invalid/paint)"), "#203040"),
        (Some("rgb(NaN,0,0)"), "#203040"),
        (Some("notacolor"), "#203040"),
        (Some("rgb(1,2)"), "#203040"),
        (Some("red;opacity:0"), "#203040"),
    ] {
        scene.background = background.map(str::to_owned);
        let mut context = MockCanvas2dContext::new(900.0, 700.0);
        renderer.render_scene(&scene, &mut context);
        assert_eq!(
            canvas_paints(&context)[0],
            ("fill".into(), expected.into(), 1.0)
        );
        assert!(
            context.operations().windows(5).any(|ops| matches!(
                ops,
                [
                    DrawOperation::ResetTransform,
                    DrawOperation::SetGlobalAlpha(1.0),
                    DrawOperation::SetFillStyle(_),
                    DrawOperation::FillRect(0.0, 0.0, 900.0, 700.0),
                    DrawOperation::Restore
                ]
            )),
            "background must fill the backing store before fitting"
        );
        let plan = GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config);
        assert_eq!(plan.background, parse_paint_rgba(expected));
    }

    scene.background = None;
    let transparent = CanvasRenderConfig::default();
    assert_eq!(
        GpuRenderPlan::from_layout_with_config(&ir, &layout, &transparent).background,
        None
    );
    let mut context = MockCanvas2dContext::new(900.0, 700.0);
    Canvas2dRenderer::new(transparent).render_scene(&scene, &mut context);
    assert!(
        !context
            .operations()
            .iter()
            .any(|op| matches!(op, DrawOperation::FillRect(0.0, 0.0, 900.0, 700.0)))
    );
}

#[test]
fn source_theme_chart_accents_survive_canvas_scene_and_gpu_dispatch() {
    use fm_render_canvas::{Canvas2dRenderer, GpuRenderPlan, parse_paint_rgba};

    for body in [
        "pie\n title Portions\n \"Alpha\": 1\n \"Beta\": 3\n",
        "xychart-beta\n title Totals\n x-axis [A, B]\n bar [1, 3]\n line [2, 1]\n",
        "quadrantChart\n title Priorities\n x-axis Low --> High\n y-axis Low --> High\n Alpha: [0.2,0.3]\n Beta: [0.7,0.8]\n",
    ] {
        let source =
            format!("%%{{init:{{theme:'forest',themeVariables:{{pie2:'#13579b'}}}}}}%%\n{body}");
        let ir = fm_parser::parse(&source).ir;
        assert_eq!(ir.meta.theme_overrides.theme.as_deref(), Some("forest"));
        let layout = fm_layout::layout_diagram(&ir);
        let config = CanvasRenderConfig::default();
        let scene = fm_layout::build_render_scene(&ir, &layout);
        for projected in [false, true] {
            let mut ctx = MockCanvas2dContext::new(1200.0, 900.0);
            let mut renderer = Canvas2dRenderer::new(config.clone());
            if projected {
                renderer.render_scene(&scene, &mut ctx);
            } else {
                renderer.render(&layout, &ir, &mut ctx);
            }
            let samples = canvas_paints(&ctx);
            assert_eq!(samples[0], ("fill".into(), "#f5f5dc".into(), 1.0));
            for color in ["#228b22", "#13579b"] {
                assert!(
                    samples.iter().any(|(_, paint, _)| paint == color),
                    "{} projected={projected} lost chart accent {color}",
                    ir.diagram_type.as_str()
                );
            }
            assert!(
                samples.iter().any(|(label, paint, _)| label != "fill"
                    && label != "stroke"
                    && paint == "#2d4a22"),
                "chart text did not receive source palette"
            );
            if matches!(ir.diagram_type, DiagramType::Pie | DiagramType::XyChart) {
                assert!(
                    samples
                        .iter()
                        .any(|sample| { sample == &("stroke".into(), "#f5f5dc".into(), 1.0) }),
                    "chart separators must match the authored surface"
                );
            }
        }
        for with_scene in [false, true] {
            let plan = if with_scene {
                GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config)
            } else {
                GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
            };
            assert_eq!(plan.background, parse_paint_rgba("#f5f5dc"));
            let colors: Vec<_> = plan
                .node_instances
                .iter()
                .map(|node| node.fill)
                .chain(plan.xy_bar_instances.iter().map(|node| node.fill))
                .chain(plan.pie_wedges.iter().map(|slice| slice.fill))
                .collect();
            for expected in ["#228b22", "#13579b"] {
                let expected = parse_paint_rgba(expected).unwrap();
                assert!(
                    colors
                        .iter()
                        .any(|color| color[..3] == expected[..3] && color[3] > 0.0),
                    "{} scene={with_scene} lost GPU chart accent {expected:?}",
                    ir.diagram_type.as_str()
                );
            }
            assert!(!plan.text_quads.is_empty());
            assert!(
                plan.text_quads
                    .iter()
                    .all(|quad| quad.color == parse_paint_rgba("#2d4a22").unwrap())
            );
            let surface = parse_paint_rgba("#f5f5dc").unwrap();
            match ir.diagram_type {
                DiagramType::Pie => {
                    assert!(!plan.pie_wedges.is_empty());
                    assert!(plan.pie_wedges.iter().all(|slice| slice.stroke == surface));
                }
                DiagramType::XyChart => {
                    assert!(!plan.node_instances.is_empty());
                    assert!(
                        plan.node_instances
                            .iter()
                            .all(|point| point.stroke == surface)
                    );
                }
                _ => {}
            }
        }
    }
}

#[test]
fn unknown_source_themes_keep_caller_palettes_and_valid_variable_overrides() {
    use fm_render_canvas::{Canvas2dRenderer, GpuRenderPlan};

    let body = "flowchart LR\nA[Alpha] -->|request| B[Beta]\n";
    let plain = fm_parser::parse(body).ir;
    let layout = fm_layout::layout_diagram(&plain);
    let config = CanvasRenderConfig {
        background: Some("#203040".into()),
        node_fill: "#abcdef".into(),
        semantic_colors: false,
        ..Default::default()
    };
    let mut baseline = MockCanvas2dContext::new(1000.0, 800.0);
    Canvas2dRenderer::new(config.clone()).render(&layout, &plain, &mut baseline);
    let baseline_plan = GpuRenderPlan::from_layout_with_config(&plain, &layout, &config);
    for name in [
        "",
        "missing-theme",
        "dark;fill:red",
        "url(https://example.invalid/theme)",
    ] {
        let unknown = fm_parser::parse(&format!(
            "%%{{init:{{theme:'{name}',themeVariables:{{primaryColor:'url(#unsafe)'}}}}}}%%\n{body}"
        ))
        .ir;
        assert_eq!(unknown.nodes.len(), plain.nodes.len());
        let mut actual = MockCanvas2dContext::new(1000.0, 800.0);
        Canvas2dRenderer::new(config.clone()).render(&layout, &unknown, &mut actual);
        assert_eq!(
            actual.operations(),
            baseline.operations(),
            "unknown theme {name} changed output"
        );
        assert_eq!(
            GpuRenderPlan::from_layout_with_config(&unknown, &layout, &config),
            baseline_plan
        );
    }
    let with_override = fm_parser::parse(&format!(
        "%%{{init:{{theme:'missing-theme',themeVariables:{{primaryColor:'#13579b'}}}}}}%%\n{body}"
    ))
    .ir;
    let mut actual = MockCanvas2dContext::new(1000.0, 800.0);
    Canvas2dRenderer::new(config).render(&layout, &with_override, &mut actual);
    assert!(
        canvas_paints(&actual)
            .iter()
            .any(|sample| sample == &("fill".into(), "#13579b".into(), 1.0))
    );
}

#[test]
fn invalid_source_color_variables_preserve_named_theme_paints() {
    use fm_render_canvas::{Canvas2dRenderer, GpuRenderPlan};

    for body in [
        "flowchart LR\nsubgraph G[Group]\nA{Alpha} -->|request| B[(Beta)]\nend\n",
        "pie\n title Portions\n \"Alpha\": 1\n \"Beta\": 3\n",
    ] {
        let baseline_ir = fm_parser::parse(&format!("%%{{init:{{theme:'dark'}}}}%%\n{body}")).ir;
        let layout = fm_layout::layout_diagram(&baseline_ir);
        let config = CanvasRenderConfig::default();
        let baseline_scene = fm_layout::build_render_scene(&baseline_ir, &layout);
        let baseline_plan = GpuRenderPlan::from_layout_with_config(&baseline_ir, &layout, &config);
        let mut baseline_canvas = MockCanvas2dContext::new(1000.0, 800.0);
        Canvas2dRenderer::new(config.clone()).render(&layout, &baseline_ir, &mut baseline_canvas);
        for invalid in [
            "url(https://example.invalid/paint)",
            "rgb(NaN,0,0)",
            "rgb(1,2)",
            "notacolor",
            "red;opacity:0",
        ] {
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
            let mut actual = MockCanvas2dContext::new(1000.0, 800.0);
            Canvas2dRenderer::new(config.clone()).render(&layout, &ir, &mut actual);
            assert_eq!(
                actual.operations(),
                baseline_canvas.operations(),
                "invalid source paint {invalid}"
            );
            assert_eq!(fm_layout::build_render_scene(&ir, &layout), baseline_scene);
            assert_eq!(
                GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
                baseline_plan
            );
        }
    }
}

#[test]
fn scene_source_palette_validates_colors_and_preserves_disabled_channels() {
    use fm_layout::{FillStyle, RenderGroup, RenderItem, RenderSource};

    fn paths(group: &RenderGroup) -> Vec<&fm_layout::RenderPath> {
        group
            .children
            .iter()
            .flat_map(|item| match item {
                RenderItem::Path(path) => vec![path],
                RenderItem::Group(group) => paths(group),
                RenderItem::Text(_) => Vec::new(),
            })
            .collect()
    }
    fn texts(group: &RenderGroup) -> Vec<&fm_layout::RenderText> {
        group
            .children
            .iter()
            .flat_map(|item| match item {
                RenderItem::Text(text) => vec![text],
                RenderItem::Group(group) => texts(group),
                RenderItem::Path(_) => Vec::new(),
            })
            .collect()
    }

    let mut ir = fm_parser::parse(
        "flowchart LR\nsubgraph G[Group]\nA[Alpha] -->|hidden line| B[Beta]\nend\n\
         style A fill:none,stroke:none\nlinkStyle 0 stroke:none\n",
    )
    .ir;
    let layout = fm_layout::layout_diagram(&ir);
    let baseline = fm_layout::build_render_scene(&ir, &layout);
    for invalid in [
        "url(https://example.invalid/paint)",
        "#12",
        "rgb(NaN,0,0)",
        "notacolor",
        "red;opacity:0",
    ] {
        for key in [
            "primaryColor",
            "primaryBorderColor",
            "primaryTextColor",
            "lineColor",
            "clusterBkg",
            "clusterBorder",
            "background",
        ] {
            ir.meta
                .theme_overrides
                .theme_variables
                .insert(key.into(), invalid.into());
        }
        assert_eq!(
            fm_layout::build_render_scene(&ir, &layout),
            baseline,
            "accepted invalid palette {invalid}"
        );
    }

    ir.meta.theme_overrides.theme_variables.clear();
    for (key, value) in [
        ("primaryColor", "rgba(12,34,56,0.5)"),
        ("primaryBorderColor", "#123456"),
        ("lineColor", "#654321"),
        ("clusterBkg", "#abcdef"),
        ("textColor", "#13579b"),
    ] {
        ir.meta
            .theme_overrides
            .theme_variables
            .insert(key.into(), value.into());
    }
    let scene = fm_layout::build_render_scene(&ir, &layout);
    let shapes = paths(&scene.root);
    let alpha = ir.nodes.iter().position(|node| node.id == "A").unwrap();
    let beta = ir.nodes.iter().position(|node| node.id == "B").unwrap();
    let alpha_path = shapes
        .iter()
        .find(|path| path.source == RenderSource::Node(alpha))
        .unwrap();
    assert!(
        alpha_path.fill.is_none() && alpha_path.stroke.is_none(),
        "theme resurrected disabled paints"
    );
    let beta_path = shapes
        .iter()
        .find(|path| path.source == RenderSource::Node(beta))
        .unwrap();
    assert_eq!(
        beta_path.fill,
        Some(FillStyle::Solid {
            color: "rgba(12,34,56,0.5)".into(),
            opacity: 1.0
        })
    );
    let hidden_edge = shapes
        .iter()
        .find(|path| path.source == RenderSource::Edge(0) && path.fill.is_none())
        .unwrap();
    assert!(hidden_edge.stroke.is_none());
    assert_eq!(hidden_edge.marker_end, fm_layout::MarkerKind::None);
    assert!(
        texts(&scene.root)
            .iter()
            .all(|text| matches!(&text.fill, FillStyle::Solid { color, .. } if color == "#13579b"))
    );
}
