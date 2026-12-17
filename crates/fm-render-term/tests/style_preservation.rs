//! Acceptance tests for preserving classDef/style/linkStyle in color-capable terminal cells (#24).

use fm_core::{MermaidGlyphMode, MermaidRenderMode, MermaidTier};
use fm_render_term::{
    TermCell, TermCellGrid, TermCellStyle, TermColor, TermColorMode, TermRect, TermRenderConfig,
    TermRgb, TermStyleDiagnosticKind, TermStyleSource, render_term_with_config, strip_ansi_escapes,
};

const ALL_THREE_DIRECTIVES: &str = "\
flowchart LR
  classDef shared fill:#ff9900,stroke:#112233,color:#ffffff,font-weight:bold
  A[Alpha]:::shared -->|route| B[Beta]:::shared
  style B fill:#00aa88,stroke:#224466,color:#101010,font-style:italic
  linkStyle 0 stroke:#cc2244,color:#445566
";

#[test]
fn all_three_directives_and_class_override_reach_borders_fills_labels_and_edges() {
    let parsed = fm_parser::parse(ALL_THREE_DIRECTIVES);
    assert!(parsed.ir.nodes.len() >= 2);
    assert_eq!(parsed.ir.edges.len(), 1);

    for (label, render_mode, tier) in [
        (
            "cell-only",
            MermaidRenderMode::CellOnly,
            MermaidTier::Normal,
        ),
        ("braille", MermaidRenderMode::Braille, MermaidTier::Rich),
    ] {
        let config = TermRenderConfig {
            tier,
            render_mode,
            color_mode: TermColorMode::TrueColor,
            max_width: 120,
            max_height: 32,
            ..TermRenderConfig::default()
        };
        let result = render_term_with_config(&parsed.ir, &config, 100, 28);
        assert!(
            result.output.contains("\x1b["),
            "{label}: TrueColor output must include ANSI SGR sequences"
        );
        assert!(
            result.style_diagnostics.is_empty(),
            "{label}: all declared properties are representable, expected zero diagnostics: {:?}",
            result.style_diagnostics
        );

        let all_runs: Vec<_> = result.styled_rows.iter().flatten().collect();

        // Node 0 (Alpha): inherits classDef `shared`.
        let alpha_label = all_runs
            .iter()
            .find(|run| run.text.contains("Alpha"))
            .unwrap_or_else(|| panic!("{label}: missing Alpha label run"));
        assert_eq!(
            alpha_label.style.fg,
            Some(TermColor::Rgb(TermRgb::new(0xff, 0xff, 0xff))),
            "{label}: Alpha label color must match classDef color:#ffffff"
        );
        assert_eq!(
            alpha_label.style.bg,
            Some(TermColor::Rgb(TermRgb::new(0xff, 0x99, 0x00))),
            "{label}: Alpha label background must match classDef fill:#ff9900"
        );
        assert!(
            alpha_label.style.bold,
            "{label}: Alpha label must inherit classDef font-weight:bold"
        );
        assert!(
            !alpha_label.style.italic,
            "{label}: Alpha label must not be italic"
        );

        let alpha_border = all_runs.iter().any(|run| {
            run.style.source == TermStyleSource::NodeBorder { node_index: 0 }
                && run.style.fg == Some(TermColor::Rgb(TermRgb::new(0x11, 0x22, 0x33)))
        });
        assert!(
            alpha_border,
            "{label}: Alpha border cells must receive classDef stroke:#112233"
        );

        // Node 1 (Beta): explicit `style B` overrides classDef fill/stroke/color and adds italic,
        // while still inheriting classDef `font-weight:bold`!
        let beta_label = all_runs
            .iter()
            .find(|run| run.text.contains("Beta"))
            .unwrap_or_else(|| panic!("{label}: missing Beta label run"));
        assert_eq!(
            beta_label.style.fg,
            Some(TermColor::Rgb(TermRgb::new(0x10, 0x10, 0x10))),
            "{label}: Beta label color must be overridden by style B color:#101010"
        );
        assert_eq!(
            beta_label.style.bg,
            Some(TermColor::Rgb(TermRgb::new(0x00, 0xaa, 0x88))),
            "{label}: Beta fill must be overridden by style B fill:#00aa88"
        );
        assert!(
            beta_label.style.bold,
            "{label}: Beta must inherit non-overridden font-weight:bold from classDef"
        );
        assert!(
            beta_label.style.italic,
            "{label}: Beta must apply font-style:italic from explicit style directive"
        );

        let beta_border = all_runs.iter().any(|run| {
            run.style.source == TermStyleSource::NodeBorder { node_index: 1 }
                && run.style.fg == Some(TermColor::Rgb(TermRgb::new(0x22, 0x44, 0x66)))
        });
        assert!(
            beta_border,
            "{label}: Beta border cells must receive overridden stroke:#224466"
        );

        // Edge 0: `linkStyle 0 stroke:#cc2244,color:#445566`.
        let edge_segment = all_runs.iter().any(|run| {
            run.style.source == TermStyleSource::EdgeStroke { edge_index: 0 }
                && run.style.fg == Some(TermColor::Rgb(TermRgb::new(0xcc, 0x22, 0x44)))
        });
        assert!(
            edge_segment,
            "{label}: edge 0 segments must receive linkStyle stroke:#cc2244"
        );
        let edge_label = all_runs
            .iter()
            .find(|run| run.text.contains("route"))
            .unwrap_or_else(|| panic!("{label}: missing edge label `route`"));
        assert_eq!(
            edge_label.style.fg,
            Some(TermColor::Rgb(TermRgb::new(0x44, 0x55, 0x66))),
            "{label}: edge label must receive linkStyle color:#445566"
        );
    }
}

#[test]
fn full_color_restricted_palette_and_disabled_preserve_geometry_labels_and_diagnostics() {
    let source = "\
flowchart LR
  classDef fancy fill:#ff5500,stroke:#0044aa,color:#ffffff,opacity:0.5,rx:8px
  A[Start]:::fancy -->|go| B[Finish]
  style B fill:#008844,stroke:#222222,font-family:serif
  linkStyle 0 stroke:#aa00cc,color:#333333
";
    let parsed = fm_parser::parse(source);

    let render_with = |color_mode, glyph_mode| {
        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            glyph_mode,
            color_mode,
            max_width: 100,
            max_height: 24,
            ..TermRenderConfig::default()
        };
        render_term_with_config(&parsed.ir, &config, 90, 20)
    };

    let disabled = render_with(TermColorMode::Disabled, MermaidGlyphMode::Unicode);
    let ascii = render_with(TermColorMode::TrueColor, MermaidGlyphMode::Ascii);
    let ansi16 = render_with(TermColorMode::Ansi16, MermaidGlyphMode::Unicode);
    let ansi256 = render_with(TermColorMode::Ansi256, MermaidGlyphMode::Unicode);
    let truecolor = render_with(TermColorMode::TrueColor, MermaidGlyphMode::Unicode);

    // Plain-text and ASCII outputs must NEVER emit ESC bytes (0x1B).
    assert!(
        !disabled.output.as_bytes().contains(&0x1b),
        "disabled color mode must contain zero ESC bytes"
    );
    assert!(
        !ascii.output.as_bytes().contains(&0x1b),
        "ASCII mode must contain zero ESC bytes even if color_mode was requested"
    );
    assert!(
        ascii.output.is_ascii(),
        "ASCII mode output must be pure ASCII"
    );

    // Geometry and label content are strictly preserved across TrueColor, Ansi256, Ansi16, Disabled.
    assert_eq!(disabled.width, truecolor.width);
    assert_eq!(disabled.height, truecolor.height);
    assert_eq!(disabled.width, ansi256.width);
    assert_eq!(disabled.height, ansi256.height);
    assert_eq!(disabled.width, ansi16.width);
    assert_eq!(disabled.height, ansi16.height);

    let trim_lines = |s: &str| -> Vec<String> {
        strip_ansi_escapes(s)
            .lines()
            .map(|l| l.trim_end().to_owned())
            .collect()
    };
    assert_eq!(
        trim_lines(&truecolor.output),
        trim_lines(&disabled.output),
        "TrueColor stripped output must match disabled geometry & labels"
    );
    assert_eq!(
        trim_lines(&ansi256.output),
        trim_lines(&disabled.output),
        "Ansi256 stripped output must match disabled geometry & labels"
    );
    assert_eq!(
        trim_lines(&ansi16.output),
        trim_lines(&disabled.output),
        "Ansi16 stripped output must match disabled geometry & labels"
    );

    // Palette-specific color spaces emitted deterministically.
    assert!(
        truecolor.output.contains("\x1b[") && truecolor.output.contains("38;2;"),
        "TrueColor must emit 24-bit RGB SGR codes"
    );
    assert!(
        ansi256.output.contains("38;5;") || ansi256.output.contains("48;5;"),
        "Ansi256 must emit 256-color indexed SGR codes"
    );
    assert!(
        !ansi16.output.contains("38;2;") && !ansi16.output.contains("38;5;"),
        "Ansi16 must never emit TrueColor or 256-color sequences"
    );
    assert!(
        ansi16.styled_rows.iter().flatten().any(|run| matches!(
            run.style.fg,
            Some(TermColor::Ansi16 { .. })
        ) || matches!(
            run.style.bg,
            Some(TermColor::Ansi16 { .. })
        )),
        "Ansi16 cells must carry quantized Ansi16 colors"
    );

    // Determinism across repeated runs.
    let ansi256_repeat = render_with(TermColorMode::Ansi256, MermaidGlyphMode::Unicode);
    assert_eq!(ansi256.output, ansi256_repeat.output);
    assert_eq!(ansi256.cells, ansi256_repeat.cells);

    // Targeted diagnostics for unsupported properties on color-capable targets.
    for diag_name in ["opacity", "rx", "font-family"] {
        assert!(
            truecolor.style_diagnostics.iter().any(|d| {
                d.property == diag_name && d.kind == TermStyleDiagnosticKind::UnsupportedProperty
            }),
            "expected targeted UnsupportedProperty diagnostic for `{diag_name}`: {:?}",
            truecolor.style_diagnostics
        );
    }
    assert!(
        !truecolor
            .style_diagnostics
            .iter()
            .any(|d| matches!(d.property.as_str(), "fill" | "stroke" | "color")),
        "representable color properties must not emit diagnostics when color is enabled: {:?}",
        truecolor.style_diagnostics
    );
    assert!(
        disabled
            .style_diagnostics
            .iter()
            .any(|d| d.kind == TermStyleDiagnosticKind::ColorDisabled),
        "disabled mode must report ColorDisabled diagnostics for dropped colors"
    );
}

#[test]
fn narrow_terminal_wide_graphemes_overlapping_links_and_partial_redraw_isolate_styles() {
    // 1. Narrow terminal + wide graphemes (CJK & emoji) + styled node beside unstyled neighbor.
    let wide_source = "\
flowchart LR
  A[東京ノード🚀] --> B[PlainNeighbor]
  style A fill:#ff3300,stroke:#aa0000,color:#ffffff,font-weight:bold
";
    let parsed = fm_parser::parse(wide_source);
    let narrow_config = TermRenderConfig {
        tier: MermaidTier::Normal,
        render_mode: MermaidRenderMode::CellOnly,
        color_mode: TermColorMode::TrueColor,
        max_width: 28,
        max_height: 12,
        ..TermRenderConfig::default()
    };
    let narrow = render_term_with_config(&parsed.ir, &narrow_config, 28, 12);
    assert!(narrow.cells.width <= 28);

    // Every line with SGR sequences must close every active style with `\x1b[0m` before the end
    // of the line (zero unclosed ANSI state that could bleed onto subsequent rows or cells).
    let assert_sgr_closed_per_line = |output: &str| {
        for (idx, line) in output.lines().enumerate() {
            let mut active = false;
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
                    let start = i + 2;
                    let mut end = start;
                    while end < bytes.len() && bytes[end] != b'm' {
                        end += 1;
                    }
                    assert!(
                        end < bytes.len(),
                        "row {idx} has malformed unterminated CSI sequence: {line:?}"
                    );
                    let params = &line[start..end];
                    active = params != "0";
                    i = end + 1;
                } else {
                    i += 1;
                }
            }
            assert!(
                !active,
                "row {idx} leaves an unclosed ANSI style active at EOL: {line:?}"
            );
        }
    };
    assert_sgr_closed_per_line(&narrow.output);

    // Also exercise an ultra-narrow terminal where the styled node itself is clipped at the right edge.
    let ultra_narrow = render_term_with_config(
        &parsed.ir,
        &TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            color_mode: TermColorMode::TrueColor,
            max_width: 14,
            max_height: 8,
            ..TermRenderConfig::default()
        },
        14,
        8,
    );
    assert!(ultra_narrow.cells.width <= 14);
    assert_sgr_closed_per_line(&ultra_narrow.output);

    // Unstyled node B cells must never inherit node A's red fill/stroke.
    for run in narrow.styled_rows.iter().flatten() {
        if run.text.contains("Plain") {
            assert_eq!(
                run.style.bg, None,
                "unstyled neighbor B must not inherit A's fill: {:?}",
                run
            );
            assert_eq!(
                run.style.fg, None,
                "unstyled neighbor B must not inherit A's color: {:?}",
                run
            );
        }
    }

    // Wide grapheme invariants on the cell grid: every display_width==2 cell is followed by a
    // continuation cell inside the same row, and never overflows `width`.
    for row in 0..narrow.cells.height {
        let mut col = 0;
        while col < narrow.cells.width {
            let cell = narrow.cells.cell(col, row).expect("in-bounds cell");
            assert!(
                !cell.continuation,
                "unexpected orphan continuation cell at ({col}, {row})"
            );
            if cell.display_width == 2 {
                assert!(
                    col + 1 < narrow.cells.width,
                    "wide grapheme at ({col}, {row}) overflowed narrow grid width"
                );
                let next = narrow.cells.cell(col + 1, row).expect("continuation cell");
                assert!(next.continuation);
                col += 2;
            } else {
                col += 1;
            }
        }
    }

    // 2. Overlapping links with distinct linkStyle colors: later link wins deterministically
    // without bleeding into unstyled background cells.
    let overlap_source = "\
flowchart LR
  A[Left] --> C[TopRight]
  B[Bottom] --> D[BottomRight]
  A --> D
  B --> C
  linkStyle 0 stroke:#ff0000
  linkStyle 1 stroke:#00aa00
  linkStyle 2 stroke:#0000ff
  linkStyle 3 stroke:#ff00ff
";
    let overlap_parsed = fm_parser::parse(overlap_source);
    let overlap_cfg = TermRenderConfig {
        tier: MermaidTier::Normal,
        render_mode: MermaidRenderMode::CellOnly,
        color_mode: TermColorMode::TrueColor,
        max_width: 80,
        max_height: 24,
        ..TermRenderConfig::default()
    };
    let overlap_run1 = render_term_with_config(&overlap_parsed.ir, &overlap_cfg, 80, 24);
    let overlap_run2 = render_term_with_config(&overlap_parsed.ir, &overlap_cfg, 80, 24);
    assert_eq!(overlap_run1.cells, overlap_run2.cells);
    for row in 0..overlap_run1.cells.height {
        for col in 0..overlap_run1.cells.width {
            let cell = overlap_run1.cells.cell(col, row).expect("cell");
            if cell.text == " " && !cell.continuation {
                assert_eq!(
                    cell.style.fg, None,
                    "blank cell at ({col}, {row}) must not receive leaked edge stroke color"
                );
            }
        }
    }

    // 3. Partial redraw: styled cells & wide graphemes inside dirty rect are cleared cleanly on
    // removal, clipped wide graphemes at the dirty boundary cannot bleed into neighbors, and
    // untouched cells outside the dirty rect remain intact.
    let red_style = TermCellStyle {
        fg: Some(TermColor::Rgb(TermRgb::new(255, 0, 0))),
        bg: Some(TermColor::Rgb(TermRgb::new(64, 0, 0))),
        bold: true,
        italic: false,
        underline: false,
        source: TermStyleSource::NodeLabel { node_index: 0 },
    };
    let blue_style = TermCellStyle {
        fg: Some(TermColor::Rgb(TermRgb::new(0, 128, 255))),
        bg: None,
        bold: false,
        italic: false,
        underline: false,
        source: TermStyleSource::NodeLabel { node_index: 1 },
    };

    let mut frame = TermCellGrid::new(10, 3);
    // Row 1: columns 1..=4 have red styled text (including a 2-col wide char at cols 3..=4),
    // columns 6..=8 have blue styled neighbor text.
    *frame.cell_mut(1, 1).expect("c1") = TermCell {
        text: "A".to_owned(),
        display_width: 1,
        continuation: false,
        style: red_style,
    };
    *frame.cell_mut(2, 1).expect("c2") = TermCell {
        text: "B".to_owned(),
        display_width: 1,
        continuation: false,
        style: red_style,
    };
    *frame.cell_mut(3, 1).expect("c3") = TermCell {
        text: "東".to_owned(),
        display_width: 2,
        continuation: false,
        style: red_style,
    };
    *frame.cell_mut(4, 1).expect("c4") = TermCell {
        text: String::new(),
        display_width: 0,
        continuation: true,
        style: red_style,
    };
    for col in 6..=8 {
        *frame.cell_mut(col, 1).expect("neighbor") = TermCell {
            text: "N".to_owned(),
            display_width: 1,
            continuation: false,
            style: blue_style,
        };
    }

    // Frame 2 removes the red node inside dirty rect x=1..4 (note x1=4 splits the wide char at 3..=4!).
    let next_empty = TermCellGrid::new(10, 3);
    frame.apply_partial_redraw(
        TermRect {
            x: 1,
            y: 1,
            width: 3,
            height: 1,
        },
        &next_empty,
    );

    // All cells in 1..=4 (including the orphaned continuation at col 4!) must be reset with NO surviving red style.
    for col in 1..=4 {
        let cell = frame.cell(col, 1).expect("cleared cell");
        assert_eq!(cell.text, " ");
        assert!(!cell.continuation);
        assert_eq!(
            cell.style,
            TermCellStyle::default(),
            "removed red style survived partial redraw at col {col}"
        );
    }
    // Untouched neighbor at cols 6..=8 must retain its exact blue style.
    for col in 6..=8 {
        let cell = frame.cell(col, 1).expect("neighbor cell");
        assert_eq!(cell.text, "N");
        assert_eq!(cell.style, blue_style);
    }

    // Also test clipping an incoming wide grapheme that would cross the right edge of dirty rect.
    let mut incoming_wide = TermCellGrid::new(10, 3);
    *incoming_wide.cell_mut(5, 1).expect("w5") = TermCell {
        text: "京".to_owned(),
        display_width: 2,
        continuation: false,
        style: red_style,
    };
    *incoming_wide.cell_mut(6, 1).expect("w6") = TermCell {
        text: String::new(),
        display_width: 0,
        continuation: true,
        style: red_style,
    };
    frame.apply_partial_redraw(
        TermRect {
            x: 4,
            y: 1,
            width: 2,
            height: 1,
        },
        &incoming_wide,
    );
    // Col 5 had a 2-col glyph that would cross x1=6 -> clipped to blank default, and neighbor col 6 is UNTOUCHED!
    assert_eq!(
        frame.cell(5, 1).expect("c5").style,
        TermCellStyle::default()
    );
    assert_eq!(frame.cell(6, 1).expect("c6").text, "N");
    assert_eq!(frame.cell(6, 1).expect("c6").style, blue_style);
}
