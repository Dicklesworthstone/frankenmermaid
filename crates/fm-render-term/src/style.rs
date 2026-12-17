//! Terminal cell color, style resolution, quantization, styled runs, and partial-redraw isolation.
//!
//! Maps Mermaid `classDef`, `style`, and `linkStyle` directives from the shared resolved diagram IR
//! onto terminal cell attributes deterministically under TrueColor (24-bit), 256-color, 16-color,
//! and ColorDisabled modes while keeping plain-text and ASCII output free of terminal control bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use fm_core::{IrStyleTarget, MermaidDiagramIr, parse_style_string};
use serde::{Deserialize, Serialize};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Caller-controlled color capability for terminal rendering.
///
/// Defaults to [`Self::Disabled`] so plain-text captures, piped output, and ASCII targets remain
/// free of ANSI escape sequences unless the caller explicitly enables color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TermColorMode {
    /// Emit plain text / ASCII with zero ANSI control sequences (default).
    #[default]
    Disabled,
    /// Quantize resolved CSS colors deterministically onto the 16-color ANSI palette.
    Ansi16,
    /// Quantize resolved CSS colors deterministically onto the xterm 256-color palette.
    Ansi256,
    /// Emit exact 24-bit RGB SGR sequences (`38;2;R;G;B` / `48;2;R;G;B`).
    TrueColor,
}

impl TermColorMode {
    /// Whether this mode permits styled cell colors / ANSI SGR output.
    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }
}

/// Resolved 8-bit sRGB color tuple matching CSS/SVG color resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TermRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl TermRgb {
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Format as lowercase `#rrggbb`.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }
}

/// Parsed CSS color value: either explicit transparency (`none`/`transparent`/alpha=0) or opaque sRGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermParsedColor {
    Transparent,
    Rgb(TermRgb),
}

/// Terminal color value after deterministic palette mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "space", rename_all = "snake_case")]
pub enum TermColor {
    /// Exact 24-bit RGB color.
    Rgb(TermRgb),
    /// Xterm 256-color palette index (`0..=255`).
    Indexed { index: u8 },
    /// Standard 16-color ANSI index (`0..=7` normal, `8..=15` bright).
    Ansi16 { index: u8 },
}

/// Standard xterm 16-color palette sRGB reference values.
const ANSI16_RGB: [[u8; 3]; 16] = [
    [0, 0, 0],       // 0: black
    [205, 0, 0],     // 1: red
    [0, 205, 0],     // 2: green
    [205, 205, 0],   // 3: yellow
    [0, 0, 238],     // 4: blue
    [205, 0, 205],   // 5: magenta
    [0, 205, 205],   // 6: cyan
    [229, 229, 229], // 7: white (light gray)
    [127, 127, 127], // 8: bright black (dark gray)
    [255, 0, 0],     // 9: bright red
    [0, 255, 0],     // 10: bright green
    [255, 255, 0],   // 11: bright yellow
    [92, 92, 255],   // 12: bright blue
    [255, 0, 255],   // 13: bright magenta
    [0, 255, 255],   // 14: bright cyan
    [255, 255, 255], // 15: bright white
];

/// Xterm 6x6x6 cube channel levels (`0..6`).
const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];

impl TermColor {
    /// Quantize an sRGB color deterministically for the requested [`TermColorMode`].
    #[must_use]
    pub fn quantize(rgb: TermRgb, mode: TermColorMode) -> Option<Self> {
        match mode {
            TermColorMode::Disabled => None,
            TermColorMode::TrueColor => Some(Self::Rgb(rgb)),
            TermColorMode::Ansi256 => Some(Self::Indexed {
                index: nearest_ansi256(rgb),
            }),
            TermColorMode::Ansi16 => Some(Self::Ansi16 {
                index: nearest_ansi16(rgb),
            }),
        }
    }

    /// Resolve this terminal color back to its canonical sRGB reference value.
    #[must_use]
    pub fn to_rgb(self) -> TermRgb {
        match self {
            Self::Rgb(rgb) => rgb,
            Self::Ansi16 { index } => {
                let [r, g, b] = ANSI16_RGB[usize::from(index.min(15))];
                TermRgb::new(r, g, b)
            }
            Self::Indexed { index } => ansi256_to_rgb(index),
        }
    }

    /// Append the foreground SGR parameter fragment (without leading `\x1b[` or trailing `m`).
    pub fn push_sgr_fg(self, out: &mut String) {
        match self {
            Self::Rgb(TermRgb { r, g, b }) => {
                let _ = write!(out, "38;2;{r};{g};{b}");
            }
            Self::Indexed { index } => {
                let _ = write!(out, "38;5;{index}");
            }
            Self::Ansi16 { index } => {
                let code = if index < 8 {
                    30 + index
                } else {
                    90 + (index.min(15) - 8)
                };
                let _ = write!(out, "{code}");
            }
        }
    }

    /// Append the background SGR parameter fragment (without leading `\x1b[` or trailing `m`).
    pub fn push_sgr_bg(self, out: &mut String) {
        match self {
            Self::Rgb(TermRgb { r, g, b }) => {
                let _ = write!(out, "48;2;{r};{g};{b}");
            }
            Self::Indexed { index } => {
                let _ = write!(out, "48;5;{index}");
            }
            Self::Ansi16 { index } => {
                let code = if index < 8 {
                    40 + index
                } else {
                    100 + (index.min(15) - 8)
                };
                let _ = write!(out, "{code}");
            }
        }
    }
}

fn sq_dist(a: TermRgb, b: TermRgb) -> u32 {
    let dr = i32::from(a.r) - i32::from(b.r);
    let dg = i32::from(a.g) - i32::from(b.g);
    let db = i32::from(a.b) - i32::from(b.b);
    (dr * dr + dg * dg + db * db) as u32
}

fn nearest_ansi16(rgb: TermRgb) -> u8 {
    let mut best_idx = 0_u8;
    let mut best_dist = u32::MAX;
    for (idx, &[r, g, b]) in ANSI16_RGB.iter().enumerate() {
        let dist = sq_dist(rgb, TermRgb::new(r, g, b));
        if dist < best_dist {
            best_dist = dist;
            best_idx = idx as u8;
        }
    }
    best_idx
}

fn ansi256_to_rgb(index: u8) -> TermRgb {
    if index < 16 {
        let [r, g, b] = ANSI16_RGB[usize::from(index)];
        return TermRgb::new(r, g, b);
    }
    if index < 232 {
        let v = index - 16;
        let ri = usize::from(v / 36);
        let gi = usize::from((v % 36) / 6);
        let bi = usize::from(v % 6);
        return TermRgb::new(CUBE_LEVELS[ri], CUBE_LEVELS[gi], CUBE_LEVELS[bi]);
    }
    let gray = 8 + (index - 232) * 10;
    TermRgb::new(gray, gray, gray)
}

fn nearest_ansi256(rgb: TermRgb) -> u8 {
    // Search indices 16..=255 (the deterministic xterm 6x6x6 cube + 24-step grayscale ramp)
    // rather than indices 0..=15 whose terminal-theme colors vary across user themes.
    let mut best_idx = 16_u8;
    let mut best_dist = u32::MAX;
    for index in 16..=255_u8 {
        let dist = sq_dist(rgb, ansi256_to_rgb(index));
        if dist < best_dist {
            best_dist = dist;
            best_idx = index;
        }
    }
    best_idx
}

/// Semantic origin of a terminal cell's style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TermStyleSource {
    #[default]
    Default,
    ClusterBorder {
        cluster_index: usize,
    },
    ClusterFill {
        cluster_index: usize,
    },
    ClusterLabel {
        cluster_index: usize,
    },
    EdgeStroke {
        edge_index: usize,
    },
    EdgeLabel {
        edge_index: usize,
    },
    NodeBorder {
        node_index: usize,
    },
    NodeFill {
        node_index: usize,
    },
    NodeLabel {
        node_index: usize,
    },
}

/// Cell-level presentation attributes exposed to terminal/TUI clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TermCellStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<TermColor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<TermColor>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub italic: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub underline: bool,
    pub source: TermStyleSource,
}

impl TermCellStyle {
    /// Whether this cell carries any visual ANSI SGR styling.
    #[must_use]
    pub const fn has_sgr(&self) -> bool {
        self.fg.is_some() || self.bg.is_some() || self.bold || self.italic || self.underline
    }

    /// Whether two styles emit the exact same ANSI SGR sequence.
    #[must_use]
    pub fn same_sgr(&self, other: &Self) -> bool {
        self.fg == other.fg
            && self.bg == other.bg
            && self.bold == other.bold
            && self.italic == other.italic
            && self.underline == other.underline
    }

    /// Format the ANSI SGR opening sequence for this style (`\x1b[...m`), or empty if default.
    #[must_use]
    pub fn sgr_sequence(&self) -> String {
        if !self.has_sgr() {
            return String::new();
        }
        let mut out = String::from("\x1b[");
        let mut first = true;
        let mut sep = |buf: &mut String| {
            if !first {
                buf.push(';');
            }
            first = false;
        };
        if self.bold {
            sep(&mut out);
            out.push('1');
        }
        if self.italic {
            sep(&mut out);
            out.push('3');
        }
        if self.underline {
            sep(&mut out);
            out.push('4');
        }
        if let Some(fg) = self.fg {
            sep(&mut out);
            fg.push_sgr_fg(&mut out);
        }
        if let Some(bg) = self.bg {
            sep(&mut out);
            bg.push_sgr_bg(&mut out);
        }
        out.push('m');
        out
    }
}

/// Single grid cell in [`TermCellGrid`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermCell {
    pub text: String,
    pub display_width: u8,
    pub continuation: bool,
    pub style: TermCellStyle,
}

impl Default for TermCell {
    fn default() -> Self {
        Self {
            text: String::from(" "),
            display_width: 1,
            continuation: false,
            style: TermCellStyle::default(),
        }
    }
}

/// Contiguous same-style text run on a terminal row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermStyledRun {
    pub col: usize,
    pub width: usize,
    pub text: String,
    pub style: TermCellStyle,
}

/// Cell-space rectangle for partial redraw / dirty-region composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermRect {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// Structured 2D terminal cell surface carrying graphemes, display widths, and cell styles.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TermCellGrid {
    pub width: usize,
    pub height: usize,
    pub cells: Vec<TermCell>,
}

impl TermCellGrid {
    /// Allocate a blank grid filled with default-styled spaces.
    #[must_use]
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![TermCell::default(); width.saturating_mul(height)],
        }
    }

    /// Access cell at `(col, row)`.
    #[must_use]
    pub fn cell(&self, col: usize, row: usize) -> Option<&TermCell> {
        if col < self.width && row < self.height {
            self.cells.get(row * self.width + col)
        } else {
            None
        }
    }

    /// Mutable access to cell at `(col, row)`.
    pub fn cell_mut(&mut self, col: usize, row: usize) -> Option<&mut TermCell> {
        if col < self.width && row < self.height {
            self.cells.get_mut(row * self.width + col)
        } else {
            None
        }
    }

    /// Return coalesced styled runs for one row.
    #[must_use]
    pub fn row_runs(&self, row: usize) -> Vec<TermStyledRun> {
        if row >= self.height || self.width == 0 {
            return Vec::new();
        }
        let start = row * self.width;
        let slice = &self.cells[start..start + self.width];
        let mut runs: Vec<TermStyledRun> = Vec::new();
        let mut col = 0_usize;
        while col < slice.len() {
            let cell = &slice[col];
            if cell.continuation {
                col += 1;
                continue;
            }
            let cell_width = usize::from(cell.display_width).max(1);
            if let Some(last) = runs.last_mut()
                && last.style == cell.style
                && last.col + last.width == col
            {
                last.text.push_str(&cell.text);
                last.width += cell_width;
            } else {
                runs.push(TermStyledRun {
                    col,
                    width: cell_width,
                    text: cell.text.clone(),
                    style: cell.style,
                });
            }
            col += cell_width;
        }
        runs
    }

    /// Return coalesced styled runs for every row.
    #[must_use]
    pub fn styled_rows(&self) -> Vec<Vec<TermStyledRun>> {
        (0..self.height).map(|row| self.row_runs(row)).collect()
    }

    /// Serialize to plain text with guaranteed zero ANSI escape bytes (`\x1b`).
    #[must_use]
    pub fn to_plain_string(&self, trim_trailing_spaces: bool) -> String {
        let mut output = String::new();
        for row in 0..self.height {
            if row > 0 {
                output.push('\n');
            }
            let start = row * self.width;
            let slice = &self.cells[start..start + self.width];
            let mut line = String::new();
            for cell in slice {
                if !cell.continuation {
                    line.push_str(&cell.text);
                }
            }
            if trim_trailing_spaces {
                output.push_str(line.trim_end());
            } else {
                output.push_str(&line);
            }
        }
        output
    }

    /// Serialize to ANSI-styled string when `mode` is enabled, or plain text when disabled.
    ///
    /// Every styled span resets explicitly (`\x1b[0m`) on transition back to default or at end
    /// of line so styles can never bleed across cells or rows.
    #[must_use]
    pub fn to_ansi_string(&self, mode: TermColorMode, trim_trailing_spaces: bool) -> String {
        if !mode.is_enabled() {
            return self.to_plain_string(trim_trailing_spaces);
        }
        let mut output = String::new();
        for row in 0..self.height {
            if row > 0 {
                output.push('\n');
            }
            let start = row * self.width;
            let slice = &self.cells[start..start + self.width];
            let end_col = if trim_trailing_spaces {
                slice
                    .iter()
                    .rposition(|cell| {
                        cell.style.has_sgr()
                            || (!cell.continuation && !cell.text.chars().all(char::is_whitespace))
                    })
                    .map_or(0, |idx| {
                        let cell = &slice[idx];
                        if cell.continuation {
                            idx + 1
                        } else {
                            (idx + usize::from(cell.display_width).max(1)).min(self.width)
                        }
                    })
            } else {
                self.width
            };

            let mut active = TermCellStyle::default();
            for cell in &slice[..end_col] {
                if cell.continuation {
                    continue;
                }
                if !cell.style.same_sgr(&active) {
                    if active.has_sgr() {
                        output.push_str("\x1b[0m");
                    }
                    if cell.style.has_sgr() {
                        output.push_str(&cell.style.sgr_sequence());
                    }
                    active = cell.style;
                }
                output.push_str(&cell.text);
            }
            if active.has_sgr() {
                output.push_str("\x1b[0m");
            }
        }
        output
    }

    /// Apply a bounded partial redraw from `next` strictly within `dirty`.
    ///
    /// - Cells outside `dirty` remain untouched (no bleed into neighbors).
    /// - Wide graphemes straddling either boundary of `dirty` are cleared to default-styled
    ///   spaces so clipped wide glyphs and their styles cannot bleed or survive removal.
    /// - Removed content inside `dirty` is replaced with default-styled blank cells.
    pub fn apply_partial_redraw(&mut self, dirty: TermRect, next: &Self) {
        if self.width == 0 || self.height == 0 || dirty.width == 0 || dirty.height == 0 {
            return;
        }
        let x0 = dirty.x.min(self.width);
        let y0 = dirty.y.min(self.height);
        let x1 = dirty.x.saturating_add(dirty.width).min(self.width);
        let y1 = dirty.y.saturating_add(dirty.height).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        for row in y0..y1 {
            let row_base = row * self.width;
            // If `x0` lands on the continuation half of a wide grapheme starting at `x0 - 1`,
            // reset the broken leading cell so no orphaned wide glyph remains.
            if x0 > 0 && self.cells[row_base + x0].continuation {
                self.cells[row_base + x0 - 1] = TermCell::default();
            }
            // If `x1` lands on the continuation half of a wide grapheme starting at `x1 - 1`,
            // reset that trailing continuation cell so the old style does not survive outside.
            if x1 < self.width && self.cells[row_base + x1].continuation {
                self.cells[row_base + x1] = TermCell::default();
            }

            // Reset entire dirty span first so removed styles can never survive.
            for col in x0..x1 {
                self.cells[row_base + col] = TermCell::default();
            }

            // Copy strictly within [x0, x1) from `next`, clipping wide graphemes safely.
            let mut col = x0;
            while col < x1 {
                let Some(src) = next.cell(col, row) else {
                    col += 1;
                    continue;
                };
                if src.continuation {
                    // Leading half lived outside `dirty`; never copy a stray continuation style.
                    self.cells[row_base + col] = TermCell::default();
                    col += 1;
                    continue;
                }
                let span = usize::from(src.display_width).max(1);
                if col + span > x1 {
                    // Wide grapheme would cross the right edge of `dirty`: clip cleanly without
                    // bleeding either the glyph or its style into `x1`.
                    self.cells[row_base + col] = TermCell::default();
                    col += 1;
                    continue;
                }
                self.cells[row_base + col] = src.clone();
                if span == 2 {
                    self.cells[row_base + col + 1] = TermCell {
                        text: String::new(),
                        display_width: 0,
                        continuation: true,
                        style: src.style,
                    };
                }
                col += span;
            }
        }
    }
}

/// Classification of a terminal style diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TermStyleDiagnosticKind {
    /// Terminal color output is disabled (plain-text / ASCII target).
    ColorDisabled,
    /// Property is valid in CSS/SVG but has no terminal cell representation.
    UnsupportedProperty,
    /// Color property value could not be parsed into an sRGB color.
    InvalidColorValue,
}

/// Target-specific diagnostic explaining why a declared style property was not applied.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TermStyleDiagnostic {
    pub target: String,
    pub property: String,
    pub value: String,
    pub kind: TermStyleDiagnosticKind,
    pub message: String,
}

/// Pre-resolved per-element terminal styles for a single diagram render.
#[derive(Debug, Clone, Default)]
pub struct ResolvedDiagramStyles {
    pub color_mode: TermColorMode,
    nodes: Vec<ResolvedNodeTerminalStyle>,
    edges: Vec<ResolvedEdgeTerminalStyle>,
    clusters: Vec<ResolvedClusterTerminalStyle>,
    pub diagnostics: Vec<TermStyleDiagnostic>,
}

#[derive(Debug, Clone, Copy, Default)]
struct ResolvedNodeTerminalStyle {
    fill: Option<TermColor>,
    stroke: Option<TermColor>,
    text_color: Option<TermColor>,
    bold: bool,
    italic: bool,
    underline: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct ResolvedEdgeTerminalStyle {
    stroke: Option<TermColor>,
    label_color: Option<TermColor>,
    label_bg: Option<TermColor>,
    bold: bool,
    italic: bool,
    underline: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct ResolvedClusterTerminalStyle {
    fill: Option<TermColor>,
    stroke: Option<TermColor>,
    title_color: Option<TermColor>,
    bold: bool,
    italic: bool,
    underline: bool,
}

impl ResolvedDiagramStyles {
    /// Resolve `classDef`, `style`, and `linkStyle` directives from the shared diagram IR.
    #[must_use]
    pub fn from_ir(ir: &MermaidDiagramIr, color_mode: TermColorMode) -> Self {
        let mut diagnostics = BTreeSet::new();

        let nodes = (0..ir.nodes.len())
            .map(|node_idx| {
                let target_name = ir
                    .nodes
                    .get(node_idx)
                    .map_or_else(|| format!("node:{node_idx}"), |n| format!("node:{}", n.id));
                let props = ir.resolved_node_style(node_idx);
                resolve_node_props(&props, &target_name, color_mode, &mut diagnostics)
            })
            .collect();

        let edges = (0..ir.edges.len())
            .map(|edge_idx| {
                let target_name = format!("edge:{edge_idx}");
                let props = fm_layout::edge_labels::edge_label_style(ir, edge_idx);
                resolve_edge_props(&props, &target_name, color_mode, &mut diagnostics)
            })
            .collect();

        let clusters = (0..ir.clusters.len())
            .map(|cluster_idx| {
                let target_name = format!("cluster:{cluster_idx}");
                let props = merged_cluster_style(ir, cluster_idx);
                resolve_cluster_props(&props, &target_name, color_mode, &mut diagnostics)
            })
            .collect();

        Self {
            color_mode,
            nodes,
            edges,
            clusters,
            diagnostics: diagnostics.into_iter().collect(),
        }
    }

    #[must_use]
    pub fn node_fill_style(&self, node_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(node) = self.nodes.get(node_index) else {
            return TermCellStyle::default();
        };
        if node.fill.is_none() {
            return TermCellStyle::default();
        }
        TermCellStyle {
            fg: None,
            bg: node.fill,
            bold: false,
            italic: false,
            underline: false,
            source: TermStyleSource::NodeFill { node_index },
        }
    }

    #[must_use]
    pub fn node_border_style(&self, node_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(node) = self.nodes.get(node_index) else {
            return TermCellStyle::default();
        };
        if node.stroke.is_none() {
            return TermCellStyle::default();
        }
        TermCellStyle {
            fg: node.stroke,
            bg: None,
            bold: false,
            italic: false,
            underline: false,
            source: TermStyleSource::NodeBorder { node_index },
        }
    }

    #[must_use]
    pub fn node_label_style(&self, node_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(node) = self.nodes.get(node_index) else {
            return TermCellStyle::default();
        };
        let style = TermCellStyle {
            fg: node.text_color,
            bg: node.fill,
            bold: node.bold,
            italic: node.italic,
            underline: node.underline,
            source: TermStyleSource::NodeLabel { node_index },
        };
        if style.has_sgr() {
            style
        } else {
            TermCellStyle::default()
        }
    }

    #[must_use]
    pub fn edge_stroke_style(&self, edge_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(edge) = self.edges.get(edge_index) else {
            return TermCellStyle::default();
        };
        if edge.stroke.is_none() {
            return TermCellStyle::default();
        }
        TermCellStyle {
            fg: edge.stroke,
            bg: None,
            bold: false,
            italic: false,
            underline: false,
            source: TermStyleSource::EdgeStroke { edge_index },
        }
    }

    #[must_use]
    pub fn edge_label_style(&self, edge_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(edge) = self.edges.get(edge_index) else {
            return TermCellStyle::default();
        };
        let style = TermCellStyle {
            fg: edge.label_color,
            bg: edge.label_bg,
            bold: edge.bold,
            italic: edge.italic,
            underline: edge.underline,
            source: TermStyleSource::EdgeLabel { edge_index },
        };
        if style.has_sgr() {
            style
        } else {
            TermCellStyle::default()
        }
    }

    #[must_use]
    pub fn cluster_fill_style(&self, cluster_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(cluster) = self.clusters.get(cluster_index) else {
            return TermCellStyle::default();
        };
        if cluster.fill.is_none() {
            return TermCellStyle::default();
        }
        TermCellStyle {
            fg: None,
            bg: cluster.fill,
            bold: false,
            italic: false,
            underline: false,
            source: TermStyleSource::ClusterFill { cluster_index },
        }
    }

    #[must_use]
    pub fn cluster_border_style(&self, cluster_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(cluster) = self.clusters.get(cluster_index) else {
            return TermCellStyle::default();
        };
        if cluster.stroke.is_none() {
            return TermCellStyle::default();
        }
        TermCellStyle {
            fg: cluster.stroke,
            bg: None,
            bold: false,
            italic: false,
            underline: false,
            source: TermStyleSource::ClusterBorder { cluster_index },
        }
    }

    #[must_use]
    pub fn cluster_label_style(&self, cluster_index: usize) -> TermCellStyle {
        if !self.color_mode.is_enabled() {
            return TermCellStyle::default();
        }
        let Some(cluster) = self.clusters.get(cluster_index) else {
            return TermCellStyle::default();
        };
        let style = TermCellStyle {
            fg: cluster.title_color,
            bg: cluster.fill,
            bold: cluster.bold,
            italic: cluster.italic,
            underline: cluster.underline,
            source: TermStyleSource::ClusterLabel { cluster_index },
        };
        if style.has_sgr() {
            style
        } else {
            TermCellStyle::default()
        }
    }
}

fn merged_cluster_style(ir: &MermaidDiagramIr, cluster_index: usize) -> BTreeMap<String, String> {
    let mut merged = BTreeMap::new();
    for style_ref in &ir.style_refs {
        if let IrStyleTarget::Cluster(target) = style_ref.target
            && target == cluster_index
        {
            merged.extend(parse_style_string(&style_ref.style).properties);
        }
    }
    merged
}

fn resolve_node_props(
    props: &BTreeMap<String, String>,
    target: &str,
    mode: TermColorMode,
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
) -> ResolvedNodeTerminalStyle {
    let mut out = ResolvedNodeTerminalStyle::default();
    for (key, value) in props {
        match key.as_str() {
            "fill" => {
                out.fill = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "stroke" => {
                out.stroke = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "color" => {
                out.text_color = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "font-weight" => {
                apply_font_weight(value, mode, target, key, &mut out.bold, diagnostics);
            }
            "font-style" => {
                apply_font_style(value, mode, target, key, &mut out.italic, diagnostics);
            }
            "text-decoration" => {
                apply_text_decoration(value, mode, target, key, &mut out.underline, diagnostics);
            }
            // Already represented via thick/dotted box glyphs in renderer.rs.
            "stroke-width" | "stroke-dasharray" => {}
            _ => push_unsupported_diagnostic(diagnostics, target, key, value),
        }
    }
    out
}

fn resolve_edge_props(
    props: &BTreeMap<String, String>,
    target: &str,
    mode: TermColorMode,
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
) -> ResolvedEdgeTerminalStyle {
    let mut out = ResolvedEdgeTerminalStyle::default();
    for (key, value) in props {
        match key.as_str() {
            "stroke" => {
                out.stroke = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "color" => {
                out.label_color = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "fill" => {
                out.label_bg = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "font-weight" => {
                apply_font_weight(value, mode, target, key, &mut out.bold, diagnostics);
            }
            "font-style" => {
                apply_font_style(value, mode, target, key, &mut out.italic, diagnostics);
            }
            "text-decoration" => {
                apply_text_decoration(value, mode, target, key, &mut out.underline, diagnostics);
            }
            "stroke-width" | "stroke-dasharray" => {}
            _ => push_unsupported_diagnostic(diagnostics, target, key, value),
        }
    }
    out
}

fn resolve_cluster_props(
    props: &BTreeMap<String, String>,
    target: &str,
    mode: TermColorMode,
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
) -> ResolvedClusterTerminalStyle {
    let mut out = ResolvedClusterTerminalStyle::default();
    for (key, value) in props {
        match key.as_str() {
            "fill" => {
                out.fill = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "stroke" => {
                out.stroke = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "color" => {
                out.title_color = resolve_color_prop(target, key, value, mode, diagnostics);
            }
            "font-weight" => {
                apply_font_weight(value, mode, target, key, &mut out.bold, diagnostics);
            }
            "font-style" => {
                apply_font_style(value, mode, target, key, &mut out.italic, diagnostics);
            }
            "text-decoration" => {
                apply_text_decoration(value, mode, target, key, &mut out.underline, diagnostics);
            }
            "stroke-width" | "stroke-dasharray" => {}
            _ => push_unsupported_diagnostic(diagnostics, target, key, value),
        }
    }
    out
}

fn resolve_color_prop(
    target: &str,
    key: &str,
    value: &str,
    mode: TermColorMode,
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
) -> Option<TermColor> {
    let Some(parsed) = parse_css_color(value) else {
        diagnostics.insert(TermStyleDiagnostic {
            target: target.to_owned(),
            property: key.to_owned(),
            value: value.to_owned(),
            kind: TermStyleDiagnosticKind::InvalidColorValue,
            message: format!("terminal renderer ignored unparseable `{key}:{value}` on {target}"),
        });
        return None;
    };
    match parsed {
        TermParsedColor::Transparent => None,
        TermParsedColor::Rgb(rgb) => {
            if !mode.is_enabled() {
                diagnostics.insert(TermStyleDiagnostic {
                    target: target.to_owned(),
                    property: key.to_owned(),
                    value: value.to_owned(),
                    kind: TermStyleDiagnosticKind::ColorDisabled,
                    message: format!(
                        "terminal color output is disabled; `{key}:{value}` on {target} was not painted"
                    ),
                });
                None
            } else {
                TermColor::quantize(rgb, mode)
            }
        }
    }
}

fn apply_font_weight(
    value: &str,
    mode: TermColorMode,
    target: &str,
    key: &str,
    bold: &mut bool,
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
) {
    let lower = value.trim().to_ascii_lowercase();
    let wants_bold = matches!(
        lower.as_str(),
        "bold" | "bolder" | "600" | "700" | "800" | "900"
    );
    if wants_bold {
        if mode.is_enabled() {
            *bold = true;
        } else {
            diagnostics.insert(TermStyleDiagnostic {
                target: target.to_owned(),
                property: key.to_owned(),
                value: value.to_owned(),
                kind: TermStyleDiagnosticKind::ColorDisabled,
                message: format!(
                    "terminal style output is disabled; `{key}:{value}` on {target} was not applied"
                ),
            });
        }
    } else if !matches!(
        lower.as_str(),
        "normal" | "lighter" | "100" | "200" | "300" | "400" | "500"
    ) {
        push_unsupported_diagnostic(diagnostics, target, key, value);
    }
}

fn apply_font_style(
    value: &str,
    mode: TermColorMode,
    target: &str,
    key: &str,
    italic: &mut bool,
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
) {
    let lower = value.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "italic" | "oblique") {
        if mode.is_enabled() {
            *italic = true;
        } else {
            diagnostics.insert(TermStyleDiagnostic {
                target: target.to_owned(),
                property: key.to_owned(),
                value: value.to_owned(),
                kind: TermStyleDiagnosticKind::ColorDisabled,
                message: format!(
                    "terminal style output is disabled; `{key}:{value}` on {target} was not applied"
                ),
            });
        }
    } else if lower != "normal" {
        push_unsupported_diagnostic(diagnostics, target, key, value);
    }
}

fn apply_text_decoration(
    value: &str,
    mode: TermColorMode,
    target: &str,
    key: &str,
    underline: &mut bool,
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
) {
    let lower = value.trim().to_ascii_lowercase();
    if lower.split_ascii_whitespace().any(|tok| tok == "underline") {
        if mode.is_enabled() {
            *underline = true;
        } else {
            diagnostics.insert(TermStyleDiagnostic {
                target: target.to_owned(),
                property: key.to_owned(),
                value: value.to_owned(),
                kind: TermStyleDiagnosticKind::ColorDisabled,
                message: format!(
                    "terminal style output is disabled; `{key}:{value}` on {target} was not applied"
                ),
            });
        }
    } else if lower != "none" {
        push_unsupported_diagnostic(diagnostics, target, key, value);
    }
}

fn push_unsupported_diagnostic(
    diagnostics: &mut BTreeSet<TermStyleDiagnostic>,
    target: &str,
    key: &str,
    value: &str,
) {
    diagnostics.insert(TermStyleDiagnostic {
        target: target.to_owned(),
        property: key.to_owned(),
        value: value.to_owned(),
        kind: TermStyleDiagnosticKind::UnsupportedProperty,
        message: format!(
            "terminal cells cannot represent `{key}:{value}` on {target}; property ignored"
        ),
    });
}

/// Parse a CSS color expression into an sRGB color or transparency.
///
/// Accepts `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`, CSS named colors via
/// [`fm_core::css_named_color_rgb`], `rgb()`/`rgba()`, `hsl()`/`hsla()`, and `transparent`/`none`.
#[must_use]
pub fn parse_css_color(value: &str) -> Option<TermParsedColor> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "transparent" | "none") {
        return Some(TermParsedColor::Transparent);
    }
    if let Some([r, g, b]) = fm_core::css_named_color_rgb(&lower) {
        return Some(TermParsedColor::Rgb(TermRgb::new(r, g, b)));
    }
    if let Some(hex) = lower.strip_prefix('#') {
        return parse_hex_color(hex);
    }
    let (function, arguments) = lower.split_once('(')?;
    if !matches!(function, "rgb" | "rgba" | "hsl" | "hsla") {
        return None;
    }
    let arguments = arguments.strip_suffix(')')?;
    let legacy = arguments.contains(',');
    let (components, alpha) = parse_color_fn_args(arguments, legacy)?;
    let alpha_val = match alpha {
        Some(raw) => parse_number_or_pct(raw, 1.0)?,
        None => 1.0,
    }
    .clamp(0.0, 1.0);
    if alpha_val <= 0.0 {
        return Some(TermParsedColor::Transparent);
    }
    let rgb = if matches!(function, "rgb" | "rgba") {
        if legacy
            && components
                .iter()
                .any(|c| c.ends_with('%') != components[0].ends_with('%'))
        {
            return None;
        }
        [
            parse_number_or_pct(components[0], 255.0)?,
            parse_number_or_pct(components[1], 255.0)?,
            parse_number_or_pct(components[2], 255.0)?,
        ]
    } else {
        if legacy && components[1..].iter().any(|c| !c.ends_with('%')) {
            return None;
        }
        let hue = parse_hue_degrees(components[0])?;
        let sat = parse_number_or_pct(components[1], 100.0)?.clamp(0.0, 1.0);
        let light = parse_number_or_pct(components[2], 100.0)?.clamp(0.0, 1.0);
        let amp = sat * light.min(1.0 - light);
        let channel = |offset: f64| {
            let sector = (hue / 30.0 + offset) % 12.0;
            light - amp * (sector - 3.0).min(9.0 - sector).clamp(-1.0, 1.0)
        };
        [channel(0.0), channel(8.0), channel(4.0)]
    };
    let [r, g, b] = rgb.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8);
    Some(TermParsedColor::Rgb(TermRgb::new(r, g, b)))
}

fn parse_hex_color(hex: &str) -> Option<TermParsedColor> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let expand = |i: usize| -> Option<u8> {
        let d = u8::from_str_radix(hex.get(i..i + 1)?, 16).ok()?;
        Some((d << 4) | d)
    };
    let pair = |i: usize| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok();
    let [r, g, b, a] = match hex.len() {
        3 => [expand(0)?, expand(1)?, expand(2)?, 255],
        4 => [expand(0)?, expand(1)?, expand(2)?, expand(3)?],
        6 => [pair(0)?, pair(2)?, pair(4)?, 255],
        8 => [pair(0)?, pair(2)?, pair(4)?, pair(6)?],
        _ => return None,
    };
    if a == 0 {
        Some(TermParsedColor::Transparent)
    } else {
        Some(TermParsedColor::Rgb(TermRgb::new(r, g, b)))
    }
}

fn parse_color_fn_args(arguments: &str, legacy: bool) -> Option<([&str; 3], Option<&str>)> {
    if legacy {
        let mut fields = arguments.split(',').map(str::trim);
        let components = [fields.next()?, fields.next()?, fields.next()?];
        let alpha = fields.next();
        return fields.next().is_none().then_some((components, alpha));
    }
    let mut parts = arguments.split('/');
    let mut fields = parts.next()?.split_ascii_whitespace();
    let components = [fields.next()?, fields.next()?, fields.next()?];
    if fields.next().is_some() {
        return None;
    }
    let alpha = parts.next().map(str::trim);
    parts.next().is_none().then_some((components, alpha))
}

fn parse_number_or_pct(value: &str, scale: f64) -> Option<f64> {
    if let Some(num) = value.strip_suffix('%') {
        Some(parse_css_number(num)? / 100.0)
    } else {
        Some(parse_css_number(value)? / scale)
    }
}

fn parse_css_number(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    trimmed.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn parse_hue_degrees(value: &str) -> Option<f64> {
    for (suffix, period) in [
        ("grad", 400.0),
        ("deg", 360.0),
        ("rad", std::f64::consts::TAU),
        ("turn", 1.0),
    ] {
        if let Some(num) = value.strip_suffix(suffix) {
            return Some(parse_css_number(num)?.rem_euclid(period) / period * 360.0);
        }
    }
    Some(parse_css_number(value)?.rem_euclid(360.0))
}

/// Strip ANSI CSI SGR escape sequences from a string (useful for verifying geometry parity).
#[must_use]
pub fn strip_ansi_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            let _ = chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Compose a complete [`TermCellGrid`] from a character grid, per-cell style grid, and staged labels.
///
/// Wide graphemes occupy their measured display columns without bleeding across row bounds or
/// shifting later columns.
pub(crate) fn compose_styled_cell_grid(
    grid: &[Vec<char>],
    style_grid: &[Vec<TermCellStyle>],
    labels: &[(usize, usize, usize, &str, TermCellStyle, bool)],
) -> TermCellGrid {
    let height = grid.len();
    let width = grid.first().map_or(0, Vec::len);
    let mut surface = TermCellGrid::new(width, height);
    if width == 0 || height == 0 {
        return surface;
    }

    for row in 0..height {
        let base = row * width;
        for col in 0..width {
            let ch = grid[row].get(col).copied().unwrap_or(' ');
            let style = style_grid
                .get(row)
                .and_then(|r| r.get(col))
                .copied()
                .unwrap_or_default();
            surface.cells[base + col] = TermCell {
                text: ch.to_string(),
                display_width: 1,
                continuation: false,
                style,
            };
        }

        let mut runs: Vec<(usize, &str, TermCellStyle)> = labels
            .iter()
            .filter_map(
                |&(label_x, label_y, label_width, text, style, require_clear)| {
                    if label_y != row {
                        return None;
                    }
                    let text_w = text.width();
                    let col = label_x + label_width.saturating_sub(text_w) / 2;
                    let cells = grid[row].get(col..col + text_w)?;
                    let is_clear = cells
                        .iter()
                        .copied()
                        .all(|ch| ch == ' ' || ch == '\u{2800}');
                    (!require_clear || is_clear).then_some((col, text, style))
                },
            )
            .collect();
        runs.sort_by_key(|(col, _, _)| *col);

        let mut cursor = 0_usize;
        for (col, text, label_style) in runs {
            if col < cursor {
                continue;
            }
            let mut cur_col = col;
            let mut last_primary: Option<usize> = None;
            for grapheme in text.graphemes(true) {
                let gw = grapheme.width();
                if gw == 0 {
                    if let Some(prev) = last_primary {
                        surface.cells[base + prev].text.push_str(grapheme);
                    }
                    continue;
                }
                if cur_col + gw > width {
                    // Clip cleanly without leaking style or shifting later columns.
                    if cur_col < width {
                        surface.cells[base + cur_col] = TermCell::default();
                    }
                    break;
                }
                let underlying_bg =
                    style_grid
                        .get(row)
                        .and_then(|r| r.get(cur_col))
                        .and_then(|s| match s.source {
                            TermStyleSource::NodeFill { .. }
                            | TermStyleSource::ClusterFill { .. } => s.bg,
                            _ => None,
                        });
                let cell_style = if label_style.has_sgr() {
                    TermCellStyle {
                        bg: label_style.bg.or(underlying_bg),
                        ..label_style
                    }
                } else if let Some(bg) = underlying_bg {
                    let underlying = style_grid[row][cur_col];
                    TermCellStyle {
                        fg: None,
                        bg: Some(bg),
                        bold: false,
                        italic: false,
                        underline: false,
                        source: underlying.source,
                    }
                } else {
                    TermCellStyle::default()
                };

                surface.cells[base + cur_col] = TermCell {
                    text: grapheme.to_owned(),
                    display_width: gw as u8,
                    continuation: false,
                    style: cell_style,
                };
                last_primary = Some(cur_col);
                if gw == 2 {
                    surface.cells[base + cur_col + 1] = TermCell {
                        text: String::new(),
                        display_width: 0,
                        continuation: true,
                        style: cell_style,
                    };
                }
                cur_col += gw;
            }
            cursor = cur_col;
        }
    }

    surface
}

/// Build a plain unstyled [`TermCellGrid`] from an already-rendered multiline plain string
/// (used by specialized chart renderers such as pie/xychart/sankey).
pub(crate) fn plain_cell_grid_from_string(
    output: &str,
    width: usize,
    height: usize,
) -> TermCellGrid {
    let mut surface = TermCellGrid::new(width, height);
    if width == 0 || height == 0 {
        return surface;
    }
    for (row, line) in output.split('\n').take(height).enumerate() {
        let base = row * width;
        let mut col = 0_usize;
        let mut last_primary: Option<usize> = None;
        for grapheme in line.graphemes(true) {
            let gw = grapheme.width();
            if gw == 0 {
                if let Some(prev) = last_primary {
                    surface.cells[base + prev].text.push_str(grapheme);
                }
                continue;
            }
            if col + gw > width {
                break;
            }
            surface.cells[base + col] = TermCell {
                text: grapheme.to_owned(),
                display_width: gw as u8,
                continuation: false,
                style: TermCellStyle::default(),
            };
            last_primary = Some(col);
            if gw == 2 {
                surface.cells[base + col + 1] = TermCell {
                    text: String::new(),
                    display_width: 0,
                    continuation: true,
                    style: TermCellStyle::default(),
                };
            }
            col += gw;
        }
    }
    surface
}
