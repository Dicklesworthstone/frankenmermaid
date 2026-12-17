//! Standalone, renderer-independent Mermaid display-list consumer example.
//!
//! Demonstrates consuming `fm_layout::emit_display_list` without linking
//! `fm-render-svg`, `fm-render-term`, `fm-render-canvas`, or any FrankenTUI crate.
//!
//! Run:
//!   cargo run --locked -p fm-layout --example display_list_consumer
//!   cargo run --locked -p fm-layout --example display_list_consumer -- --failing-control

use std::fmt::Write as _;
use std::process::ExitCode;

use fm_core::MermaidParseMode;
use fm_layout::{
    DisplayClip, DisplayCommand, DisplayList, DisplayListBudget, DisplayListConfig,
    DisplayListError, DisplayPathCmd, DisplayTextAlign, TextMetricsInput, emit_display_list,
};

const FIXTURE_SOURCE: &str = "\
flowchart LR
  subgraph Pipeline
    A[Ingest] -->|parse| B[Layout]
    B -->|emit| C[DisplayList]
  end
  classDef accent fill:#fde68a,stroke:#b45309,color:#1f2937
  class B accent
";

/// Minimal pure-consumer renderer that projects a [`DisplayList`] to standalone SVG
/// using ONLY the public `fm-layout` display-list API.
fn render_display_list_to_minimal_svg(list: &DisplayList) -> String {
    let mut svg = String::new();
    let _ = writeln!(
        svg,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{:.2} {:.2} {:.2} {:.2}\">",
        list.bounds.x, list.bounds.y, list.bounds.width, list.bounds.height
    );
    let mut clip_id = 0_usize;
    let mut active_clips = Vec::new();
    for item in &list.items {
        match &item.command {
            DisplayCommand::PushGroup { id, role, .. } => {
                let id_attr = id
                    .as_deref()
                    .map(|value| format!(" id=\"{}\"", escape_xml(value)))
                    .unwrap_or_default();
                let _ = writeln!(
                    svg,
                    "<g data-order=\"{}\" data-role=\"{role:?}\"{id_attr}>",
                    item.order
                );
            }
            DisplayCommand::PopGroup => {
                svg.push_str("</g>\n");
            }
            DisplayCommand::PushClip { clip } => {
                clip_id += 1;
                let name = format!("clip-{clip_id}");
                active_clips.push(name.clone());
                match clip {
                    DisplayClip::Rect { rect } => {
                        let _ = writeln!(
                            svg,
                            "<clipPath id=\"{name}\"><rect x=\"{:.2}\" y=\"{:.2}\" width=\"{:.2}\" height=\"{:.2}\"/></clipPath><g clip-path=\"url(#{name})\">",
                            rect.x, rect.y, rect.width, rect.height
                        );
                    }
                    DisplayClip::Path { commands } => {
                        let d = format_path(commands);
                        let _ = writeln!(
                            svg,
                            "<clipPath id=\"{name}\"><path d=\"{d}\"/></clipPath><g clip-path=\"url(#{name})\">"
                        );
                    }
                }
            }
            DisplayCommand::PopClip => {
                let _ = active_clips.pop();
                svg.push_str("</g>\n");
            }
            DisplayCommand::DrawPath {
                commands,
                fill,
                stroke,
                ..
            } => {
                let d = format_path(commands);
                let fill_str = fill.as_ref().map_or("none", |f| f.color.as_str());
                let stroke_str = stroke.as_ref().map_or("none", |s| s.color.as_str());
                let stroke_w = stroke.as_ref().map_or(0.0, |s| s.width);
                let _ = writeln!(
                    svg,
                    "<path data-order=\"{}\" d=\"{d}\" fill=\"{}\" stroke=\"{}\" stroke-width=\"{:.2}\"/>",
                    item.order,
                    escape_xml(fill_str),
                    escape_xml(stroke_str),
                    stroke_w
                );
            }
            DisplayCommand::DrawText {
                text,
                x,
                y,
                font_size,
                align,
                fill,
                ..
            } => {
                let anchor = match align {
                    DisplayTextAlign::Start => "start",
                    DisplayTextAlign::Middle => "middle",
                    DisplayTextAlign::End => "end",
                };
                let fill_str = fill.as_ref().map_or("#000000", |f| f.color.as_str());
                let _ = writeln!(
                    svg,
                    "<text data-order=\"{}\" x=\"{:.2}\" y=\"{:.2}\" font-size=\"{:.2}\" text-anchor=\"{anchor}\" fill=\"{}\">{}</text>",
                    item.order,
                    x,
                    y,
                    font_size,
                    escape_xml(fill_str),
                    escape_xml(text)
                );
            }
        }
    }
    svg.push_str("</svg>\n");
    svg
}

fn format_path(commands: &[DisplayPathCmd]) -> String {
    let mut out = String::new();
    for cmd in commands {
        if !out.is_empty() {
            out.push(' ');
        }
        match *cmd {
            DisplayPathCmd::MoveTo { x, y } => {
                let _ = write!(out, "M{x:.2} {y:.2}");
            }
            DisplayPathCmd::LineTo { x, y } => {
                let _ = write!(out, "L{x:.2} {y:.2}");
            }
            DisplayPathCmd::CubicTo {
                c1x,
                c1y,
                c2x,
                c2y,
                x,
                y,
            } => {
                let _ = write!(out, "C{c1x:.2} {c1y:.2} {c2x:.2} {c2y:.2} {x:.2} {y:.2}");
            }
            DisplayPathCmd::QuadTo { cx, cy, x, y } => {
                let _ = write!(out, "Q{cx:.2} {cy:.2} {x:.2} {y:.2}");
            }
            DisplayPathCmd::Close => out.push('Z'),
        }
    }
    out
}

fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn main() -> ExitCode {
    let failing_control = std::env::args().any(|arg| arg == "--failing-control");
    let parsed = fm_parser::parse_with_mode(FIXTURE_SOURCE, MermaidParseMode::Strict);

    let config = DisplayListConfig::default();
    let first = match emit_display_list(&parsed.ir, &config) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("unexpected emission error: {err}");
            return ExitCode::FAILURE;
        }
    };
    let second = match emit_display_list(&parsed.ir, &config) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("unexpected second emission error: {err}");
            return ExitCode::FAILURE;
        }
    };

    if first != second || first.digest_fnv1a64() != second.digest_fnv1a64() {
        eprintln!("determinism check failed");
        return ExitCode::FAILURE;
    }

    let alt_config = DisplayListConfig {
        text_metrics: TextMetricsInput::monospace(22.0, 1.4),
        ..DisplayListConfig::default()
    };
    let alt = match emit_display_list(&parsed.ir, &alt_config) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("unexpected alternate-metrics error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let tight_config = DisplayListConfig {
        budget: DisplayListBudget {
            max_commands: 4,
            ..DisplayListBudget::default()
        },
        ..DisplayListConfig::default()
    };
    let budget_rejected = matches!(
        emit_display_list(&parsed.ir, &tight_config),
        Err(DisplayListError::BudgetExceeded { .. })
    );
    if !budget_rejected {
        eprintln!("expected BudgetExceeded under tight max_commands");
        return ExitCode::FAILURE;
    }

    let svg = render_display_list_to_minimal_svg(&first);
    let expected_texts = [
        "Pipeline",
        "Ingest",
        "Layout",
        "DisplayList",
        "parse",
        "emit",
    ];
    for expected in expected_texts {
        if !svg.contains(expected) {
            eprintln!("consumer SVG missing expected text: {expected}");
            return ExitCode::FAILURE;
        }
    }

    let summary = serde_json::json!({
        "schema_version": first.schema_version,
        "digest_run1": first.digest_fnv1a64(),
        "digest_run2": second.digest_fnv1a64(),
        "deterministic": first == second,
        "alt_metrics_digest": alt.digest_fnv1a64(),
        "alt_metrics_changed_bounds": alt.bounds != first.bounds,
        "tight_budget_rejected_atomically": budget_rejected,
        "stats": first.stats,
        "consumer_svg_bytes": svg.len(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).expect("serialize consumer report")
    );

    if failing_control {
        // Negative control: demand a bogus label that is NOT in the diagram and prove
        // the consumer verification detects the divergence and exits non-zero.
        let missing_label = "__INTENTIONALLY_ABSENT_CONTROL_LABEL__";
        if !svg.contains(missing_label) {
            eprintln!(
                "failing-control detected expected divergence: consumer SVG does not contain `{missing_label}`"
            );
            return ExitCode::FAILURE;
        }
    }

    ExitCode::SUCCESS
}
