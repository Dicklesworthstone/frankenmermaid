//! Executable geometry corpus verification across canonical and fallback renderers (#23).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::Command;

use fm_core::MermaidParseMode;
use fm_layout::{
    CorpusCaseCategory, CorpusExpectedOutcome, DEFAULT_GEOMETRY_TOLERANCE, DisplayCommand,
    DisplayListConfig, DisplayMarkerKind, GEOMETRY_CORPUS_SCHEMA_VERSION, GeometryCorpus,
    LayoutConfig, canonical_corpus_definitions, emit_display_list, emit_display_list_from_layout,
    extract_normalized_geometry, layout_diagram_with_config, verify_case_geometry,
    verify_rejection,
};
use fm_render_canvas::{
    CanvasRenderConfig, DrawOperation, MockCanvas2dContext, render_to_canvas_with_layout,
};
use fm_render_svg::{SvgRenderConfig, render_svg_with_layout};
use fm_render_term::{
    TermColorMode, TermRenderConfig, render_term_with_layout_and_config, strip_ansi_escapes,
};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn load_corpus() -> GeometryCorpus {
    let path = repo_root().join("evidence/geometry_corpus_v1.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
}

fn load_fallback_report() -> Value {
    let path = repo_root().join("evidence/geometry_corpus_fallback_report_v1.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|err| panic!("failed to parse {}: {err}", path.display()))
}

fn html_escape_minimal(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn svg_contains_text(svg: &str, text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    let escaped = html_escape_minimal(text);
    if svg.contains(text) || svg.contains(&escaped) {
        return true;
    }
    // Multi-word labels can be wrapped across <tspan> elements.
    text.split_whitespace()
        .all(|word| svg.contains(word) || svg.contains(&html_escape_minimal(word)))
}

fn canvas_contains_text(ops: &[DrawOperation], text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    let pieces: Vec<&str> = ops
        .iter()
        .filter_map(|op| match op {
            DrawOperation::FillText(s, _, _) | DrawOperation::StrokeText(s, _, _) => {
                Some(s.as_str())
            }
            _ => None,
        })
        .collect();
    let joined_newline = pieces.join("\n");
    if joined_newline.contains(text) {
        return true;
    }
    let joined_compact = pieces.join("");
    if joined_compact.contains(text) {
        return true;
    }
    text.split_whitespace()
        .all(|word| joined_newline.contains(word) || joined_compact.contains(word))
}

fn assert_sgr_balanced_per_line(output: &str, case_id: &str) {
    for (line_idx, line) in output.lines().enumerate() {
        let bytes = line.as_bytes();
        let mut idx = 0;
        let mut active = false;
        while idx < bytes.len() {
            if bytes[idx] == 0x1b && idx + 1 < bytes.len() && bytes[idx + 1] == b'[' {
                let start = idx + 2;
                let mut end = start;
                while end < bytes.len() && bytes[end] != b'm' {
                    end += 1;
                }
                assert!(
                    end < bytes.len(),
                    "case `{case_id}` line {line_idx} contains unterminated CSI sequence"
                );
                let params = &line[start..end];
                active = !(params.is_empty() || params == "0");
                idx = end + 1;
            } else {
                idx += 1;
            }
        }
        assert!(
            !active,
            "case `{case_id}` line {line_idx} leaked active ANSI SGR across newline"
        );
    }
}

#[test]
fn canonical_geometry_corpus_matches_reviewed_expectations_across_all_backends() {
    let corpus = load_corpus();
    assert_eq!(corpus.schema_version, GEOMETRY_CORPUS_SCHEMA_VERSION);

    let definitions = canonical_corpus_definitions();
    assert_eq!(
        corpus.cases.len(),
        definitions.len(),
        "published corpus case count drifted from canonical definitions"
    );
    for (case, def) in corpus.cases.iter().zip(&definitions) {
        assert_eq!(case.id, def.id, "corpus case ordering/ID drifted");
        assert_eq!(
            case.source, def.source,
            "corpus source drifted for {}",
            case.id
        );
    }

    let font_metrics = corpus.pinned_metrics.to_font_metrics();
    let svg_config = SvgRenderConfig {
        font_size: corpus.pinned_metrics.font_size,
        line_height: corpus.pinned_metrics.line_height,
        ..SvgRenderConfig::default()
    };
    let canvas_config = CanvasRenderConfig {
        font_size: f64::from(corpus.pinned_metrics.font_size),
        line_height: f64::from(corpus.pinned_metrics.line_height),
        ..CanvasRenderConfig::default()
    };

    let mut categories_seen = BTreeSet::new();

    for case in &corpus.cases {
        categories_seen.insert(format!("{:?}", case.category));
        let parsed = fm_parser::parse_with_mode(&case.source, MermaidParseMode::Strict);
        let budget = case.budget_override.unwrap_or(corpus.pinned_budget);
        let dl_config = DisplayListConfig {
            text_metrics: corpus.pinned_metrics.clone(),
            budget,
            ..DisplayListConfig::default()
        };

        match &case.expected {
            CorpusExpectedOutcome::Rejected { rejection } => {
                let observed = emit_display_list(&parsed.ir, &dl_config);
                verify_rejection(&case.id, rejection, observed.as_ref())
                    .unwrap_or_else(|div| panic!("{div}"));
            }
            CorpusExpectedOutcome::Valid { geometry: expected } => {
                // Single canonical parse + single canonical layout shared across all 4 backends.
                let layout = layout_diagram_with_config(
                    &parsed.ir,
                    LayoutConfig {
                        font_metrics: Some(font_metrics.clone()),
                        ..LayoutConfig::default()
                    },
                );

                // 1. Display list
                let list = emit_display_list_from_layout(&parsed.ir, &layout, &dl_config)
                    .unwrap_or_else(|err| {
                        panic!(
                            "valid case `{}` failed display-list emission: {err}",
                            case.id
                        )
                    });
                let observed = extract_normalized_geometry(&parsed.ir, &layout, &list);
                verify_case_geometry(&case.id, expected, &observed, DEFAULT_GEOMETRY_TOLERANCE)
                    .unwrap_or_else(|div| panic!("{div}"));

                let mut group_depth = 0_i32;
                let mut clip_depth = 0_i32;
                for item in &list.items {
                    match &item.command {
                        DisplayCommand::PushGroup { .. } => group_depth += 1,
                        DisplayCommand::PopGroup => group_depth -= 1,
                        DisplayCommand::PushClip { .. } => clip_depth += 1,
                        DisplayCommand::PopClip => clip_depth -= 1,
                        _ => {}
                    }
                    assert!(group_depth >= 0, "negative group stack in {}", case.id);
                    assert!(clip_depth >= 0, "negative clip stack in {}", case.id);
                }
                assert_eq!(group_depth, 0, "unbalanced group stack in {}", case.id);
                assert_eq!(clip_depth, 0, "unbalanced clip stack in {}", case.id);

                // 2. SVG from the exact same layout
                let svg = render_svg_with_layout(&parsed.ir, &layout, &svg_config);
                assert!(
                    svg.trim_start().starts_with("<svg"),
                    "SVG backend did not emit <svg> for {}",
                    case.id
                );
                assert!(
                    svg.contains("viewBox="),
                    "SVG backend omitted viewBox for {}",
                    case.id
                );
                for node in &expected.nodes {
                    if !node.label.is_empty()
                        && !node.label.starts_with('[')
                        && !node.label.starts_with("__")
                    {
                        assert!(
                            svg_contains_text(&svg, &node.label),
                            "SVG missing node label `{}` in case `{}`",
                            node.label,
                            case.id
                        );
                    }
                }
                for group in &expected.groups {
                    if let Some(title) = &group.title {
                        assert!(
                            svg_contains_text(&svg, title),
                            "SVG missing group title `{title}` in case `{}`",
                            case.id
                        );
                    }
                }
                for span in &expected.label_spans {
                    if !span.text.is_empty() {
                        assert!(
                            svg_contains_text(&svg, &span.text),
                            "SVG missing display-list label span `{}` ({}) in case `{}`",
                            span.text,
                            span.source_kind,
                            case.id
                        );
                    }
                }

                // 3. Canvas2D from the exact same layout
                let mut canvas_ctx = MockCanvas2dContext::new(1200.0, 900.0);
                let _canvas_res = render_to_canvas_with_layout(
                    &parsed.ir,
                    &layout,
                    &mut canvas_ctx,
                    &canvas_config,
                );
                let ops = canvas_ctx.operations();
                assert!(
                    !ops.is_empty(),
                    "Canvas backend emitted zero draw operations for {}",
                    case.id
                );
                let saves = ops
                    .iter()
                    .filter(|op| matches!(op, DrawOperation::Save))
                    .count();
                let restores = ops
                    .iter()
                    .filter(|op| matches!(op, DrawOperation::Restore))
                    .count();
                assert_eq!(
                    saves, restores,
                    "Canvas Save/Restore imbalance in case `{}`",
                    case.id
                );
                for node in &expected.nodes {
                    if !node.label.is_empty()
                        && !node.label.starts_with('[')
                        && !node.label.starts_with("__")
                    {
                        assert!(
                            canvas_contains_text(ops, &node.label),
                            "Canvas missing node label `{}` in case `{}`",
                            node.label,
                            case.id
                        );
                    }
                }
                for span in &expected.label_spans {
                    if !span.text.is_empty() {
                        assert!(
                            canvas_contains_text(ops, &span.text),
                            "Canvas missing display-list label span `{}` ({}) in case `{}`",
                            span.text,
                            span.source_kind,
                            case.id
                        );
                    }
                }

                // 4. Terminal from the exact same layout
                let (cols, rows) = if case.category == CorpusCaseCategory::ClippedLabels {
                    (40, 14)
                } else {
                    (100, 32)
                };
                let term_config = TermRenderConfig {
                    color_mode: TermColorMode::TrueColor,
                    ..TermRenderConfig::default()
                };
                let term = render_term_with_layout_and_config(
                    &parsed.ir,
                    &layout,
                    &term_config,
                    cols,
                    rows,
                );
                assert!(
                    term.width <= cols && term.height <= rows,
                    "Terminal output {}x{} exceeded viewport {}x{} for case `{}`",
                    term.width,
                    term.height,
                    cols,
                    rows,
                    case.id
                );
                assert_sgr_balanced_per_line(&term.output, &case.id);
                let plain_term = strip_ansi_escapes(&term.output);
                assert!(
                    !plain_term.trim().is_empty(),
                    "Terminal backend emitted empty output for case `{}`",
                    case.id
                );

                // Category-specific cross-backend geometry invariants
                match case.category {
                    CorpusCaseCategory::Grouping => {
                        assert!(
                            !expected.groups.is_empty(),
                            "grouping case must have groups"
                        );
                        let node_by_id: BTreeMap<&str, _> =
                            expected.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
                        for group in &expected.groups {
                            assert!(
                                !group.member_node_ids.is_empty(),
                                "group must enclose members in {}",
                                case.id
                            );
                            for member_id in &group.member_node_ids {
                                let member = node_by_id
                                    .get(member_id.as_str())
                                    .expect("group member exists");
                                assert!(
                                    group.bounds.contains_rect(&member.bounds, 1.0),
                                    "group {:?} bounds {:?} do not enclose member `{}` {:?}",
                                    group.title,
                                    group.bounds,
                                    member_id,
                                    member.bounds
                                );
                            }
                            if let Some(title) = &group.title {
                                assert!(
                                    plain_term.contains(title.as_str()),
                                    "Terminal missing group title `{title}` in case `{}`",
                                    case.id
                                );
                            }
                        }
                    }
                    CorpusCaseCategory::ClippedLabels => {
                        for line in plain_term.lines() {
                            assert!(
                                UnicodeWidthStr::width(line) <= cols,
                                "clipped terminal line exceeded {cols} cols: `{line}`"
                            );
                        }
                        assert!(
                            expected
                                .nodes
                                .iter()
                                .any(|n| n.label.contains("LongDeterministicNodeCaption")),
                            "canonical display list must preserve full unclipped node text"
                        );
                    }
                    CorpusCaseCategory::StableOrdering => {
                        let layout_again = layout_diagram_with_config(
                            &parsed.ir,
                            LayoutConfig {
                                font_metrics: Some(font_metrics.clone()),
                                ..LayoutConfig::default()
                            },
                        );
                        let list_again =
                            emit_display_list_from_layout(&parsed.ir, &layout_again, &dl_config)
                                .expect("second emission succeeds");
                        assert_eq!(
                            list.digest_fnv1a64(),
                            list_again.digest_fnv1a64(),
                            "stable ordering digest drifted across identical runs"
                        );
                    }
                    CorpusCaseCategory::DisconnectedComponents => {
                        assert_eq!(expected.component_count, 3);
                        for label in ["Alpha One", "Beta One", "Isolated Node"] {
                            assert!(
                                plain_term.contains(label),
                                "Terminal missing disconnected component label `{label}`"
                            );
                        }
                    }
                    CorpusCaseCategory::RtlLabels => {
                        assert!(
                            expected.nodes.iter().any(|n| n.rtl_label),
                            "RTL case must detect RTL node labels"
                        );
                        assert!(
                            expected.label_spans.iter().any(|s| s.rtl),
                            "RTL case must detect RTL label spans"
                        );
                        for rtl_word in ["مرحبا", "שלום"] {
                            assert!(svg.contains(rtl_word), "SVG dropped RTL text `{rtl_word}`");
                            assert!(
                                canvas_contains_text(ops, rtl_word),
                                "Canvas dropped RTL text `{rtl_word}`"
                            );
                            assert!(
                                plain_term.contains(rtl_word),
                                "Terminal dropped RTL text `{rtl_word}`"
                            );
                        }
                    }
                    CorpusCaseCategory::Cyclic => {
                        assert!(expected.has_cycle, "cyclic case must record has_cycle=true");
                        for edge in &expected.edges {
                            assert!(
                                edge.route.len() >= 2,
                                "cyclic edge `{}` route must have >= 2 points",
                                edge.edge_index
                            );
                            for pt in &edge.route {
                                assert!(pt.x.is_finite() && pt.y.is_finite());
                            }
                        }
                    }
                    CorpusCaseCategory::MarkersAndStyles => {
                        assert!(
                            expected.edges.iter().any(|e| {
                                e.marker_start != DisplayMarkerKind::None
                                    && e.marker_end != DisplayMarkerKind::None
                            }),
                            "markers case must include duplex markers"
                        );
                        assert!(
                            svg.contains("<marker"),
                            "SVG must emit marker defs for markers case"
                        );
                        assert!(
                            term.output.contains("\x1b[38;2;"),
                            "TrueColor terminal render must preserve style RGB escapes"
                        );
                    }
                    _ => {}
                }
            }
        }
    }

    for required in [
        "Grouping",
        "ClippedLabels",
        "StableOrdering",
        "DisconnectedComponents",
        "RtlLabels",
        "Cyclic",
        "MarkersAndStyles",
        "UnsupportedInFallback",
        "Malformed",
        "Oversized",
    ] {
        assert!(
            categories_seen.contains(required),
            "corpus missing required category `{required}`"
        );
    }
}

#[test]
fn negative_control_catches_intentional_geometry_drift() {
    let corpus = load_corpus();

    let grouping_case = corpus
        .cases
        .iter()
        .find(|c| c.id == "flowchart_grouping_nested")
        .expect("grouping case exists");
    let CorpusExpectedOutcome::Valid { geometry: baseline } = &grouping_case.expected else {
        panic!("grouping case must be valid");
    };

    // 1. Node bounds drift
    let mut drifted = baseline.clone();
    drifted.nodes[0].bounds.x += 5.0;
    let err = verify_case_geometry(
        &grouping_case.id,
        baseline,
        &drifted,
        DEFAULT_GEOMETRY_TOLERANCE,
    )
    .expect_err("node bounds drift must fail verification");
    assert_eq!(err.field, "nodes[0].bounds");

    // 2. Group membership drift
    let mut drifted = baseline.clone();
    drifted.groups[0].member_node_ids.pop();
    let err = verify_case_geometry(
        &grouping_case.id,
        baseline,
        &drifted,
        DEFAULT_GEOMETRY_TOLERANCE,
    )
    .expect_err("group membership drift must fail verification");
    assert_eq!(err.field, "groups[0].member_node_ids");

    // 3. Edge route drift
    let mut drifted = baseline.clone();
    drifted.edges[0].route[0].y += 3.0;
    let err = verify_case_geometry(
        &grouping_case.id,
        baseline,
        &drifted,
        DEFAULT_GEOMETRY_TOLERANCE,
    )
    .expect_err("edge route drift must fail verification");
    assert_eq!(err.field, "edges[0].route[0]");

    // 4. Marker drift
    let mut drifted = baseline.clone();
    drifted.edges[0].marker_end = DisplayMarkerKind::Cross;
    let err = verify_case_geometry(
        &grouping_case.id,
        baseline,
        &drifted,
        DEFAULT_GEOMETRY_TOLERANCE,
    )
    .expect_err("edge marker drift must fail verification");
    assert_eq!(err.field, "edges[0].markers");

    // 5. Label span drift
    let mut drifted = baseline.clone();
    drifted.label_spans[0].bounds.width += 4.0;
    let err = verify_case_geometry(
        &grouping_case.id,
        baseline,
        &drifted,
        DEFAULT_GEOMETRY_TOLERANCE,
    )
    .expect_err("label span drift must fail verification");
    assert_eq!(err.field, "label_spans[0].bounds");

    // 6. Negative control for rejected case receiving a valid display list
    let rejected_case = corpus
        .cases
        .iter()
        .find(|c| c.id == "malformed_broken_init")
        .expect("malformed case exists");
    let CorpusExpectedOutcome::Rejected { rejection } = &rejected_case.expected else {
        panic!("malformed case must be rejected");
    };
    let valid_parsed = fm_parser::parse_with_mode(&grouping_case.source, MermaidParseMode::Strict);
    let valid_list = emit_display_list(
        &valid_parsed.ir,
        &DisplayListConfig {
            text_metrics: corpus.pinned_metrics.clone(),
            budget: corpus.pinned_budget,
            ..DisplayListConfig::default()
        },
    )
    .expect("valid diagram emits display list");
    let rej_err = verify_rejection(&rejected_case.id, rejection, Ok(&valid_list))
        .expect_err("passing a valid display list for a rejected case must fail");
    assert_eq!(rej_err.field, "outcome");
}

#[test]
fn fallback_report_covers_all_cases_and_never_treats_placeholders_as_pass() {
    let corpus = load_corpus();
    let report = load_fallback_report();

    assert_eq!(report["schema_version"].as_u64(), Some(1));
    assert_eq!(
        report["corpus_schema_version"].as_u64(),
        Some(u64::from(corpus.schema_version))
    );
    assert_eq!(
        report["placeholder_treated_as_pass"].as_bool(),
        Some(false),
        "fallback report must never treat placeholder diagrams as passes"
    );

    let results = report["results"]
        .as_array()
        .expect("fallback report results array");
    assert_eq!(
        results.len(),
        corpus.cases.len(),
        "fallback report must cover every corpus case"
    );

    let corpus_ids: Vec<&str> = corpus.cases.iter().map(|c| c.id.as_str()).collect();
    let report_ids: Vec<&str> = results
        .iter()
        .map(|r| r["case_id"].as_str().expect("case_id string"))
        .collect();
    assert_eq!(corpus_ids, report_ids, "fallback report case IDs drifted");

    let mut count_sum = 0_u64;
    for val in report["classification_counts"]
        .as_object()
        .expect("classification_counts map")
        .values()
    {
        count_sum += val.as_u64().expect("classification count integer");
    }
    assert_eq!(count_sum, results.len() as u64);

    let mut saw_kanban_unsupported = false;
    for entry in results {
        let case_id = entry["case_id"].as_str().unwrap_or("");
        let canonical = entry["canonical_outcome"].as_str().unwrap_or("");
        let fallback = entry["fallback_outcome"].as_str().unwrap_or("");
        let classification = entry["classification"].as_str().unwrap_or("");
        let passed = entry["passed_equivalence"].as_bool().unwrap_or(false);

        if canonical == "valid" && fallback != "rendered_svg" {
            assert!(
                !passed,
                "case `{case_id}` returned `{fallback}` and must NEVER be marked passed"
            );
            assert_eq!(classification, "unsupported_in_fallback");
        }
        if fallback == "placeholder_rejected" {
            assert!(
                !passed,
                "placeholder outcome for `{case_id}` must NEVER be marked passed"
            );
        }
        if case_id == "kanban_unsupported_in_fallback" {
            saw_kanban_unsupported = true;
            assert_eq!(classification, "unsupported_in_fallback");
            assert!(!passed);
        }
    }
    assert!(
        saw_kanban_unsupported,
        "fallback report must include kanban_unsupported_in_fallback"
    );
}

#[test]
fn live_fallback_verifier_matches_published_report_when_configured() {
    let Ok(fallback_bin) = std::env::var("FM_FALLBACK_MARKDOWN_BIN") else {
        // Optional cross-repo binary; skip live replay unless explicitly provided.
        return;
    };
    let root = repo_root();
    let script = root.join("scripts/verify_geometry_corpus_fallback.py");
    let corpus_path = root.join("evidence/geometry_corpus_v1.json");
    let output = Command::new("python3")
        .arg(&script)
        .arg("--corpus")
        .arg(&corpus_path)
        .arg("--fallback-bin")
        .arg(&fallback_bin)
        .output()
        .expect("run verify_geometry_corpus_fallback.py");
    assert!(
        output.status.success(),
        "fallback verifier script failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let live: Value =
        serde_json::from_slice(&output.stdout).expect("parse live fallback verifier JSON");
    let published = load_fallback_report();
    assert_eq!(
        live["classification_counts"], published["classification_counts"],
        "live fallback classification counts diverged from published report"
    );
    assert_eq!(
        live["results"], published["results"],
        "live fallback per-case disagreements diverged from published report"
    );
}
