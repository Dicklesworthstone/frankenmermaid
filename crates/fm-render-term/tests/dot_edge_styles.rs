//! Imported DOT edge visibility and combined strokes survive terminal rendering.

use fm_core::{ArrowType, MermaidRenderMode};
use fm_render_term::{TermRenderConfig, render_term_with_layout_and_config};

#[test]
fn dot_invisible_edges_keep_layout_but_hide_strokes_markers_and_captions_in_every_mode() {
    let ir = fm_parser::parse(
        "digraph G { rankdir=LR; Alpha -> Bravo [style=\"bold,invis\", label=HiddenCaption, minlen=3]; \
         Bravo -> Charlie [label=Shown]; }"
    ).ir;
    assert_eq!(ir.edges.len(), 2);
    assert_eq!(ir.graph.edges.len(), 2);
    let layout = fm_layout::layout_diagram(&ir);
    assert!(layout.edges.iter().any(|edge| edge.edge_index == 0));
    let mut without_hidden_path = layout.clone();
    without_hidden_path
        .edges
        .retain(|edge| edge.edge_index != 0);
    let mut visible = ir.clone();
    visible.edges[0].arrow = ArrowType::Arrow;
    for mode in [
        MermaidRenderMode::CellOnly,
        MermaidRenderMode::Braille,
        MermaidRenderMode::Block,
        MermaidRenderMode::HalfBlock,
    ] {
        let config = TermRenderConfig {
            render_mode: mode,
            max_width: 220,
            max_height: 80,
            ..TermRenderConfig::rich()
        };
        let render = |diagram, geometry| {
            render_term_with_layout_and_config(diagram, geometry, &config, 220, 80).output
        };
        let hidden = render(&ir, &layout);
        assert!(hidden.contains("Alpha") && hidden.contains("Bravo") && hidden.contains("Charlie"));
        assert!(hidden.contains("Shown"), "{mode:?}: {hidden}");
        assert!(!hidden.contains("HiddenCaption"), "{mode:?}: {hidden}");
        assert_eq!(
            hidden,
            render(&ir, &without_hidden_path),
            "{mode:?}: hidden path still paints"
        );
        let control = render(&visible, &layout);
        assert!(
            control.contains("HiddenCaption"),
            "{mode:?}: visible control caption missing"
        );
        assert_ne!(
            hidden, control,
            "{mode:?}: visible control edge did not paint"
        );
    }
}

#[test]
fn dot_combined_weight_and_dashes_stay_distinct_and_strict_reset_returns_to_plain() {
    let parse = |style: &str| {
        fm_parser::parse(&format!(
            "graph G {{ rankdir=LR; ranksep=2; Alpha -- Bravo [style=\"{style}\"]; }}"
        ))
        .ir
    };
    let plain = parse("solid");
    let dashed = parse("dashed");
    let bold = parse("bold");
    let combined = parse("bold,dashed");
    let reordered = parse("dashed,bold");
    let reset = fm_parser::parse(
        "strict graph G { rankdir=LR; ranksep=2; Alpha -- Bravo [style=\"bold,dotted\"]; \
         Alpha -- Bravo [style=invis]; Alpha -- Bravo [style=\"\"]; }",
    )
    .ir;
    let layout = fm_layout::layout_diagram(&plain);
    for mode in [
        MermaidRenderMode::CellOnly,
        MermaidRenderMode::Braille,
        MermaidRenderMode::Block,
        MermaidRenderMode::HalfBlock,
    ] {
        let config = TermRenderConfig {
            render_mode: mode,
            max_width: 200,
            max_height: 80,
            ..TermRenderConfig::rich()
        };
        let render = |ir| render_term_with_layout_and_config(ir, &layout, &config, 200, 80).output;
        let output = render(&combined);
        assert!(output.contains("Alpha") && output.contains("Bravo"));
        assert_ne!(
            output,
            render(&plain),
            "{mode:?}: weight and dashes were lost"
        );
        assert_ne!(output, render(&dashed), "{mode:?}: bold weight was lost");
        assert_ne!(output, render(&bold), "{mode:?}: dash pattern was lost");
        assert_eq!(
            output,
            render(&reordered),
            "{mode:?}: token order changed independent styles"
        );
        assert_eq!(
            render(&reset),
            render(&plain),
            "{mode:?}: reset left stale weight or dashes"
        );
    }
}
