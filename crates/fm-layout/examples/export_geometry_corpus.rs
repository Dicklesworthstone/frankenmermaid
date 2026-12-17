//! Export the versioned canonical geometry corpus JSON (#23).
//!
//! Drives the real canonical parser and layout ONCE per case under pinned metrics
//! and budgets, producing a parser-independent JSON fixture consumable by fallback
//! renderers such as `franken_markdown`.
//!
//! Run:
//!   cargo run --locked -p fm-layout --example export_geometry_corpus

use fm_core::MermaidParseMode;
use fm_layout::{
    CoordinateSystem, CorpusExpectedOutcome, DisplayListConfig, GEOMETRY_CORPUS_SCHEMA_VERSION,
    GeometryCorpus, GeometryCorpusCase, LayoutConfig, TextMetricsInput,
    canonical_corpus_definitions, emit_display_list, emit_display_list_from_layout,
    extract_normalized_geometry, layout_diagram_with_config, pinned_corpus_budget,
    verify_rejection,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pinned_metrics = TextMetricsInput::default();
    let pinned_budget = pinned_corpus_budget();
    let font_metrics = pinned_metrics.to_font_metrics();

    let mut cases = Vec::new();
    for def in canonical_corpus_definitions() {
        let parsed = fm_parser::parse_with_mode(&def.source, MermaidParseMode::Strict);
        let budget = def.budget_override.unwrap_or(pinned_budget);
        let dl_config = DisplayListConfig {
            text_metrics: pinned_metrics.clone(),
            budget,
            ..DisplayListConfig::default()
        };

        let expected = if let Some(expected_rejection) = def.expected_rejection {
            let observed = emit_display_list(&parsed.ir, &dl_config);
            verify_rejection(def.id, &expected_rejection, observed.as_ref())?;
            CorpusExpectedOutcome::Rejected {
                rejection: expected_rejection,
            }
        } else {
            // Drive real canonical layout ONCE per case with pinned metrics.
            let layout = layout_diagram_with_config(
                &parsed.ir,
                LayoutConfig {
                    font_metrics: Some(font_metrics.clone()),
                    ..LayoutConfig::default()
                },
            );
            let list = emit_display_list_from_layout(&parsed.ir, &layout, &dl_config)?;
            let geometry = extract_normalized_geometry(&parsed.ir, &layout, &list);
            CorpusExpectedOutcome::Valid { geometry }
        };

        cases.push(GeometryCorpusCase {
            id: def.id.to_owned(),
            title: def.title.to_owned(),
            category: def.category,
            language: def.language.to_owned(),
            source: def.source,
            budget_override: def.budget_override,
            expected,
        });
    }

    let corpus = GeometryCorpus {
        schema_version: GEOMETRY_CORPUS_SCHEMA_VERSION,
        coordinate_system: CoordinateSystem::logical_px_top_left(),
        pinned_metrics,
        pinned_budget,
        cases,
    };

    println!("{}", serde_json::to_string_pretty(&corpus)?);
    Ok(())
}
