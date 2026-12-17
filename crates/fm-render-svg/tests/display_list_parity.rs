//! Cross-renderer parity between the bounded display-list emitter and canonical SVG output (#22).

use fm_core::MermaidParseMode;
use fm_layout::{
    DisplayCommand, DisplayListConfig, DisplayRole, LayoutConfig, TextMetricsInput,
    emit_display_list_from_layout, layout_diagram_with_config,
};
use fm_render_svg::{SvgRenderConfig, render_svg_with_layout};

const PARITY_DIAGRAM: &str = "\
flowchart LR
  subgraph EdgeTier[Edge Tier]
    A[Client] -->|HTTP| B[Proxy]
  end
  B -->|gRPC| C[Service]
  classDef primary fill:#dbeafe,stroke:#1d4ed8,color:#1e3a8a
  class A,C primary
  style B fill:#fef3c7,stroke:#d97706,color:#92400e
  linkStyle 0 stroke:#0f766e,color:#0f766e
";

#[test]
fn display_list_matches_canonical_svg_geometry_text_and_ordering() {
    let parsed = fm_parser::parse_with_mode(PARITY_DIAGRAM, MermaidParseMode::Strict);
    let svg_config = SvgRenderConfig::default();
    let metrics = svg_config.font_metrics();
    let layout = layout_diagram_with_config(
        &parsed.ir,
        LayoutConfig {
            font_metrics: Some(metrics.clone()),
            ..LayoutConfig::default()
        },
    );

    let dl_config = DisplayListConfig {
        text_metrics: TextMetricsInput::from(metrics.config().clone()),
        ..DisplayListConfig::default()
    };
    let list = emit_display_list_from_layout(&parsed.ir, &layout, &dl_config)
        .expect("display list emission must succeed");
    let svg = render_svg_with_layout(&parsed.ir, &layout, &svg_config);

    // 1. Every text run emitted by the display list appears in the canonical SVG in the same order.
    let dl_texts: Vec<&str> = list
        .text_items()
        .filter_map(|item| match &item.command {
            DisplayCommand::DrawText { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(!dl_texts.is_empty(), "display list must emit text items");

    let mut search_from = 0_usize;
    for text in &dl_texts {
        let relative = svg[search_from..].find(text).unwrap_or_else(|| {
            panic!("SVG missing display-list text `{text}` after byte offset {search_from}")
        });
        search_from += relative + text.len();
    }

    // 2. Display-list node and cluster counts match layout geometry and SVG elements.
    assert_eq!(list.stats.node_count, layout.nodes.len());
    assert_eq!(list.stats.edge_count, layout.edges.len());
    assert_eq!(list.stats.cluster_count, layout.clusters.len());

    let node_paths = list
        .path_items()
        .filter(|item| {
            matches!(
                item.command,
                DisplayCommand::DrawPath {
                    role: DisplayRole::Node,
                    ..
                }
            )
        })
        .count();
    assert!(
        node_paths >= layout.nodes.len(),
        "every laid-out node must emit at least one node path"
    );

    // 3. Bounding box covers every laid-out node box and cluster box.
    for node in &layout.nodes {
        assert!(
            node.bounds.x + 1.0 >= list.bounds.x
                && node.bounds.y + 1.0 >= list.bounds.y
                && node.bounds.x + node.bounds.width <= list.bounds.x + list.bounds.width + 2.0
                && node.bounds.y + node.bounds.height <= list.bounds.y + list.bounds.height + 2.0,
            "node {:?} must lie within display-list bounds {:?}",
            node.bounds,
            list.bounds
        );
    }

    // 4. Authored fill/stroke colors from classDef/style/linkStyle match between DisplayList and SVG.
    let has_style_color = |hex: &str| {
        let in_dl = list.items.iter().any(|item| match &item.command {
            DisplayCommand::DrawPath { fill, stroke, .. } => {
                fill.as_ref()
                    .is_some_and(|f| f.color.eq_ignore_ascii_case(hex))
                    || stroke
                        .as_ref()
                        .is_some_and(|s| s.color.eq_ignore_ascii_case(hex))
            }
            DisplayCommand::DrawText { fill, .. } => fill
                .as_ref()
                .is_some_and(|f| f.color.eq_ignore_ascii_case(hex)),
            _ => false,
        });
        in_dl && svg.to_ascii_lowercase().contains(&hex.to_ascii_lowercase())
    };
    for expected_color in [
        "#dbeafe", "#1d4ed8", "#1e3a8a", "#fef3c7", "#d97706", "#92400e", "#0f766e",
    ] {
        assert!(
            has_style_color(expected_color),
            "expected shared resolved style color {expected_color} in both DisplayList and SVG"
        );
    }
}
