//! Cross-backend SVG vs Terminal style parity and CLI color-mode acceptance tests (#24).

use std::io::Write;
use std::process::{Command, Stdio};

use fm_core::{MermaidRenderMode, MermaidTier};
use fm_render_svg::render_svg;
use fm_render_term::{
    TermColor, TermColorMode, TermRenderConfig, TermRgb, TermStyleSource, render_term_with_config,
};
use tempfile::NamedTempFile;

fn run_cli(args: &[&str], stdin_data: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_frankenmermaid"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn frankenmermaid");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_data.as_bytes()).expect("write stdin");
    }
    child.wait_with_output().expect("wait frankenmermaid")
}

#[test]
fn resolved_colors_match_svg_for_shared_classdef_style_and_linkstyle_properties() {
    let source = "\
flowchart LR
  classDef primary fill:#dbeafe,stroke:#1d4ed8,color:#1e3a8a,font-weight:bold
  A[Gateway]:::primary -->|RPC| B[Worker]:::primary
  style B fill:#fef3c7,stroke:#d97706,color:#92400e,font-style:italic
  linkStyle 0 stroke:#0f766e,color:#115e59
";
    let parsed = fm_parser::parse(source);
    let svg = render_svg(&parsed.ir).to_ascii_lowercase();
    let term = render_term_with_config(
        &parsed.ir,
        &TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            color_mode: TermColorMode::TrueColor,
            max_width: 120,
            max_height: 30,
            ..TermRenderConfig::default()
        },
        100,
        24,
    );

    let runs: Vec<_> = term.styled_rows.iter().flatten().collect();

    // Helper: assert both SVG and Terminal resolve the exact same RGB color for a target channel.
    let assert_shared_rgb = |expected_hex: &str, rgb: TermRgb, found_in_term: bool, what: &str| {
        assert!(
            svg.contains(expected_hex),
            "SVG must contain resolved {what} color {expected_hex}"
        );
        assert!(
            found_in_term,
            "Terminal cells must resolve identical {what} color {expected_hex} ({rgb:?})"
        );
    };

    let expected_node_a_fill = TermRgb::new(0xdb, 0xea, 0xfe);
    let expected_node_a_stroke = TermRgb::new(0x1d, 0x4e, 0xd8);
    let expected_node_a_text = TermRgb::new(0x1e, 0x3a, 0x8a);
    let expected_node_b_fill = TermRgb::new(0xfe, 0xf3, 0xc7);
    let expected_node_b_stroke = TermRgb::new(0xd9, 0x77, 0x06);
    let expected_node_b_text = TermRgb::new(0x92, 0x40, 0x0e);
    let expected_edge_stroke = TermRgb::new(0x0f, 0x76, 0x6e);
    let expected_edge_text = TermRgb::new(0x11, 0x5e, 0x59);

    assert_shared_rgb(
        "#dbeafe",
        expected_node_a_fill,
        runs.iter().any(|r| {
            r.text.contains("Gateway") && r.style.bg == Some(TermColor::Rgb(expected_node_a_fill))
        }),
        "node A fill",
    );
    assert_shared_rgb(
        "#1d4ed8",
        expected_node_a_stroke,
        runs.iter().any(|r| {
            r.style.source == TermStyleSource::NodeBorder { node_index: 0 }
                && r.style.fg == Some(TermColor::Rgb(expected_node_a_stroke))
        }),
        "node A stroke",
    );
    assert_shared_rgb(
        "#1e3a8a",
        expected_node_a_text,
        runs.iter().any(|r| {
            r.text.contains("Gateway") && r.style.fg == Some(TermColor::Rgb(expected_node_a_text))
        }),
        "node A label color",
    );
    assert_shared_rgb(
        "#fef3c7",
        expected_node_b_fill,
        runs.iter().any(|r| {
            r.text.contains("Worker") && r.style.bg == Some(TermColor::Rgb(expected_node_b_fill))
        }),
        "node B overridden fill",
    );
    assert_shared_rgb(
        "#d97706",
        expected_node_b_stroke,
        runs.iter().any(|r| {
            r.style.source == TermStyleSource::NodeBorder { node_index: 1 }
                && r.style.fg == Some(TermColor::Rgb(expected_node_b_stroke))
        }),
        "node B overridden stroke",
    );
    assert_shared_rgb(
        "#92400e",
        expected_node_b_text,
        runs.iter().any(|r| {
            r.text.contains("Worker") && r.style.fg == Some(TermColor::Rgb(expected_node_b_text))
        }),
        "node B overridden label color",
    );
    assert_shared_rgb(
        "#0f766e",
        expected_edge_stroke,
        runs.iter().any(|r| {
            r.style.source == TermStyleSource::EdgeStroke { edge_index: 0 }
                && r.style.fg == Some(TermColor::Rgb(expected_edge_stroke))
        }),
        "edge 0 stroke",
    );
    assert_shared_rgb(
        "#115e59",
        expected_edge_text,
        runs.iter().any(|r| {
            r.text.contains("RPC") && r.style.fg == Some(TermColor::Rgb(expected_edge_text))
        }),
        "edge 0 label color",
    );
}

#[test]
fn cli_term_color_preserves_styles_and_emits_targeted_diagnostics_only() {
    let source = "\
flowchart LR
  classDef hot fill:#f96,stroke:#333,opacity:0.5
  A[Alpha]:::hot --> B[Beta]
";

    let run = |extra_args: &[&str]| -> (String, Vec<String>) {
        let output_file = NamedTempFile::new().expect("temp file");
        let output_path = output_file.path().to_str().expect("utf-8 path").to_owned();
        let mut args = vec!["render", "-", "--json", "--output", &output_path];
        args.extend_from_slice(extra_args);
        let out = run_cli(&args, source);
        assert!(
            out.status.success(),
            "CLI render {:?} failed: {}",
            extra_args,
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse render --json");
        let warnings = json["warnings"]
            .as_array()
            .expect("warnings array")
            .iter()
            .map(|w| w.as_str().expect("string warning").to_owned())
            .collect();
        let rendered = std::fs::read_to_string(output_file.path()).expect("read rendered file");
        (rendered, warnings)
    };

    // 1. SVG remains warning-free (GH #18 regression).
    let (_svg, svg_warnings) = run(&["--format", "svg"]);
    assert!(
        svg_warnings.is_empty(),
        "SVG must not warn: {svg_warnings:?}"
    );

    // 2. Color-capable terminal applies styles, drops the blanket no-colour note, and warns ONLY
    // about unsupported `opacity:0.5`.
    let (truecolor_out, tc_warnings) = run(&["--format", "term", "--term-color", "truecolor"]);
    assert!(
        truecolor_out.contains("\x1b["),
        "truecolor terminal render must contain ANSI SGR escapes"
    );
    assert!(
        !tc_warnings
            .iter()
            .any(|w| w.contains("terminal output has no colour channel")),
        "color-capable terminal render must not emit blanket no-colour warning: {tc_warnings:?}"
    );
    assert!(
        tc_warnings.iter().any(|w| w.contains("opacity")),
        "color-capable terminal render must report unsupported opacity property: {tc_warnings:?}"
    );

    // 3. Default term and ASCII remain ESC-free and retain the plain-text style note.
    let (plain_term, plain_warnings) = run(&["--format", "term"]);
    assert!(
        !plain_term.as_bytes().contains(&0x1b),
        "default --format term file output must contain zero ESC bytes"
    );
    assert!(
        plain_warnings
            .iter()
            .any(|w| w.contains("terminal output has no colour channel")),
        "default color-disabled term render must retain no-colour warning: {plain_warnings:?}"
    );

    let (ascii_out, ascii_warnings) = run(&["--format", "ascii", "--term-color", "truecolor"]);
    assert!(
        !ascii_out.as_bytes().contains(&0x1b),
        "ASCII output must never contain ESC bytes even when --term-color is supplied"
    );
    assert!(ascii_out.is_ascii());
    assert!(
        ascii_warnings
            .iter()
            .any(|w| w.contains("terminal output has no colour channel")),
        "ASCII render must retain no-colour warning: {ascii_warnings:?}"
    );
}
