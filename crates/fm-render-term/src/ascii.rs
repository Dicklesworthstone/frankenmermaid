//! ASCII diagram detection and correction.
//!
//! Provides utilities for detecting ASCII art diagrams in text and
//! cleaning up right-border alignment issues.

use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A rendered terminal row, measured and sliced in display columns.
///
/// Keep SGR styling outside the visible text so escape sequences cannot split a grapheme or
/// consume a column. Slices replay the preceding style and reset it at their end, which lets an
/// overlay replace the middle of a colored row without coloring the overlay or losing the
/// original suffix's style. Other terminal control sequences are not part of a printable row.
pub(crate) struct TerminalText<'a> {
    text: Cow<'a, str>,
    styles: Vec<(usize, &'a str)>,
}

impl<'a> TerminalText<'a> {
    pub(crate) fn new(value: &'a str) -> Self {
        if !value.contains('\x1b') {
            return Self {
                text: Cow::Borrowed(value),
                styles: Vec::new(),
            };
        }

        let mut text = String::with_capacity(value.len());
        let mut styles = Vec::new();
        let mut remaining = value;
        while let Some(index) = remaining.find('\x1b') {
            text.push_str(&remaining[..index]);
            remaining = &remaining[index..];
            let end = terminal_escape_len(remaining);
            let escape = &remaining[..end];
            if escape.starts_with("\x1b[") && escape.ends_with('m') {
                styles.push((text.len(), escape));
            }
            remaining = &remaining[end..];
        }
        text.push_str(remaining);
        Self {
            text: Cow::Owned(text),
            styles,
        }
    }

    pub(crate) fn width(&self) -> usize {
        self.text.width()
    }

    pub(crate) fn inherit_styles(&mut self, styles: &'a str) {
        if !styles.is_empty() {
            self.styles.insert(0, (0, styles));
        }
    }

    /// Source styling carried to the next row, independent of the resets used when composing
    /// this row's slices. A full reset discards the preceding history; partial SGR updates keep
    /// their order so attributes such as foreground, background and weight remain independent.
    pub(crate) fn continuing_styles(&self) -> String {
        let mut styles = String::new();
        for &(_, style) in &self.styles {
            styles.push_str(style);
        }
        let last_reset = ["\x1b[0m", "\x1b[m"]
            .into_iter()
            .filter_map(|reset| styles.rfind(reset).map(|index| index + reset.len()))
            .max();
        if let Some(end) = last_reset {
            styles.replace_range(..end, "");
        }
        styles
    }

    /// Most display units are extended graphemes. Some unicode-width rules also join adjacent
    /// graphemes, such as Arabic lam-alef: measuring or clipping the two letters separately
    /// would turn its one display column into two. Keep these contextual units indivisible.
    fn column_graphemes(&self) -> impl Iterator<Item = (usize, &str)> {
        let mut graphemes = self.text.grapheme_indices(true).peekable();
        std::iter::from_fn(move || {
            let (start, first) = graphemes.next()?;
            let mut end = start + first.len();
            let mut width = first.width();
            while let Some(&(next_start, next)) = graphemes.peek() {
                let next_end = next_start + next.len();
                let combined = self.text[start..next_end].width();
                // Transparent format characters may be separate zero-width graphemes between
                // the joining letters (for example Lam + Arabic Letter Mark + Alef). Carry
                // them with the preceding unit before deciding whether the next letter joins.
                if next.width() > 0 && combined == width + next.width() {
                    break;
                }
                graphemes.next();
                end = next_end;
                width = combined;
            }
            Some((start, &self.text[start..end]))
        })
    }

    /// Copy exactly `width` columns, padding missing text and boundary-crossing glyphs with
    /// spaces. A wide glyph cut by either boundary is erased whole; subsequent columns stay put.
    pub(crate) fn columns(&self, start: usize, width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        let end = start.saturating_add(width);
        let mut column = 0;
        let mut first = None;
        let mut last = 0;
        let mut leading = 0;
        let mut copied = 0;
        for (index, grapheme) in self.column_graphemes() {
            let next = column + grapheme.width();
            if column >= end {
                break;
            }
            if next > start && next > column {
                if column < start {
                    leading = next.min(end) - start;
                } else if next <= end {
                    first.get_or_insert(index);
                    last = index + grapheme.len();
                    copied += next - column;
                }
            }
            column = next;
        }

        let mut result = " ".repeat(leading);
        if let Some(first) = first {
            self.push_styled_range(&mut result, first, last);
        }
        result.extend(std::iter::repeat_n(' ', width - leading - copied));
        result
    }

    /// Fit a whole-grapheme prefix and an ellipsis when the row exceeds the requested width.
    pub(crate) fn truncate(&self, width: usize) -> String {
        if width == 0 {
            return String::new();
        }
        let truncated = self.width() > width;
        let limit = width - usize::from(truncated);
        let mut columns = 0;
        let mut end = 0;
        for (index, grapheme) in self.column_graphemes() {
            let next = columns + grapheme.width();
            if next > limit {
                break;
            }
            end = index + grapheme.len();
            columns = next;
        }
        let mut result = String::new();
        self.push_styled_range(&mut result, 0, end);
        if truncated {
            result.push('…');
        }
        result
    }

    fn push_styled_range(&self, output: &mut String, start: usize, end: usize) {
        if start == end {
            return;
        }
        let mut cursor = start;
        let mut styled = false;
        for &(offset, style) in &self.styles {
            if offset > end {
                break;
            }
            if offset > cursor {
                output.push_str(&self.text[cursor..offset]);
                cursor = offset;
            }
            output.push_str(style);
            styled = true;
        }
        output.push_str(&self.text[cursor..end]);
        if styled && !output.ends_with("\x1b[0m") {
            output.push_str("\x1b[0m");
        }
    }
}

fn terminal_escape_len(value: &str) -> usize {
    let bytes = value.as_bytes();
    match bytes.get(1) {
        Some(b'[') => bytes
            .iter()
            .enumerate()
            .skip(2)
            .find(|(_, byte)| matches!(**byte, 0x40..=0x7e))
            .map_or(bytes.len(), |(index, _)| index + 1),
        Some(b']') => {
            for index in 2..bytes.len() {
                if bytes[index] == 7 {
                    return index + 1;
                }
                if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'\\') {
                    return index + 2;
                }
            }
            bytes.len()
        }
        _ => value.chars().take(2).map(char::len_utf8).sum(),
    }
}

/// Character classification for diagram detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CharClass {
    /// Box-drawing character (Unicode or ASCII).
    BoxDrawing,
    /// Arrow or directional symbol.
    Arrow,
    /// Connector junction.
    Junction,
    /// Horizontal line segment.
    HorizontalLine,
    /// Vertical line segment.
    VerticalLine,
    /// Diagonal line segment.
    DiagonalLine,
    /// Text or label character.
    Text,
    /// Whitespace.
    Whitespace,
    /// Unknown/other.
    Other,
}

/// Classify a character for diagram detection.
#[must_use]
pub fn classify_char(ch: char) -> CharClass {
    match ch {
        // Unicode box-drawing.
        '─' | '━' | '═' | '│' | '┃' | '║' => CharClass::BoxDrawing,
        '┌' | '┐' | '└' | '┘' | '┏' | '┓' | '┗' | '┛' | '╔' | '╗' | '╚' | '╝' | '╭' | '╮' | '╰'
        | '╯' | '+' => CharClass::Junction,
        '├' | '┤' | '┬' | '┴' | '┼' | '┣' | '┫' | '┳' | '┻' | '╋' | '╠' | '╣' | '╦' | '╩' | '╬' => {
            CharClass::Junction
        }

        // ASCII box-drawing.
        '-' => CharClass::HorizontalLine,
        '|' => CharClass::VerticalLine,
        '/' | '\\' => CharClass::DiagonalLine,

        // Arrows.
        '>' | '<' | '^' | 'v' | 'V' | '→' | '←' | '↑' | '↓' | '▶' | '◀' | '▲' | '▼' | '»' | '«' => {
            CharClass::Arrow
        }

        // Whitespace.
        ' ' | '\t' => CharClass::Whitespace,

        // Alphanumeric = text.
        ch if ch.is_alphanumeric() => CharClass::Text,

        // Punctuation that might be labels.
        ':' | '.' | ',' | ';' | '!' | '?' | '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' => {
            CharClass::Text
        }

        _ => CharClass::Other,
    }
}

/// Classification of a text line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineClass {
    /// Line is mostly diagram elements.
    Diagram,
    /// Line is mostly text/labels.
    Text,
    /// Line is empty or whitespace.
    Empty,
    /// Mixed content.
    Mixed,
}

/// Classify a line of text.
#[must_use]
pub fn classify_line(line: &str) -> LineClass {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return LineClass::Empty;
    }

    let mut total = 0_usize;
    let mut diagram_count = 0_usize;
    let mut text_count = 0_usize;

    for ch in trimmed.chars() {
        total += 1;
        match classify_char(ch) {
            CharClass::BoxDrawing
            | CharClass::Arrow
            | CharClass::Junction
            | CharClass::HorizontalLine
            | CharClass::VerticalLine
            | CharClass::DiagonalLine => diagram_count += 1,
            CharClass::Text => text_count += 1,
            _ => {}
        }
    }

    let diagram_ratio = diagram_count as f32 / total as f32;
    let text_ratio = text_count as f32 / total as f32;

    if diagram_ratio > 0.6 {
        LineClass::Diagram
    } else if text_ratio > 0.7 {
        LineClass::Text
    } else if diagram_count > 0 && text_count > 0 {
        LineClass::Mixed
    } else {
        LineClass::Text
    }
}

/// Detected diagram block in text.
#[derive(Debug, Clone)]
pub struct DiagramBlock {
    /// Starting line index (0-based).
    pub start_line: usize,
    /// Ending line index (exclusive).
    pub end_line: usize,
    /// Starting column (0-based).
    pub start_col: usize,
    /// Ending column (exclusive).
    pub end_col: usize,
    /// The extracted lines.
    pub lines: Vec<String>,
}

/// Detect diagram blocks in a text document.
#[must_use]
pub fn detect_diagram_blocks(text: &str) -> Vec<DiagramBlock> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();

    let mut in_block = false;
    let mut block_start = 0_usize;
    let mut min_col = usize::MAX;
    let mut max_col = 0_usize;

    for (i, line) in lines.iter().enumerate() {
        let class = classify_line(line);

        match class {
            LineClass::Diagram | LineClass::Mixed => {
                if !in_block {
                    in_block = true;
                    block_start = i;
                    min_col = usize::MAX;
                    max_col = 0;
                }

                // Update column bounds.
                if let Some(first_diagram_col) = find_first_diagram_char(line) {
                    min_col = min_col.min(first_diagram_col);
                }
                if let Some(last_diagram_col) = find_last_diagram_char(line) {
                    max_col = max_col.max(last_diagram_col);
                }
            }
            LineClass::Empty | LineClass::Text => {
                // Allow one empty line within a block.
                if in_block {
                    let next_is_diagram = lines
                        .get(i + 1)
                        .map(|l| matches!(classify_line(l), LineClass::Diagram | LineClass::Mixed))
                        .unwrap_or(false);

                    if !next_is_diagram {
                        // End the block.
                        if i > block_start {
                            let block_lines: Vec<String> = lines[block_start..i]
                                .iter()
                                .map(|l| l.to_string())
                                .collect();

                            blocks.push(DiagramBlock {
                                start_line: block_start,
                                end_line: i,
                                start_col: min_col.min(max_col),
                                end_col: max_col,
                                lines: block_lines,
                            });
                        }
                        in_block = false;
                    }
                }
            }
        }
    }

    // Handle block at end of document.
    if in_block && lines.len() > block_start {
        let block_lines: Vec<String> = lines[block_start..].iter().map(|l| l.to_string()).collect();

        blocks.push(DiagramBlock {
            start_line: block_start,
            end_line: lines.len(),
            start_col: min_col.min(max_col),
            end_col: max_col,
            lines: block_lines,
        });
    }

    blocks
}

fn find_first_diagram_char(line: &str) -> Option<usize> {
    line.char_indices()
        .find(|(_, ch)| {
            matches!(
                classify_char(*ch),
                CharClass::BoxDrawing
                    | CharClass::Junction
                    | CharClass::HorizontalLine
                    | CharClass::VerticalLine
                    | CharClass::DiagonalLine
                    | CharClass::Arrow
            )
        })
        .map(|(i, _)| i)
}

fn find_last_diagram_char(line: &str) -> Option<usize> {
    line.char_indices()
        .rfind(|(_, ch)| {
            matches!(
                classify_char(*ch),
                CharClass::BoxDrawing
                    | CharClass::Junction
                    | CharClass::HorizontalLine
                    | CharClass::VerticalLine
                    | CharClass::DiagonalLine
                    | CharClass::Arrow
            )
        })
        .map(|(i, ch)| i + ch.len_utf8())
}

/// Align the right border of a diagram by padding lines.
///
/// ASCII diagrams often have ragged right edges due to varying line lengths.
/// This function pads shorter lines to align the right border.
#[must_use]
pub fn align_right_border(lines: &[String]) -> Vec<String> {
    if lines.is_empty() {
        return Vec::new();
    }

    // Find maximum significant width (in characters, not bytes).
    let max_chars = lines
        .iter()
        .map(|l| l.trim_end().chars().count())
        .max()
        .unwrap_or(0);

    lines
        .iter()
        .map(|line| {
            let trimmed = line.trim_end();
            let char_count = trimmed.chars().count();
            if char_count < max_chars {
                let padding = max_chars - char_count;
                format!("{}{}", trimmed, " ".repeat(padding))
            } else {
                trimmed.to_string()
            }
        })
        .collect()
}

/// Clean up ASCII diagram by normalizing box-drawing characters.
///
/// Converts ASCII box-drawing (+, -, |) to Unicode equivalents and
/// fixes misaligned junctions.
#[must_use]
pub fn normalize_box_drawing(text: &str, to_unicode: bool) -> String {
    if !to_unicode {
        return text.to_string();
    }

    let mut lines: Vec<Vec<char>> = text.lines().map(|l| l.chars().collect()).collect();

    // First pass: convert basic characters.
    for line in &mut lines {
        for ch in line.iter_mut() {
            *ch = match *ch {
                '-' => '─',
                '|' => '│',
                _ => *ch,
            };
        }
    }

    // Second pass: fix junctions.
    let height = lines.len();
    for y in 0..height {
        let width = lines[y].len();
        for x in 0..width {
            if lines[y][x] == '+' {
                let junction = detect_junction(&lines, x, y);
                lines[y][x] = junction;
            }
        }
    }

    lines
        .into_iter()
        .map(|l| l.into_iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn detect_junction(lines: &[Vec<char>], x: usize, y: usize) -> char {
    let up = y > 0
        && lines
            .get(y - 1)
            .and_then(|l| l.get(x))
            .map(|c| is_vertical_connector(*c))
            .unwrap_or(false);

    let down = lines
        .get(y + 1)
        .and_then(|l| l.get(x))
        .map(|c| is_vertical_connector(*c))
        .unwrap_or(false);

    let left = x > 0
        && lines[y]
            .get(x - 1)
            .map(|c| is_horizontal_connector(*c))
            .unwrap_or(false);

    let right = lines[y]
        .get(x + 1)
        .map(|c| is_horizontal_connector(*c))
        .unwrap_or(false);

    match (up, down, left, right) {
        (false, true, false, true) => '┌',
        (false, true, true, false) => '┐',
        (true, false, false, true) => '└',
        (true, false, true, false) => '┘',
        (true, true, false, true) => '├',
        (true, true, true, false) => '┤',
        (false, true, true, true) => '┬',
        (true, false, true, true) => '┴',
        (true, true, true, true) => '┼',
        (false, false, true, true) => '─',
        (true, true, false, false) => '│',
        _ => '+',
    }
}

fn is_vertical_connector(ch: char) -> bool {
    matches!(
        ch,
        '|' | '│'
            | '┃'
            | '║'
            | '+'
            | '┼'
            | '├'
            | '┤'
            | '┬'
            | '┴'
            | '┌'
            | '┐'
            | '└'
            | '┘'
    )
}

fn is_horizontal_connector(ch: char) -> bool {
    matches!(
        ch,
        '-' | '─'
            | '━'
            | '═'
            | '+'
            | '┼'
            | '├'
            | '┤'
            | '┬'
            | '┴'
            | '┌'
            | '┐'
            | '└'
            | '┘'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_columns_keep_graphemes_and_erase_partial_wide_glyphs() {
        let text = TerminalText::new("界e\u{301}👩🏽‍💻Z");
        assert_eq!(text.width(), 6);
        assert_eq!(text.columns(0, 6), "界e\u{301}👩🏽‍💻Z");
        assert_eq!(text.columns(0, 1), " ");
        assert_eq!(text.columns(1, 4), " e\u{301}👩🏽‍💻");
        assert_eq!(text.columns(2, 2), "e\u{301} ");
        assert_eq!(text.columns(4, 3), " Z ");
        assert_eq!(text.columns(6, 3), "   ");
        assert_eq!(text.columns(usize::MAX, 0), "");
        assert_eq!(text.columns(usize::MAX, 2), "  ");
    }

    #[test]
    fn terminal_columns_replay_sgr_without_splitting_a_styled_grapheme() {
        let text = TerminalText::new("\x1b[31mAe\x1b[1m\u{301}👩🏽‍💻Z\x1b[0m");
        assert_eq!(text.width(), 5);
        assert_eq!(text.columns(1, 1), "\x1b[31me\x1b[1m\u{301}\x1b[0m");
        assert_eq!(text.columns(2, 2), "\x1b[31m\x1b[1m👩🏽‍💻\x1b[0m");
        assert_eq!(text.columns(3, 1), " ");
        assert_eq!(text.columns(4, 1), "\x1b[31m\x1b[1mZ\x1b[0m");
    }

    #[test]
    fn terminal_truncation_reserves_an_ellipsis_without_splitting_graphemes() {
        for (value, width, expected) in [
            ("界界Z", 4, "界…"),
            ("e\u{301}e\u{301}e\u{301}", 2, "e\u{301}…"),
            ("👩🏽‍💻🏳️‍🌈Z", 3, "👩🏽‍💻…"),
            ("👩🏽‍💻Z", 2, "…"),
            ("界", 1, "…"),
            ("界", 0, ""),
            ("abcd", 3, "ab…"),
            ("e\u{301}👩🏽‍💻", 3, "e\u{301}👩🏽‍💻"),
        ] {
            let fitted = TerminalText::new(value).truncate(width);
            assert_eq!(fitted, expected, "{value:?} in {width} columns");
            assert!(fitted.width() <= width);
        }
        assert_eq!(
            TerminalText::new("\x1b[31m界👩🏽‍💻Z\x1b[0m").truncate(4),
            "\x1b[31m界\x1b[0m…"
        );
    }

    #[test]
    fn terminal_columns_keep_contextual_script_ligatures_indivisible() {
        // unicode-width 0.2.2 specifies width one for each of these sequences, including
        // lam-alef and Lisu tone pairs that span more than one extended grapheme.
        for ligature in [
            "لا",
            "ل\u{061c}ا",
            "ل\u{200e}\u{200f}ا",
            "ل\u{065f}\u{065e}أ",
            "\u{1a15}\u{1a17}\u{200d}\u{1a10}",
            "א\u{200d}ל",
            "ꓹꓼ",
            "\u{10c32}\u{200d}\u{10c03}",
            "ⵏ⵿ⴾ",
        ] {
            assert_eq!(ligature.width(), 1, "{ligature}");
            let text = TerminalText::new(ligature);
            assert_eq!(text.columns(0, 1), ligature);
            assert_eq!(text.truncate(1), ligature);
            let caption = format!("A{ligature}Z");
            let text = TerminalText::new(&caption);
            assert_eq!(text.columns(1, 1), ligature);
            assert_eq!(text.columns(2, 1), "Z");
            assert_eq!(text.truncate(2), "A…");
            assert_eq!(text.truncate(3), caption);
        }
        let styled = TerminalText::new("ل\x1b[31mاZ\x1b[0m");
        assert_eq!(styled.width(), 2);
        assert_eq!(styled.columns(0, 1), "ل\x1b[31mا\x1b[0m");
        assert_eq!(styled.columns(1, 1), "\x1b[31mZ\x1b[0m");
    }

    #[test]
    fn terminal_control_sequences_do_not_consume_columns_or_reach_composed_rows() {
        for value in [
            "\x1b]8;;https://example.com\x1b\\界\x1b]8;;\x1b\\",
            "\x1b]title\x07界",
            "\x1b[2J界\x1b[0K",
            "\x1bX界",
        ] {
            let text = TerminalText::new(value);
            assert_eq!(text.width(), 2);
            assert_eq!(text.columns(0, 3), "界 ");
        }
        for value in ["abc\x1b", "abc\x1b[31", "abc\x1b]unfinished"] {
            let text = TerminalText::new(value);
            assert_eq!(text.width(), 3);
            assert_eq!(text.columns(0, 3), "abc");
        }
    }

    fn classify_line_collect_baseline(line: &str) -> LineClass {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return LineClass::Empty;
        }

        let chars: Vec<char> = trimmed.chars().collect();
        let total = chars.len();
        let mut diagram_count = 0_usize;
        let mut text_count = 0_usize;

        for ch in chars {
            match classify_char(ch) {
                CharClass::BoxDrawing
                | CharClass::Arrow
                | CharClass::Junction
                | CharClass::HorizontalLine
                | CharClass::VerticalLine
                | CharClass::DiagonalLine => diagram_count += 1,
                CharClass::Text => text_count += 1,
                _ => {}
            }
        }

        let diagram_ratio = diagram_count as f32 / total as f32;
        let text_ratio = text_count as f32 / total as f32;

        if diagram_ratio > 0.6 {
            LineClass::Diagram
        } else if text_ratio > 0.7 {
            LineClass::Text
        } else if diagram_count > 0 && text_count > 0 {
            LineClass::Mixed
        } else {
            LineClass::Text
        }
    }

    fn line_class_code(class: LineClass) -> u64 {
        match class {
            LineClass::Diagram => 1,
            LineClass::Text => 2,
            LineClass::Empty => 3,
            LineClass::Mixed => 4,
        }
    }

    #[test]
    fn classifies_box_drawing() {
        assert_eq!(classify_char('─'), CharClass::BoxDrawing);
        assert_eq!(classify_char('│'), CharClass::BoxDrawing);
        assert_eq!(classify_char('┌'), CharClass::Junction);
        assert_eq!(classify_char('+'), CharClass::Junction);
    }

    #[test]
    fn classifies_text() {
        assert_eq!(classify_char('A'), CharClass::Text);
        assert_eq!(classify_char('1'), CharClass::Text);
        assert_eq!(classify_char(' '), CharClass::Whitespace);
    }

    #[test]
    fn classifies_diagram_line() {
        assert_eq!(classify_line("┌────────┐"), LineClass::Diagram);
        assert_eq!(classify_line("│  text  │"), LineClass::Mixed);
        assert_eq!(classify_line("This is text"), LineClass::Text);
        assert_eq!(classify_line(""), LineClass::Empty);
    }

    #[test]
    fn streaming_line_classification_matches_collect_baseline() {
        let lines = [
            "",
            "   \t",
            "+--------+",
            "┌────────┐",
            "│  text  │",
            "A-->B",
            "This is ordinary text",
            "  ╠═╦═╣  ",
            "Αβγ → 東京",
            "... ??? !!!",
            "_/\\_",
        ];

        for line in lines {
            assert_eq!(
                classify_line(line),
                classify_line_collect_baseline(line),
                "classification changed for {line:?}"
            );
        }
    }

    #[test]
    #[ignore = "release-only same-binary performance probe"]
    fn classify_line_streaming_perf_probe() {
        use std::hint::black_box;
        use std::time::Instant;

        const SAMPLE_COUNT: usize = 9;
        const SWEEPS: usize = 64;

        let patterns = [
            "+----------------------+",
            "| service --> database |",
            "┌──────────────────────┐",
            "│ Unicode label → cache │",
            "ordinary prose around a diagram block",
            "    A -- event --> B    ",
            "├── worker-01 ──┤",
            "[client] .... [gateway]",
        ];
        let lines: Vec<String> = (0..4_096)
            .map(|index| patterns[index % patterns.len()].repeat(1 + index % 3))
            .collect();

        fn measure(lines: &[String], classifier: impl Fn(&str) -> LineClass) -> (u128, u64) {
            let started = Instant::now();
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            for _ in 0..SWEEPS {
                for line in lines {
                    let class = black_box(classifier(black_box(line.as_str())));
                    digest ^= line_class_code(class);
                    digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
            (started.elapsed().as_nanos(), digest)
        }

        let (_, baseline_digest) = measure(&lines, classify_line_collect_baseline);
        let (_, candidate_digest) = measure(&lines, classify_line);
        assert_eq!(candidate_digest, baseline_digest);

        let mut baseline_samples = Vec::with_capacity(SAMPLE_COUNT);
        let mut candidate_samples = Vec::with_capacity(SAMPLE_COUNT);
        for sample in 0..SAMPLE_COUNT {
            let ((baseline_ns, baseline_digest), (candidate_ns, candidate_digest)) =
                if sample % 2 == 0 {
                    (
                        measure(&lines, classify_line_collect_baseline),
                        measure(&lines, classify_line),
                    )
                } else {
                    let candidate = measure(&lines, classify_line);
                    let baseline = measure(&lines, classify_line_collect_baseline);
                    (baseline, candidate)
                };
            assert_eq!(candidate_digest, baseline_digest);
            baseline_samples.push(baseline_ns);
            candidate_samples.push(candidate_ns);
        }

        baseline_samples.sort_unstable();
        candidate_samples.sort_unstable();
        let baseline_median = baseline_samples[SAMPLE_COUNT / 2];
        let candidate_median = candidate_samples[SAMPLE_COUNT / 2];
        let speedup = baseline_median as f64 / candidate_median as f64;
        let improvement = (1.0 - candidate_median as f64 / baseline_median as f64) * 100.0;

        eprintln!("baseline_ns={baseline_samples:?}");
        eprintln!("candidate_ns={candidate_samples:?}");
        eprintln!(
            "baseline_median_ns={baseline_median} candidate_median_ns={candidate_median} improvement_pct={improvement:.3} speedup={speedup:.3}x digest={baseline_digest:016x}"
        );
    }

    #[test]
    fn detects_simple_diagram_block() {
        let text = r"
Some text before

+--------+
|  box   |
+--------+

Some text after
";
        let blocks = detect_diagram_blocks(text);
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].lines.len() >= 3);
    }

    #[test]
    fn aligns_right_border() {
        let lines = vec![
            "┌────┐".to_string(),
            "│ A  │".to_string(),
            "└─┘".to_string(),
        ];
        let aligned = align_right_border(&lines);
        // Check all lines have the same character count.
        let first_len = aligned[0].chars().count();
        assert!(aligned.iter().all(|l| l.chars().count() == first_len));
    }

    #[test]
    fn normalizes_ascii_to_unicode() {
        let ascii = "+--+\n|  |\n+--+";
        let unicode = normalize_box_drawing(ascii, true);
        assert!(unicode.contains('┌'));
        assert!(unicode.contains('─'));
        assert!(unicode.contains('│'));
    }
}
