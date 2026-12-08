//! A terminal diagram is a character GRID, so every row must occupy the same number of display
//! columns. A row that is wider on screen than its neighbours puts the box border in the wrong place.
//!
//! ⚠️ TWO DIFFERENT THINGS ARE CALLED "WIDTH" HERE AND THE ENGINE USES THE WRONG ONE IN PLACES.
//!
//! ```text
//!   codepoint count   `s.chars().count()`             "日本語" -> 3
//!   display columns   wide characters count as two    "日本語" -> 6
//! ```
//!
//! `fm-render-term` contains both notions. `diff.rs::display_width` counts columns correctly (it
//! also skips ANSI escapes); `renderer.rs::wrap_text` measures words with `word.chars().count()`.
//! The grid itself is a `Vec<Vec<char>>` — one char per CELL — so a full-width character consumes
//! one cell while occupying two columns.
//!
//! MEASURED on the rendered output of a one-node flowchart (rows / distinct display widths):
//!
//! ```text
//!   "Hello World"      24 rows, display {51},     codepoints {51}   uniform
//!   "日本語のラベル"   24 rows, display {60, 67}, codepoints {60}   7 columns ragged
//!   "Data 日本語 text" 24 rows, display {59, 62}, codepoints {59}   3 columns ragged
//!   "push 🚀 now"      24 rows, display {54, 55}, codepoints {54}   1 column ragged
//! ```
//!
//! The codepoint count is uniform in every case — the grid is internally consistent — and the
//! DISPLAY width is not. That is the signature of the defect: the renderer builds a correct grid of
//! cells and then those cells render at different widths on a real terminal.
//!
//! These measurements describe the original defect. The ASCII and wide-character cases are now
//! both active regression guards, retaining the original row-uniformity assertions. Additional
//! cases cover specialized captions, minimap overlays and side-by-side terminal diffs.

/// Display columns occupied by a string, counting East-Asian-wide characters as two.
///
/// ⚠️ NOT `chars().count()`. That is the bug this file is about, so the test must not reimplement it.
fn display_width(text: &str) -> usize {
    text.chars()
        .map(|c| if fm_core::is_east_asian_wide(c) { 2 } else { 1 })
        .sum()
}

/// Render a single-node flowchart carrying `label`.
fn render_labelled(label: &str) -> String {
    let source = format!("flowchart LR\n  A[\"{label}\"]\n");
    let ir = fm_parser::parse(&source).ir;
    fm_render_term::render_term(&ir)
}

/// The rows of an ASCII diagram all occupy the same number of display columns.
///
/// ⚠️ PLANTED NEGATIVE: this fails for any renderer that pads rows to a *byte* length rather than a
/// character count — the failure mode one step before the wide-character one, and the one that would
/// appear the moment a multi-byte character reached a padding calculation. It passes today and is a
/// live regression guard, which is what makes the ignored case below a statement about wide
/// characters specifically rather than about row uniformity in general.
#[test]
fn ascii_rows_have_a_uniform_display_width() {
    for label in [
        "Hello World",
        "short",
        "a much longer label than the others",
    ] {
        let out = render_labelled(label);
        let widths: std::collections::BTreeSet<usize> = out.lines().map(display_width).collect();
        assert_eq!(
            widths.len(),
            1,
            "label {label:?}: the rendered rows have {} different display widths {widths:?}, so the \
             box border cannot line up",
            widths.len()
        );
    }
}

/// CONTROL: the measurement can tell the two notions of width apart.
///
/// Without this, `display_width` could silently BE `chars().count()` — in which case the assertions
/// in this file would be about nothing at all, and the ignored test below would appear to pass the
/// moment someone "simplified" the helper.
#[test]
fn the_width_helper_is_not_a_codepoint_count() {
    assert_eq!(display_width("abc"), 3);
    assert_eq!(
        display_width("日本語"),
        6,
        "wide characters must count as two columns"
    );
    assert_eq!(
        "日本語".chars().count(),
        3,
        "the codepoint count is the WRONG answer, pinned here"
    );
    assert_ne!(
        display_width("日本語"),
        "日本語".chars().count(),
        "the helper collapsed into a codepoint count and this file stopped testing anything"
    );
}

/// A diagram containing wide characters retains the same display width on every row.
#[test]
fn wide_character_rows_have_a_uniform_display_width() {
    for label in ["日本語のラベル", "Data 日本語 text", "push 🚀 now"] {
        let out = render_labelled(label);
        let widths: std::collections::BTreeSet<usize> = out.lines().map(display_width).collect();
        assert_eq!(
            widths.len(),
            1,
            "label {label:?}: the rendered rows have {} different display widths {widths:?}. Every \
             row holds the same number of CELLS, but a full-width character occupies two COLUMNS, \
             so the rows containing one are wider on screen and the border does not line up.",
            widths.len()
        );
    }
}

/// Specialized captions take different paths from ordinary graph-node labels. Exercise each
/// public raster mode with the same parsed source and layout, including the Compact cell path.
fn assert_specialized_caption_columns(source: &str, expected: &[&str]) {
    use fm_core::{MermaidRenderMode, MermaidTier};
    use fm_render_term::{TermRenderConfig, render_term_with_layout_and_config};
    use unicode_width::UnicodeWidthStr;

    let parsed = fm_parser::parse(source);
    assert!(
        parsed.warnings.is_empty(),
        "{source}: {:?}",
        parsed.warnings
    );
    let layout = fm_layout::layout_diagram(&parsed.ir);
    for (tier, render_mode) in [
        (MermaidTier::Compact, MermaidRenderMode::CellOnly),
        (MermaidTier::Rich, MermaidRenderMode::CellOnly),
        (MermaidTier::Rich, MermaidRenderMode::Block),
        (MermaidTier::Rich, MermaidRenderMode::HalfBlock),
        (MermaidTier::Rich, MermaidRenderMode::Braille),
    ] {
        let config = TermRenderConfig {
            tier,
            render_mode,
            max_width: 180,
            max_height: 80,
            max_label_chars: 60,
            ..TermRenderConfig::rich()
        };
        let result = render_term_with_layout_and_config(&parsed.ir, &layout, &config, 180, 80);
        for &text in expected {
            assert!(
                result.output.matches(text).count()
                    >= expected.iter().filter(|&&other| other == text).count(),
                "{tier:?}/{render_mode:?} lost {text:?} from {source}:\n{}",
                result.output,
            );
        }
        for (index, row) in result.output.lines().enumerate() {
            assert!(
                row.width() <= result.width,
                "{tier:?}/{render_mode:?} row {index} occupies {} columns in a {}-column grid:\n{}",
                row.width(),
                result.width,
                result.output,
            );
        }
    }
}

#[test]
fn quadrant_captions_preserve_columns_and_both_axes_in_every_mode() {
    assert_specialized_caption_columns(
        "quadrantChart\n  title 比較 e\u{301}\n  x-axis 始点 --> 終点\n  y-axis 下方 --> 上方\n  quadrant-1 改善\n  quadrant-2 維持\n  quadrant-3 撤退\n  quadrant-4 成長\n  A: [0.5, 0.5]\n",
        &[
            "比較 e\u{301}",
            "始点",
            "終点",
            "下方",
            "上方",
            "改善",
            "維持",
            "撤退",
            "成長",
        ],
    );
}

#[test]
fn xy_chart_captions_preserve_columns_in_both_orientations() {
    for orientation in ["", " horizontal"] {
        assert_specialized_caption_columns(
            &format!(
                "xychart-beta{orientation}\n  title \"比較\"\n  x-axis [\"日本\", \"e\u{301}\", \"👩‍💻\"]\n  y-axis \"数量\" 0 --> 10\n  bar [2, 5, 7]\n"
            ),
            &["比較", "日本", "e\u{301}", "👩‍💻", "数量"],
        );
    }
}

#[test]
fn treemap_captions_preserve_columns_in_every_mode() {
    assert_specialized_caption_columns(
        "treemap\n\"全体\"\n    \"日本\": 10\n    \"e\u{301}quipe\": 20\n",
        &["全体 30", "日本 10", "e\u{301}quipe 20"],
    );
}

#[test]
fn radar_captions_preserve_columns_in_every_mode() {
    assert_specialized_caption_columns(
        "radar-beta\n  axis 北方, 東方, 南方\n  curve e\u{301}quipe{1,2,3}\n",
        &["北方", "東方", "南方", "e\u{301}quipe"],
    );
}

#[test]
fn packet_continuation_captions_preserve_columns_in_every_mode() {
    assert_specialized_caption_columns(
        "packet-beta\n  0-15: \"Header\"\n  16-47: \"日本e\u{301}👩‍💻\"\n  48-63: \"Tail\"\n",
        &["Header", "日本e\u{301}👩‍💻", "日本e\u{301}👩‍💻", "Tail"],
    );
}

#[test]
fn state_note_captions_preserve_columns_in_every_mode() {
    assert_specialized_caption_columns(
        "stateDiagram-v2\n  A --> B\n  note right of A : 日本e\u{301}👩‍💻\n",
        &["A", "B", "日本e\u{301}👩‍💻"],
    );
}

#[test]
fn gantt_section_captions_preserve_columns_and_calendar_ticks_in_every_mode() {
    assert_specialized_caption_columns(
        "gantt\n  dateFormat YYYY-MM-DD\n  section 日本e\u{301}\n  Task :a, 2026-01-01, 5d\n",
        &["日本e\u{301}", "Task", "2026-01-01"],
    );
}

#[test]
fn pie_captions_preserve_columns_and_quantities_in_every_mode() {
    assert_specialized_caption_columns(
        "pie showData title 比較\n  \"日本👩‍💻\": 4\n  \"e\u{301}quipe\": 6\n",
        &["比較", "40% [4] 日本👩‍💻", "60% [6] e\u{301}quipe"],
    );
}

#[test]
fn minimap_composition_keeps_unicode_and_colored_geometry_in_every_mode() {
    use fm_core::{MermaidRenderMode, MermaidTier};
    use fm_render_term::{
        MinimapConfig, MinimapCorner, TermRenderConfig, render_term_with_minimap,
    };
    use unicode_width::UnicodeWidthStr;

    // Compact captions have a twelve-column budget regardless of max_label_chars.
    let ir = fm_parser::parse("flowchart TB\n  A[\"日本 e\u{301} 👩🏽‍💻\"]\n").ir;
    for (tier, render_mode) in [
        (MermaidTier::Compact, MermaidRenderMode::CellOnly),
        (MermaidTier::Rich, MermaidRenderMode::CellOnly),
        (MermaidTier::Rich, MermaidRenderMode::Block),
        (MermaidTier::Rich, MermaidRenderMode::HalfBlock),
        (MermaidTier::Rich, MermaidRenderMode::Braille),
    ] {
        let config = TermRenderConfig {
            tier,
            render_mode,
            max_width: 120,
            max_height: 40,
            max_label_chars: 80,
            ..TermRenderConfig::rich()
        };
        for corner in [
            MinimapCorner::TopLeft,
            MinimapCorner::TopRight,
            MinimapCorner::BottomLeft,
            MinimapCorner::BottomRight,
        ] {
            let mut minimap = MinimapConfig {
                corner,
                max_width: 8,
                max_height: 4,
                ..MinimapConfig::default()
            };
            let plain = render_term_with_minimap(&ir, &config, &minimap, None, 120, 40);
            minimap.use_color = true;
            let colored = render_term_with_minimap(&ir, &config, &minimap, None, 120, 40);
            assert!(colored.output.contains("\x1b["), "minimap did not fit");
            let uncolored = colored
                .output
                .replace("\x1b[90m", "")
                .replace("\x1b[36m", "")
                .replace("\x1b[0m", "");
            assert_eq!(
                uncolored, plain.output,
                "{tier:?}/{render_mode:?}/{corner:?}"
            );
            assert!(
                plain.output.contains("日本 e\u{301} 👩🏽‍💻"),
                "{tier:?}/{render_mode:?}/{corner:?} lost the caption:\n{}",
                plain.output,
            );
            assert!(plain.output.lines().all(|row| row.width() == plain.width));
        }
    }
}

#[test]
fn terminal_diff_keeps_unicode_pane_separators_in_the_same_column() {
    use fm_core::{MermaidRenderMode, MermaidTier};
    use fm_render_term::{TermRenderConfig, render_diff_terminal_with_config};
    use unicode_width::UnicodeWidthStr;

    let old = fm_parser::parse("flowchart TB\n  A[\"日本 e\u{301} 👩🏽‍💻\"]\n").ir;
    let new = fm_parser::parse("flowchart TB\n  A[\"日本 e\u{301} 🏳️‍🌈\"]\n").ir;
    for (tier, render_mode) in [
        (MermaidTier::Compact, MermaidRenderMode::CellOnly),
        (MermaidTier::Rich, MermaidRenderMode::CellOnly),
        (MermaidTier::Rich, MermaidRenderMode::Block),
        (MermaidTier::Rich, MermaidRenderMode::HalfBlock),
        (MermaidTier::Rich, MermaidRenderMode::Braille),
    ] {
        let config = TermRenderConfig {
            tier,
            render_mode,
            max_width: 160,
            max_height: 40,
            max_label_chars: 80,
            ..TermRenderConfig::rich()
        };
        for colored in [false, true] {
            let mut output =
                render_diff_terminal_with_config(&old, &new, &config, 160, 40, colored);
            for code in ["\x1b[31m", "\x1b[32m", "\x1b[33m", "\x1b[90m", "\x1b[0m"] {
                output = output.replace(code, "");
            }
            let panes: Vec<_> = output
                .lines()
                .filter(|row| row.starts_with(['=', '+', '-', '~']))
                .filter_map(|row| row.split_once(" | "))
                .collect();
            assert!(panes.len() > 1, "no diagram panes in {output}");
            let separator = panes[0].0.width();
            assert!(
                panes.iter().all(|(left, _)| left.width() == separator),
                "{tier:?}/{render_mode:?}/{colored}: pane separators drift:\n{output}"
            );
            assert!(panes.iter().any(|(left, _)| left.contains("e\u{301} 👩🏽‍💻")));
            assert!(panes.iter().any(|(_, right)| right.contains("e\u{301} 🏳️‍🌈")));
        }
    }
}
