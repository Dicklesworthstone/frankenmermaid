//! Imported DOT node visibility and border semantics survive terminal fidelity choices.

use fm_core::{MermaidGlyphMode, MermaidLinkMode, MermaidRenderMode};
use fm_render_term::{TermRenderConfig, render_term_with_layout_and_config};

#[test]
fn invisible_nodes_keep_routing_anchors_without_captions_icons_or_link_footnotes() {
    let mut ir = fm_parser::parse(
        r#"digraph {
            rankdir=LR;
            Shown [label="Visible"];
            Hidden [label="SecretCaption", style=invis];
            Shown -> Hidden [label="Connection"];
        }"#,
    ).ir;
    let hidden = ir.nodes.iter().position(|node| node.id == "Hidden").unwrap();
    ir.nodes[hidden].interaction_mut().icon = Some(String::from("fa:fa-server"));
    ir.nodes[hidden].interaction_mut().href = Some(String::from("https://example.com/secret"));
    let layout = fm_layout::layout_diagram(&ir);
    assert_eq!(ir.graph.edges.len(), 1);
    assert_eq!(layout.nodes.len(), 2);
    assert_eq!(layout.edges.len(), 1);
    let mut visible = ir.clone();
    visible.nodes[hidden].hidden = false;
    for mode in [
        MermaidRenderMode::CellOnly,
        MermaidRenderMode::Braille,
        MermaidRenderMode::Block,
        MermaidRenderMode::HalfBlock,
    ] {
        let config = TermRenderConfig {
            render_mode: mode,
            link_mode: MermaidLinkMode::Footnote,
            max_width: 220,
            max_height: 80,
            ..TermRenderConfig::rich()
        };
        let rendered = render_term_with_layout_and_config(&ir, &layout, &config, 220, 80);
        assert_eq!(rendered.node_count, 2);
        assert_eq!(rendered.edge_count, 1);
        assert!(rendered.output.contains("Visible"), "{mode:?}: {}", rendered.output);
        assert!(rendered.output.contains("Connection"), "{mode:?}: {}", rendered.output);
        for omitted in ["SecretCaption", "server", "https://example.com/secret"] {
            assert!(!rendered.output.contains(omitted), "{mode:?}: {}", rendered.output);
        }
        let control = render_term_with_layout_and_config(&visible, &layout, &config, 220, 80);
        assert!(control.output.contains("SecretCaption"), "{mode:?}: {}", control.output);
        assert!(control.output.contains("https://example.com/secret"));
        assert_ne!(rendered.output, control.output, "{mode:?}");
    }
}

#[test]
fn node_border_weight_and_dashes_combine_in_cells_and_subcells_without_stale_resets() {
    let parse = |style: &str| {
        fm_parser::parse(&format!(
            "digraph {{ A [label=\"BorderExample\", shape=box, style=\"{style}\"]; }}"
        )).ir
    };
    let plain = parse("solid");
    let dashed = parse("dashed");
    let bold = parse("bold");
    let combined = parse("bold,dashed");
    let reordered = parse("dashed,bold");
    let reset = fm_parser::parse(
        r#"digraph {
            A [label="BorderExample", shape=box, style="bold,dashed,invis"];
            A [style=""];
        }"#,
    ).ir;
    let layout = fm_layout::layout_diagram(&plain);
    for (mode, glyph_mode) in [
        (MermaidRenderMode::CellOnly, MermaidGlyphMode::Unicode),
        (MermaidRenderMode::CellOnly, MermaidGlyphMode::Ascii),
        (MermaidRenderMode::Braille, MermaidGlyphMode::Unicode),
        (MermaidRenderMode::Block, MermaidGlyphMode::Unicode),
        (MermaidRenderMode::HalfBlock, MermaidGlyphMode::Unicode),
    ] {
        let config = TermRenderConfig {
            render_mode: mode,
            glyph_mode,
            max_width: 160,
            max_height: 60,
            ..TermRenderConfig::rich()
        };
        let render = |ir| render_term_with_layout_and_config(ir, &layout, &config, 160, 60).output;
        let output = render(&combined);
        assert!(output.contains("BorderExample"), "{mode:?}: {output}");
        assert_ne!(output, render(&plain), "{mode:?}: border styles were lost");
        assert_ne!(output, render(&dashed), "{mode:?}: bold weight was lost");
        assert_ne!(output, render(&bold), "{mode:?}: dashes were lost");
        assert_eq!(output, render(&reordered), "{mode:?}: token order changed independent styles");
        assert_eq!(render(&reset), render(&plain), "{mode:?}: reset retained obsolete style");
    }
}
