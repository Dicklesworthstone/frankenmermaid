//! ER crow's-foot cardinality on the canvas and WebGPU surfaces (bd-hh0o7).
//!
//! THE DEFECT. bd-dun16 landed mermaid's four crow's-foot shapes in fm-render-svg (6/6 agree
//! against the pinned 11.15.0 bundle, `scripts/headtohead/er_marker_diff.mjs`). Canvas2D and
//! WebGPU drew NOTHING for the same eight `MarkerKind` variants.
//!
//! ⚠️ DRAWING NOTHING WAS THE DELIBERATE CHOICE, NOT AN OVERSIGHT. `GpuMarkerKind`'s fallback is
//! `Arrow`, and an arrowhead where a crow's foot belongs does not read as "cardinality
//! unavailable" — it reads as a DIFFERENT cardinality, so the diagram states something FALSE
//! rather than something incomplete. That reasoning is now satisfied by drawing the right shape,
//! not by drawing none. Outlines go through the segment pipeline; optional-cardinality bubbles
//! also have filled interiors in the preceding marker pass so the shaft cannot cross the zero.
//!
//! THE CONTROL THE BEAD REQUIRES: asserting "a marker was drawn" passes on one shared glyph used
//! for all four forms. So every assertion here is a DIFFERENCE — between forms, and between the
//! two ends of one form.

use fm_render_canvas::{
    Canvas2dRenderer, CanvasRenderConfig, GpuMarkerKind, GpuRenderPlan, GpuTextSource,
    MockCanvas2dContext,
};

/// The four cardinality notations, each as a complete ER document.
const FORMS: [(&str, &str); 4] = [
    ("exactly one", "erDiagram\n  A ||--|| B : r\n"),
    ("zero or one", "erDiagram\n  A |o--o| B : r\n"),
    ("one or more", "erDiagram\n  A }|--|{ B : r\n"),
    ("zero or more", "erDiagram\n  A }o--o{ B : r\n"),
];

fn plan(source: &str) -> GpuRenderPlan {
    let ir = fm_parser::parse(source).ir;
    let layout = fm_layout::layout_diagram(&ir);
    GpuRenderPlan::from_layout(&ir, &layout, 1.5)
}

/// One segment as rounded integer endpoints, so float noise cannot make two identical shapes
/// compare different.
type SegmentKey = (i64, i64, i64, i64);

/// A form's marker segments as a sorted key set. Positions are relative to nothing in particular —
/// what matters is the SET.
fn segment_shape(source: &str) -> Vec<SegmentKey> {
    let mut shape: Vec<SegmentKey> = plan(source)
        .er_marker_segments
        .iter()
        .map(|s| {
            (
                (f64::from(s.from[0]) * 100.0).round() as i64,
                (f64::from(s.from[1]) * 100.0).round() as i64,
                (f64::from(s.to[0]) * 100.0).round() as i64,
                (f64::from(s.to[1]) * 100.0).round() as i64,
            )
        })
        .collect();
    shape.sort_unstable();
    shape
}

/// THE NEGATIVE CASE on the GPU path: an ER relationship emits geometry where it emitted none.
#[test]
fn er_cardinality_is_not_an_empty_gpu_scene() {
    for (name, source) in FORMS {
        let segments = plan(source).er_marker_segments;
        assert!(
            !segments.is_empty(),
            "{name} still plans zero crow's-foot segments"
        );
        for segment in &segments {
            assert!(
                segment.from != segment.to,
                "{name} planned a degenerate zero-length segment"
            );
        }
    }
}

/// THE CONTROL THE BEAD REQUIRES: the four forms must draw DIFFERENT shapes.
///
/// Asserting only "a marker exists" passes on a single shared glyph reused for all four, which is
/// the bd-vfxu failure shape. Comparing the four segment sets pairwise is what makes a shared glyph
/// impossible to ship.
#[test]
fn the_four_cardinality_forms_draw_different_shapes() {
    let shapes: Vec<(&str, Vec<SegmentKey>)> = FORMS
        .iter()
        .map(|(name, source)| (*name, segment_shape(source)))
        .collect();
    for i in 0..shapes.len() {
        for j in (i + 1)..shapes.len() {
            assert_ne!(
                shapes[i].1, shapes[j].1,
                "{} and {} draw the same shape, so the glyph is shared rather than per-form",
                shapes[i].0, shapes[j].0
            );
        }
    }
}

/// ⚠️ THE TWO ENDS OF ONE FORM ARE DIFFERENT GLYPHS, and a set-of-markers comparison passes on a
/// swap. So this checks an ASYMMETRIC notation: `A ||--o{ B` is "exactly one" at the left and
/// "zero or more" at the right, which must produce two visibly different clusters of segments.
///
/// Counted rather than positioned, because the count is what distinguishes the shapes: an
/// exactly-one end is two bars (2 segments) and a zero-or-more end is a sampled lens plus a sampled
/// bubble (24 + 16). A renderer that drew one glyph at both ends produces a segment total that is
/// exactly twice one of them, which no correct pairing can be.
#[test]
fn the_two_ends_of_an_asymmetric_relationship_differ() {
    let segments = plan("erDiagram\n  A ||--o{ B : r\n").er_marker_segments;
    // 2 bars at the "exactly one" end, 24 lens + 16 bubble at the "zero or more" end.
    assert_eq!(
        segments.len(),
        2 + 24 + 16,
        "the two ends are not the two distinct glyphs the notation asks for"
    );

    let symmetric_one = plan("erDiagram\n  A ||--|| B : r\n")
        .er_marker_segments
        .len();
    let symmetric_many = plan("erDiagram\n  A }o--o{ B : r\n")
        .er_marker_segments
        .len();
    assert_eq!(symmetric_one, 4, "exactly-one at both ends is four bars");
    assert_eq!(
        symmetric_many,
        2 * (24 + 16),
        "zero-or-more at both ends is two lens-plus-bubble clusters"
    );
    assert_ne!(
        segments.len(),
        symmetric_one,
        "the asymmetric relationship drew the symmetric one's shape"
    );
    assert_ne!(
        segments.len(),
        symmetric_many,
        "the asymmetric relationship drew the other symmetric shape"
    );
}

/// No ER endpoint may become a directional arrow. Zero-cardinality bubbles need an occluding
/// fill, but that dedicated glyph must not change the bars and lenses that express cardinality.
#[test]
fn crows_feet_never_become_directional_arrows() {
    for ((name, source), bubbles) in FORMS.into_iter().zip([0, 2, 0, 2]) {
        let plan = plan(source);
        assert!(
            !plan.er_marker_segments.is_empty(),
            "{name} planned no segments, so this assertion proves nothing"
        );
        assert_eq!(plan.arrowheads.len(), bubbles, "{name}: zero-bubble fills");
        assert!(
            plan.arrowheads
                .iter()
                .all(|marker| { marker.kind == GpuMarkerKind::ErBubble as u32 }),
            "{name} converted an ER endpoint into a directional marker"
        );
    }
}

#[test]
fn optional_cardinality_masks_keep_geometry_paint_and_submission_order() {
    use fm_layout::LayoutPoint;
    use fm_render_canvas::gpu_pipeline::{PrimitiveFamily, draw_batches};

    for (source, offsets) in [
        (FORMS[1].1, [21.0_f32, -21.0]),
        (FORMS[3].1, [30.0, -30.0]),
        ("erDiagram\n A |o--o{ B : r\n", [21.0, -30.0]),
    ] {
        let mut ir = fm_parser::parse(&format!(
            "{source}linkStyle 0 stroke:#ff000080,opacity:0.5,stroke-opacity:25%\n"
        ))
        .ir;
        assert_eq!(ir.edges.len(), 1);
        // A source-level theme override must win over the caller's node fill on both paths.
        ir.meta
            .theme_overrides
            .theme_variables
            .insert("primaryColor".to_owned(), "#22446680".to_owned());
        let config = CanvasRenderConfig {
            node_fill: "#ffffff".to_owned(),
            ..Default::default()
        };
        let mut layout = fm_layout::layout_diagram(&ir);
        for (dx, dy) in [
            (200.0_f32, 0.0_f32),
            (-200.0, 0.0),
            (0.0, 200.0),
            (0.0, -200.0),
            (120.0, 160.0),
            (-120.0, -160.0),
        ] {
            let start = LayoutPoint { x: 220.0, y: 180.0 };
            let end = LayoutPoint {
                x: start.x + dx,
                y: start.y + dy,
            };
            // Duplicate endpoint points must not turn a real route into a degenerate tangent.
            layout.edges[0].points = [start, start, end, end].into_iter().collect();
            let scene = fm_layout::build_render_scene(&ir, &layout);
            let direct = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            let from_scene =
                GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config);
            assert_eq!(direct.arrowheads, from_scene.arrowheads);
            assert_eq!(direct.arrowheads.len(), 2);
            let alpha = (128.0_f32 / 255.0) * 0.5 * 0.25;
            for (mask, (endpoint, offset)) in direct
                .arrowheads
                .iter()
                .zip([(start, offsets[0]), (end, offsets[1])])
            {
                assert_eq!(mask.kind, GpuMarkerKind::ErBubble as u32);
                assert_eq!(mask.edge_index, 0);
                assert_eq!(mask.size, 6.0);
                let length = dx.hypot(dy);
                assert!((mask.position[0] - (endpoint.x + offset * dx / length)).abs() < 0.001);
                assert!((mask.position[1] - (endpoint.y + offset * dy / length)).abs() < 0.001);
                let expected_fill = [34.0 / 255.0, 68.0 / 255.0, 102.0 / 255.0, alpha];
                for (actual, expected) in mask.fill.into_iter().zip(expected_fill) {
                    assert!((actual - expected).abs() < 0.00001);
                }
                assert_eq!(mask.color, [1.0, 0.0, 0.0, alpha]);
            }
            for plan in [&direct, &from_scene] {
                assert!(plan.sequence_central_connection_start.is_none());
                let batches = draw_batches(plan);
                let index = |family| {
                    batches
                        .iter()
                        .position(|batch| batch.family == family)
                        .unwrap()
                };
                assert!(index(PrimitiveFamily::Edge) < index(PrimitiveFamily::Arrowhead));
                assert!(index(PrimitiveFamily::Arrowhead) < index(PrimitiveFamily::ErMarker));
                assert!(index(PrimitiveFamily::ErMarker) < index(PrimitiveFamily::Node));
            }
        }
    }
}

#[test]
fn er_glyphs_replace_numeric_text_without_dropping_class_multiplicities() {
    for (name, source) in FORMS.into_iter().chain([(
        "class multiplicities",
        "classDiagram\n A \"0..1\" --> \"0..N\" B : r\n",
    )]) {
        let ir = fm_parser::parse(source).ir;
        assert_eq!(ir.edges.len(), 1);
        let layout = fm_layout::layout_diagram(&ir);
        let scene = fm_layout::build_render_scene(&ir, &layout);
        let config = CanvasRenderConfig::default();
        for plan in [
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
        ] {
            let text_for = |run: &fm_render_canvas::GpuTextRun| -> String {
                plan.text_quads[run.first_quad as usize..][..run.quad_count as usize]
                    .iter()
                    .map(|quad| {
                        plan.glyph_atlas
                            .cells
                            .iter()
                            .find(|cell| cell.uv_min == quad.uv_min && cell.uv_max == quad.uv_max)
                            .expect("every drawn glyph has an atlas cell")
                            .glyph
                    })
                    .collect()
            };
            let cardinalities: Vec<_> = plan
                .text_runs
                .iter()
                .filter(|run| {
                    matches!(
                        run.source,
                        GpuTextSource::EdgeSourceCardinality | GpuTextSource::EdgeTargetCardinality
                    )
                })
                .map(|run| (run.source, run.node_index, text_for(run)))
                .collect();
            if ir.diagram_type == fm_core::DiagramType::Class {
                assert_eq!(
                    cardinalities,
                    [
                        (GpuTextSource::EdgeSourceCardinality, 0, "0..1".to_owned()),
                        (GpuTextSource::EdgeTargetCardinality, 0, "0..N".to_owned()),
                    ],
                    "quoted class multiplicities must retain their text at the correct ends"
                );
            } else {
                assert!(!plan.er_marker_segments.is_empty());
                assert!(
                    cardinalities.is_empty(),
                    "{name}: redundant numeric cardinalities"
                );
                assert!(
                    plan.text_runs
                        .iter()
                        .all(|run| { !matches!(text_for(run).as_str(), "0..1" | "0..N") })
                );
            }
            assert!(
                plan.text_runs
                    .iter()
                    .any(|run| { run.source == GpuTextSource::Edge && text_for(run) == "r" }),
                "{name}: the relationship caption must remain visible"
            );
        }
    }
}

/// THE NEGATIVE CASE on the Canvas2D path, and the CONTROL, in one test.
///
/// ⚠️ NEITHER A DRAW-CALL COUNT NOR A COMPARISON AGAINST AN UNMARKED DIAGRAM DISCRIMINATES, and
/// both were tried. An ER diagram has entities, labels and an edge to draw, so its call count
/// exceeds a bare relationship's whether or not one crow's foot is drawn — that version passed with
/// the marker code DISARMED. And the counts do not separate the forms either: exactly-one is four
/// bar strokes and zero-or-more is two lenses plus two bubbles, both four calls.
///
/// What DOES discriminate is the shape of the recorded operations, because the four glyphs are made
/// of different primitives:
///
///   exactly one   bars only          -> no arcs, no quadratics
///   zero or one   bar + bubble       -> arcs, no quadratics
///   one or more   lens + bar         -> quadratics, no arcs
///   zero or more  lens + bubble      -> both
///
/// A surface drawing nothing gives all four the baseline counts; a surface drawing one shared glyph
/// gives all four the same counts as each other. Neither passes.
#[test]
fn each_form_draws_its_own_primitives_on_the_canvas() {
    use fm_render_canvas::DrawOperation;

    // The same diagram with no cardinality at all, so whatever the entities and edge draw is
    // subtracted rather than mistaken for a marker.
    let (base_arcs, base_quads) = primitive_counts("erDiagram\n  A .. B : r\n");

    let mut seen = Vec::new();
    for (name, source) in FORMS {
        let (arcs, quads) = primitive_counts(source);
        let extra = (
            arcs.saturating_sub(base_arcs),
            quads.saturating_sub(base_quads),
        );
        seen.push((name, extra));
    }

    // Two per relationship: one glyph at each end.
    assert_eq!(seen[0].1, (0, 0), "exactly one should draw bars only");
    assert_eq!(seen[1].1, (2, 0), "zero or one should draw two bubbles");
    assert_eq!(seen[2].1, (0, 4), "one or more should draw two lenses");
    assert_eq!(
        seen[3].1,
        (2, 4),
        "zero or more should draw two lenses and two bubbles"
    );

    // And the bars are there for the form that is nothing but bars, which the counts above cannot
    // see — otherwise "exactly one" would pass by drawing nothing at all.
    let ops = operations("erDiagram\n  A ||--|| B : r\n");
    let plain_ops = operations("erDiagram\n  A .. B : r\n");
    let lines = |ops: &[DrawOperation]| {
        ops.iter()
            .filter(|op| matches!(op, DrawOperation::LineTo(_, _)))
            .count()
    };
    assert!(
        lines(&ops) > lines(&plain_ops),
        "exactly-one drew no extra line segments, so its four bars are missing"
    );
}

fn operations(source: &str) -> Vec<fm_render_canvas::DrawOperation> {
    let ir = fm_parser::parse(source).ir;
    let layout = fm_layout::layout_diagram(&ir);
    let mut renderer = Canvas2dRenderer::new(CanvasRenderConfig::default());
    let mut ctx = MockCanvas2dContext::new(1200.0, 900.0);
    renderer.render(&layout, &ir, &mut ctx);
    ctx.operations().to_vec()
}

fn primitive_counts(source: &str) -> (usize, usize) {
    use fm_render_canvas::DrawOperation;
    let ops = operations(source);
    let arcs = ops
        .iter()
        .filter(|op| matches!(op, DrawOperation::Arc(..)))
        .count();
    let quads = ops
        .iter()
        .filter(|op| matches!(op, DrawOperation::QuadraticCurveTo(..)))
        .count();
    (arcs, quads)
}

/// A non-ER diagram plans none of this.
#[test]
fn other_diagram_types_plan_no_crows_feet() {
    let flowchart = plan("flowchart LR\n  A --> B\n");
    assert!(
        flowchart.er_marker_segments.is_empty(),
        "a flowchart planned crow's-foot segments"
    );
    assert!(
        !flowchart.edge_segments.is_empty(),
        "the flowchart planned no edges at all, so this control proves nothing"
    );
}
