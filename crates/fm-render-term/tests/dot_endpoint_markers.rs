//! Authored DOT endpoints retain their directions and shapes across terminal fidelity modes.

use fm_core::{MermaidRenderMode, MermaidTier};
use fm_layout::layout_diagram;
use fm_render_term::{TermRenderConfig, render_diagram_with_layout_and_config};

#[test]
fn terminal_dot_endpoints_keep_authored_direction_and_shapes_in_every_fidelity() {
    for (direction, backward, forward) in [
        ("LR", '◀', '▶'),
        ("RL", '▶', '◀'),
        ("TB", '▲', '▼'),
        ("BT", '▼', '▲'),
    ] {
        for attributes in [
            "dir=none",
            "dir=back",
            "dir=both",
            "dir=both,arrowtail=diamond,arrowhead=dot",
        ] {
            let source =
                format!("digraph G {{ rankdir={direction}; Alpha -> Bravo [{attributes}]; }}");
            let parsed = fm_parser::parse(&source);
            assert!(
                parsed.warnings.is_empty(),
                "{source}: {:?}",
                parsed.warnings
            );
            let ir = parsed.ir;
            let layout = layout_diagram(&ir);
            let mut feedback = layout.clone();
            feedback.edges[0].reversed = true;
            for (tier, mode) in [
                (MermaidTier::Compact, MermaidRenderMode::CellOnly),
                (MermaidTier::Normal, MermaidRenderMode::CellOnly),
                (MermaidTier::Rich, MermaidRenderMode::Braille),
                (MermaidTier::Rich, MermaidRenderMode::Block),
                (MermaidTier::Rich, MermaidRenderMode::HalfBlock),
            ] {
                let config = TermRenderConfig {
                    tier,
                    render_mode: mode,
                    show_labels: false,
                    ..TermRenderConfig::rich()
                };
                let output =
                    render_diagram_with_layout_and_config(&ir, &layout, &config, 160, 60).output;
                let arrows: Vec<_> = output
                    .chars()
                    .filter(|ch| matches!(ch, '▶' | '◀' | '▼' | '▲'))
                    .collect();
                match attributes {
                    "dir=none" => assert!(arrows.is_empty(), "{source}: {output}"),
                    "dir=back" => assert_eq!(arrows, [backward], "{source}: {output}"),
                    "dir=both" => {
                        assert_eq!(arrows.len(), 2, "{source}: {output}");
                        assert!(arrows.contains(&backward) && arrows.contains(&forward));
                    }
                    _ => {
                        assert!(arrows.is_empty(), "{source}: {output}");
                        assert_eq!(output.matches('◆').count(), 1, "{source}: {output}");
                        assert_eq!(output.matches('●').count(), 1, "{source}: {output}");
                    }
                }
                assert_eq!(
                    output,
                    render_diagram_with_layout_and_config(&ir, &feedback, &config, 160, 60,).output,
                    "{source}/{tier:?}/{mode:?}: feedback changed the authored endpoints"
                );
            }
        }
    }
}
