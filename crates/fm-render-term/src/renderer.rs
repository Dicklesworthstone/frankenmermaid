//! Core terminal diagram renderer.

use fm_core::{
    ArrowType, GanttTaskType, GraphDirection, MermaidDiagramIr, MermaidRenderMode, MermaidTier,
    NodeShape,
};
use fm_layout::{
    DiagramLayout, LayoutClusterBox, LayoutEdgePath, LayoutNodeBox, MarkerKind, layout_diagram,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::canvas::{Canvas, RasterLine};
use crate::config::{ResolvedConfig, TermRenderConfig};
use crate::glyphs::{BoxGlyphs, ClusterGlyphs, EdgeGlyphs};
use crate::style::{
    ResolvedDiagramStyles, TermCellGrid, TermCellStyle, TermStyleDiagnostic, TermStyledRun,
    compose_styled_cell_grid, plain_cell_grid_from_string,
};
use crate::transform::TermTransform;

/// Result of terminal rendering.
#[derive(Debug, Clone)]
pub struct TermRenderResult {
    /// Rendered string output (plain text when color is disabled; ANSI SGR encoded when enabled).
    pub output: String,
    /// Number of cells wide.
    pub width: usize,
    /// Number of cells tall.
    pub height: usize,
    /// Effective tier used.
    pub tier: MermaidTier,
    /// Render mode used.
    pub render_mode: MermaidRenderMode,
    /// Node count.
    pub node_count: usize,
    /// Edge count.
    pub edge_count: usize,
    /// How many of those nodes left no box on the canvas at all.
    ///
    /// A terminal is a fixed grid, so a diagram taller or wider than the viewport cannot draw every
    /// node: boxes land on the same cells and each one overwrites the one before it. That is a
    /// legitimate response to an impossible viewport — what is not legitimate is doing it silently.
    /// `node_count` keeps meaning "nodes the layout produced"; this is the number of them the reader
    /// cannot see, so a caller can warn instead of presenting a clean, plausible, incomplete
    /// diagram. Zero whenever the diagram fits.
    pub occluded_node_count: usize,
    /// Requested graph-edge captions that could not fit without hiding protected content.
    /// A paired route callout counts as one visible caption. Intentionally hidden labels do not
    /// contribute to this count.
    pub occluded_edge_label_count: usize,
    /// Layout-quality metrics shown by the optional debug overlay.
    ///
    /// `None` is the default so existing callers and byte snapshots do not pay for diagnostics.
    pub debug_metrics: Option<TermDebugMetrics>,
    /// Cell-level surface with per-cell graphemes, display widths, and resolved styles.
    pub cells: TermCellGrid,
    /// Coalesced per-row styled runs derived from [`Self::cells`].
    pub styled_rows: Vec<Vec<TermStyledRun>>,
    /// Targeted terminal-specific diagnostics for dropped or unsupported author style properties.
    pub style_diagnostics: Vec<TermStyleDiagnostic>,
}

/// Deterministic layout-quality metrics for the terminal debug panel.
///
/// `symmetry_permille` measures horizontal center-of-mass balance: 1000 is perfectly balanced
/// around the layout center and 0 is maximally one-sided. It is intentionally dimensionless so the
/// value is stable across terminal sizes and render modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermDebugMetrics {
    pub crossings: usize,
    pub bends: usize,
    pub symmetry_permille: u16,
    pub nodes: usize,
    pub edges: usize,
    pub ranks: usize,
    pub cycles: usize,
}

impl TermDebugMetrics {
    fn from_layout(ir: &MermaidDiagramIr, layout: &DiagramLayout) -> Self {
        let bends = layout
            .edges
            .iter()
            .filter(|edge| !edge.bundled && !is_invisible_edge(ir, edge))
            .map(|edge| edge.points.len().saturating_sub(2))
            .sum();
        let ranks = layout
            .nodes
            .iter()
            .map(|node| node.rank + 1)
            .max()
            .unwrap_or(0);
        Self {
            crossings: layout.stats.crossing_count,
            bends,
            symmetry_permille: horizontal_symmetry_permille(layout),
            nodes: layout.nodes.len(),
            edges: layout.edges.len(),
            ranks,
            cycles: layout.stats.cycle_count,
        }
    }
}

fn horizontal_symmetry_permille(layout: &DiagramLayout) -> u16 {
    let center = f64::from(layout.bounds.x) + f64::from(layout.bounds.width) / 2.0;
    if !center.is_finite() || !layout.bounds.width.is_finite() || layout.bounds.width <= 0.0 {
        return 1000;
    }

    let mut left = 0.0_f64;
    let mut right = 0.0_f64;
    for node in &layout.nodes {
        let node_center = f64::from(node.bounds.x) + f64::from(node.bounds.width) / 2.0;
        if !node_center.is_finite() {
            continue;
        }
        let offset = node_center - center;
        if offset < 0.0 {
            left += -offset;
        } else {
            right += offset;
        }
    }
    let total = left + right;
    if !total.is_finite() || total <= f64::EPSILON {
        return 1000;
    }
    let score = (1.0 - (left - right).abs() / total).clamp(0.0, 1.0);
    (score * 1000.0).round() as u16
}

fn overlay_debug_panel(
    output: &mut String,
    width: usize,
    height: usize,
    metrics: TermDebugMetrics,
) {
    if width == 0 || height == 0 {
        return;
    }
    let lines: Vec<String> = output.split('\n').take(height).map(str::to_owned).collect();

    let labels = [
        "[layout debug]".to_string(),
        format!(
            "crossings={} bends={} symmetry={}/1000",
            metrics.crossings, metrics.bends, metrics.symmetry_permille
        ),
        format!(
            "nodes={} edges={} ranks={} cycles={}",
            metrics.nodes, metrics.edges, metrics.ranks, metrics.cycles
        ),
    ];
    output.clear();
    for row in 0..height {
        if row > 0 {
            output.push('\n');
        }
        let mut line: String = labels
            .get(row)
            .map_or_else(String::new, |label| label.chars().take(width).collect());
        let prefix_width = line.width();
        let mut column = 0;
        for grapheme in lines.get(row).map_or("", String::as_str).graphemes(true) {
            let end = column + grapheme.width();
            if end > width {
                break;
            }
            if column >= prefix_width {
                line.push_str(grapheme);
            } else if end > prefix_width {
                // Erase a glyph crossed by the panel boundary without shifting later columns.
                line.push_str(&" ".repeat(end - prefix_width));
            }
            column = end;
        }
        output.push_str(line.trim_end_matches(' '));
    }
}

/// Count nodes whose box is completely covered by nodes drawn after them.
///
/// Works in CELL space, so it is independent of which render mode produced the output: both modes
/// map layout coordinates onto the same `cell_width` x `cell_height` grid via `scale_x`/`scale_y`.
///
/// Draw order is significant and runs FORWARD, so a later node overwrites an earlier one. This walks
/// the nodes in REVERSE and marks the cells each one claims; a node all of whose cells are already
/// claimed by a later node has been painted over entirely and is invisible to the reader. A node
/// that is merely clipped, or partly overlapped, still shows and is not counted — the count is
/// deliberately conservative, because an over-count would cry wolf on a diagram that renders fine.
fn count_occluded_nodes(
    nodes: &[fm_layout::LayoutNodeBox],
    scale_x: f32,
    scale_y: f32,
    cell_width: usize,
    cell_height: usize,
) -> usize {
    if cell_width == 0 || cell_height == 0 {
        return 0;
    }
    let mut claimed = vec![false; cell_width * cell_height];
    let mut occluded = 0;

    for node in nodes.iter().rev() {
        let x0 = (node.bounds.x * scale_x).floor().max(0.0) as usize;
        let y0 = (node.bounds.y * scale_y).floor().max(0.0) as usize;
        let x1 = (((node.bounds.x + node.bounds.width) * scale_x)
            .ceil()
            .max(0.0) as usize)
            .min(cell_width);
        let y1 = (((node.bounds.y + node.bounds.height) * scale_y)
            .ceil()
            .max(0.0) as usize)
            .min(cell_height);

        // Entirely off-canvas: nothing was drawn, so the reader cannot see it either.
        if x0 >= cell_width || y0 >= cell_height || x0 >= x1 || y0 >= y1 {
            occluded += 1;
            continue;
        }

        let mut all_claimed = true;
        for y in y0..y1 {
            for x in x0..x1 {
                if !claimed[y * cell_width + x] {
                    all_claimed = false;
                    claimed[y * cell_width + x] = true;
                }
            }
        }
        if all_claimed {
            occluded += 1;
        }
    }
    occluded
}

/// Terminal diagram renderer.
pub struct TermRenderer {
    config: ResolvedConfig,
    highlighted_nodes: Option<Vec<usize>>,
    box_glyphs: BoxGlyphs,
    edge_glyphs: EdgeGlyphs,
    cluster_glyphs: ClusterGlyphs,
}

#[inline]
fn compact_label_width(line: &str) -> usize {
    line.width()
}

/// Most connectors are already polylines. Allocate samples only for a routed graph bend.
fn painted_route<'a>(
    ir: &MermaidDiagramIr,
    path: &'a LayoutEdgePath,
) -> std::borrow::Cow<'a, LayoutEdgePath> {
    if path
        .points
        .iter()
        .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        let mut rendered = path.clone();
        rendered.points.clear();
        return std::borrow::Cow::Owned(rendered);
    }
    if path.points.len() > 2 && fm_layout::edge_paths::edge_uses_smoothed_path(ir, path.edge_index)
    {
        std::borrow::Cow::Owned(fm_layout::edge_labels::rendered_edge_route(ir, path))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// A `~~~` link shapes the layout and is never drawn, nor is its label.
fn is_invisible_edge(ir: &MermaidDiagramIr, edge_path: &fm_layout::LayoutEdgePath) -> bool {
    ir.edges
        .get(edge_path.edge_index)
        .is_some_and(|edge| edge.arrow == ArrowType::Invisible)
}

/// Keep branch order from the sequence timeline, including note-only and empty operands.
/// Older supplied layouts can omit `branch_tops`; their first message remains a useful fallback.
fn sequence_fragment_branches<'a>(
    ir: &'a MermaidDiagramIr,
    layout: &DiagramLayout,
    fragment_index: usize,
) -> Vec<(f32, &'a str)> {
    let Some(fragment) = layout.extensions.sequence_fragments.get(fragment_index) else {
        return Vec::new();
    };
    let Some(source) = ir
        .sequence_meta
        .as_ref()
        .and_then(|meta| meta.fragments.get(fragment_index))
    else {
        return Vec::new();
    };
    let message_y = |edge_index| {
        layout
            .edges
            .iter()
            .find(|edge| edge.edge_index == edge_index)
            .and_then(|edge| edge.points.first())
            .map(|point| point.y)
    };
    let lead = message_y(source.start_edge)
        .map(|y| y - fragment.bounds.y)
        .unwrap_or(0.0);
    source
        .alternatives
        .iter()
        .enumerate()
        .filter_map(|(index, alternative)| {
            let y = fragment
                .branch_tops
                .get(index)
                .copied()
                .or_else(|| message_y(alternative.start_edge).map(|y| y - lead))?;
            (y.is_finite()
                && y >= fragment.bounds.y
                && y <= fragment.bounds.y + fragment.bounds.height)
                .then_some((y, alternative.label.as_str()))
        })
        .collect()
}

fn sequence_fragment_keyword(kind: fm_core::FragmentKind) -> Option<&'static str> {
    match kind {
        fm_core::FragmentKind::Loop => Some("loop"),
        fm_core::FragmentKind::Alt => Some("alt"),
        fm_core::FragmentKind::Opt => Some("opt"),
        fm_core::FragmentKind::Par => Some("par"),
        fm_core::FragmentKind::Critical => Some("critical"),
        fm_core::FragmentKind::Break => Some("break"),
        fm_core::FragmentKind::Rect => None,
    }
}

fn sequence_alternative_keyword(kind: fm_core::FragmentKind) -> &'static str {
    match kind {
        fm_core::FragmentKind::Par => "and",
        fm_core::FragmentKind::Critical => "option",
        _ => "else",
    }
}

/// Fit the complete layout rectangle onto the terminal, including annotations outside the
/// graph's node bounds. Translate a private copy before either raster path quantizes coordinates:
/// clamping a negative note to column zero loses its relation to the state it annotates, while
/// skipping that note's outline hides authored content even when the viewport has room.
fn layout_at_origin(layout: &DiagramLayout) -> Option<DiagramLayout> {
    let (origin_x, origin_y) = (layout.bounds.x, layout.bounds.y);
    if (origin_x == 0.0 && origin_y == 0.0) || !origin_x.is_finite() || !origin_y.is_finite() {
        return None;
    }
    let shift = |rect: &mut fm_layout::LayoutRect| {
        rect.x -= origin_x;
        rect.y -= origin_y;
    };
    let shift_point = |point: &mut fm_layout::LayoutPoint| {
        point.x -= origin_x;
        point.y -= origin_y;
    };
    let mut shifted = layout.clone();
    for node in shifted
        .nodes
        .iter_mut()
        .chain(&mut shifted.extensions.sequence_mirror_headers)
    {
        shift(&mut node.bounds);
    }
    for cluster in &mut shifted.clusters {
        shift(&mut cluster.bounds);
    }
    for cluster in &mut shifted.cycle_clusters {
        shift(&mut cluster.bounds);
    }
    for edge in &mut shifted.edges {
        for point in &mut edge.points {
            shift_point(point);
        }
    }
    for band in &mut shifted.extensions.bands {
        shift(&mut band.bounds);
    }
    if let Some(journey) = &mut shifted.extensions.journey {
        for row in journey.title.iter_mut().chain(&mut journey.legend) {
            shift(&mut row.bounds);
        }
        for step in &mut journey.steps {
            for row in &mut step.rows {
                shift(&mut row.bounds);
            }
        }
    }
    for tile in &mut shifted.extensions.treemap_tiles {
        shift(&mut tile.bounds);
    }
    if let Some(radar) = &mut shifted.extensions.radar {
        shift_point(&mut radar.center);
        for axis in &mut radar.axes {
            shift_point(&mut axis.tip);
            shift_point(&mut axis.label_anchor);
        }
        for curve in &mut radar.curves {
            for point in &mut curve.points {
                shift_point(point);
            }
        }
    }
    for tick in &mut shifted.extensions.axis_ticks {
        tick.position -= origin_x;
    }
    for axis in &mut shifted.extensions.gantt_axis_rows {
        axis.y -= origin_y;
    }
    if let Some(axis) = &mut shifted.extensions.gantt_day_axis {
        axis.origin_x -= origin_x;
    }
    for label in &mut shifted.extensions.gantt_task_labels {
        label.x -= origin_x;
    }
    for divider in &mut shifted.extensions.cluster_dividers {
        shift_point(&mut divider.start);
        shift_point(&mut divider.end);
    }
    for continuation in &mut shifted.extensions.packet_field_continuations {
        shift(&mut continuation.bounds);
    }
    for note in &mut shifted.extensions.state_notes {
        shift(&mut note.bounds);
        shift_point(&mut note.leader_start);
        shift_point(&mut note.leader_end);
    }
    for activation in &mut shifted.extensions.activation_bars {
        shift(&mut activation.bounds);
    }
    for note in &mut shifted.extensions.sequence_notes {
        shift(&mut note.bounds);
    }
    for message in &mut shifted.extensions.sequence_messages {
        shift(&mut message.bounds);
    }
    for fragment in &mut shifted.extensions.sequence_fragments {
        shift(&mut fragment.bounds);
        for y in &mut fragment.branch_tops {
            *y -= origin_y;
        }
        for caption in &mut fragment.captions {
            shift(&mut caption.bounds);
        }
    }
    for marker in &mut shifted.extensions.sequence_lifecycle_markers {
        shift_point(&mut marker.center);
    }
    for region in &mut shifted.dirty_regions {
        shift(region);
    }
    shift(&mut shifted.bounds);
    Some(shifted)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeStroke {
    Hidden,
    Solid,
    Dotted,
    Thick,
    ThickDotted,
}

/// Relative position within the dash cycle, retained when a bend changes raster cadence.
#[derive(Default)]
struct EdgeDashPhase {
    offset: u128,
    period: u128,
}

impl EdgeDashPhase {
    fn advance(&mut self, steps: u128, period: u128) -> u128 {
        // Only a fresh phase has `self.period == 0`, and its `offset` is 0 too: this is the sole
        // writer, it always stores a nonzero `period` (zero would already panic in `steps % period`)
        // and keeps `offset < period`. So the product is 0 there and `checked_div` yields the same 0.
        let offset = (self.offset * period).checked_div(self.period).unwrap_or(0);
        self.offset = (offset + steps % period) % period;
        self.period = period;
        offset
    }
}

impl EdgeStroke {
    const fn with_dashes(self, dashed: bool) -> Self {
        if matches!(self, Self::Hidden) {
            return Self::Hidden;
        }
        Self::from_weight_and_dashes(matches!(self, Self::Thick | Self::ThickDotted), dashed)
    }

    const fn from_weight_and_dashes(thick: bool, dashed: bool) -> Self {
        match (thick, dashed) {
            (false, false) => Self::Solid,
            (false, true) => Self::Dotted,
            (true, false) => Self::Thick,
            (true, true) => Self::ThickDotted,
        }
    }
}

const fn arrow_stroke(arrow: ArrowType) -> EdgeStroke {
    match arrow {
        ArrowType::Invisible => EdgeStroke::Hidden,
        ArrowType::ThickLine
        | ArrowType::ThickArrow
        | ArrowType::DoubleThickArrow
        | ArrowType::ThickCircle
        | ArrowType::ThickCross
        | ArrowType::ThickCircleBoth
        | ArrowType::ThickCrossBoth => EdgeStroke::Thick,
        ArrowType::DottedLine
        | ArrowType::DottedArrow
        | ArrowType::DottedOpenArrow
        | ArrowType::DoubleDottedArrow
        | ArrowType::DottedCircle
        | ArrowType::DottedCross
        | ArrowType::DottedCircleBoth
        | ArrowType::DottedCrossBoth
        | ArrowType::HalfArrowTopDotted
        | ArrowType::HalfArrowBottomDotted
        | ArrowType::HalfArrowTopReverseDotted
        | ArrowType::HalfArrowBottomReverseDotted
        | ArrowType::StickArrowTopDotted
        | ArrowType::StickArrowBottomDotted
        | ArrowType::StickArrowTopReverseDotted
        | ArrowType::StickArrowBottomReverseDotted => EdgeStroke::Dotted,
        _ => EdgeStroke::Solid,
    }
}

pub(super) fn edge_has_hidden_stroke(ir: &MermaidDiagramIr, path: &LayoutEdgePath) -> bool {
    edge_stroke(ir, path) == EdgeStroke::Hidden
}

fn edge_stroke(ir: &MermaidDiagramIr, path: &LayoutEdgePath) -> EdgeStroke {
    let Some(edge) = ir.edges.get(path.edge_index) else {
        return EdgeStroke::Solid;
    };
    if edge.arrow == ArrowType::Invisible {
        return EdgeStroke::Hidden;
    }
    let base = if let Some(notation) = edge.er_notation() {
        if notation.contains("..") {
            EdgeStroke::Dotted
        } else {
            EdgeStroke::Solid
        }
    } else if fm_layout::edge_uses_feedback_marker(edge, path.reversed) {
        arrow_stroke(edge.arrow).with_dashes(true)
    } else {
        arrow_stroke(edge.arrow)
    };

    // Class realization, dotted aggregation and lollipop relations carry their line type in
    // inline_style while ArrowType carries their endpoint symbol. Consume the same cascade as
    // the vector renderers so link defaults, edge classes and explicit solid overrides agree.
    if edge.inline_style.is_none() && ir.style_refs.is_empty() {
        return base;
    }
    let style = fm_layout::edge_labels::edge_label_style(ir, path.edge_index);
    let width = style.get("stroke-width").and_then(|value| {
        let value = value.trim();
        value
            .strip_suffix("px")
            .unwrap_or(value)
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|width| width.is_finite() && *width >= 0.0)
    });
    if width == Some(0.0)
        || fm_layout::scene_style_opacity(&style, "stroke-opacity") == 0.0
        || style.get("stroke").is_some_and(|value| {
            let color = value.trim();
            color.eq_ignore_ascii_case("none") || color.eq_ignore_ascii_case("transparent")
        })
    {
        return EdgeStroke::Hidden;
    }
    // Standard graphical shafts use 1.8 layout units; thick shafts use 2.5.
    // Quantize an explicit width to the two weights available on the terminal.
    let thick = width.map_or(
        matches!(base, EdgeStroke::Thick | EdgeStroke::ThickDotted),
        |w| w >= 2.5,
    );
    let dashed = style
        .get("stroke-dasharray")
        .and_then(|raw| terminal_dash_pattern(raw))
        .unwrap_or(matches!(base, EdgeStroke::Dotted | EdgeStroke::ThickDotted));
    EdgeStroke::from_weight_and_dashes(thick, dashed)
}

/// Node borders use the same visible dash cadence as connectors. Their bold threshold is
/// 2 points, matching DOT's `style=bold`; the ordinary graphical border is 1.5 points.
fn node_stroke(ir: &MermaidDiagramIr, node_index: usize) -> EdgeStroke {
    let style = ir.resolved_node_style(node_index);
    let width = style.get("stroke-width").and_then(|value| {
        let value = value.trim();
        value
            .strip_suffix("px")
            .unwrap_or(value)
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|width| width.is_finite() && *width >= 0.0)
    });
    if width == Some(0.0)
        || fm_layout::scene_style_opacity(&style, "stroke-opacity") == 0.0
        || style.get("stroke").is_some_and(|value| {
            value.eq_ignore_ascii_case("none") || value.eq_ignore_ascii_case("transparent")
        })
    {
        return EdgeStroke::Hidden;
    }
    let dashed = style
        .get("stroke-dasharray")
        .and_then(|raw| terminal_dash_pattern(raw))
        .unwrap_or(false);
    EdgeStroke::from_weight_and_dashes(width.is_some_and(|width| width >= 2.0), dashed)
}

/// Terminal fidelity chooses the visible cadence; CSS supplies whether the line has gaps.
/// Invalid declarations preserve the semantic default. Odd-length lists repeat, so each
/// positive interval becomes a gap on the second repetition; all-zero lists remain solid.
fn terminal_dash_pattern(raw: &str) -> Option<bool> {
    let raw = raw.trim();
    if raw.eq_ignore_ascii_case("none") {
        return Some(false);
    }
    if raw.split(',').any(|part| part.trim().is_empty()) {
        return None;
    }

    let mut count = 0_usize;
    let mut positive_interval = false;
    let mut positive_gap = false;
    for part in raw
        .split(|character: char| character == ',' || character.is_ascii_whitespace())
        .filter(|part| !part.is_empty())
    {
        let value = part
            .strip_suffix("px")
            .unwrap_or(part)
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite() && *value >= 0.0)?;
        positive_interval |= value > 0.0;
        positive_gap |= !count.is_multiple_of(2) && value > 0.0;
        count += 1;
    }
    (count > 0).then_some(if !count.is_multiple_of(2) {
        positive_interval
    } else {
        positive_gap
    })
}

/// Cell rows a C4 boundary's caption needs beyond its border: the label row and the bracketed
/// type row (bd-c23yq).
///
/// TWO, and only for a boundary that HAS a type. mermaid draws a boundary as label-then-type and
/// both the SVG and canvas arms do; the terminal drew only the label because there was nowhere to
/// put the second row.
const C4_CAPTION_ROWS: usize = 2;

/// One braille cell is two sub-pixels wide and FOUR tall, so a cell row is four canvas rows.
const CANVAS_ROWS_PER_CELL: usize = 4;

/// How far, in CELL rows, a node must be pushed down to clear the caption of the C4 boundary it
/// sits in — and how much taller that boundary must be drawn so the push costs it no content.
///
/// ⚠️ CELL SPACE, NOT PIXELS, and that is the whole reason two earlier attempts failed. This
/// surface scales the diagram to fit its row count, so growing a box upstream is cancelled by the
/// scale it induces. The reservation therefore has to be applied where the rows actually exist.
///
/// ⚠️ THE PUSH IS `1 + CAPTION_ROWS`, NOT `CAPTION_ROWS`. A contained node's box top currently
/// lands on the SAME cell row as its boundary's, so the caption has to clear the node's own top
/// BORDER as well as the rows it needs. Measured: a two-row push put `[SYSTEM]` exactly on that
/// border and the blank-cell guard refused it, which is the same symptom the first attempt at this
/// bead recorded and attributed to the overlay instead.
fn c4_caption_push(ir: &MermaidDiagramIr, cluster: &fm_core::IrCluster) -> usize {
    let _ = ir;
    if cluster.c4_boundary_type.is_some() {
        1 + C4_CAPTION_ROWS
    } else {
        0
    }
}

/// The push that applies to each node index: the SUM over every captioned boundary containing it.
///
/// ⚠️ SUM, NOT MAX. `IrCluster::members` is transitive, so a node two boundaries deep appears in
/// both member lists — and both captions are drawn above it, so it must clear both. Taking the max
/// was tried and measured: with nested boundaries the inner `Core` and `[SYSTEM]` had nowhere to go
/// and only the outer `[ENTERPRISE]` appeared.
fn c4_node_pushes(ir: &MermaidDiagramIr) -> std::collections::HashMap<usize, usize> {
    let mut pushes: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for cluster in &ir.clusters {
        let push = c4_caption_push(ir, cluster);
        if push == 0 {
            continue;
        }
        for member in &cluster.members {
            *pushes.entry(member.0).or_insert(0) += push;
        }
    }
    pushes
}

/// The push that applies to each laid-out cluster box: the sum over its captioned ANCESTORS.
///
/// ⚠️ ANCESTRY IS INFERRED FROM GEOMETRY, because `IrCluster` carries no parent. A boundary drawn
/// strictly inside another is nested in it, which is exactly what the layout has already decided by
/// placing it there. Strict containment on both axes, so a boundary is never treated as its own
/// ancestor and two side-by-side boundaries never nest.
fn c4_cluster_pushes(
    ir: &MermaidDiagramIr,
    clusters: &[fm_layout::LayoutClusterBox],
) -> std::collections::HashMap<usize, usize> {
    let mut pushes: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
    for (index, inner) in clusters.iter().enumerate() {
        let mut total = 0_usize;
        for (other, outer) in clusters.iter().enumerate() {
            if other == index {
                continue;
            }
            let contains = outer.bounds.x <= inner.bounds.x
                && outer.bounds.y <= inner.bounds.y
                && outer.bounds.x + outer.bounds.width >= inner.bounds.x + inner.bounds.width
                && outer.bounds.y + outer.bounds.height >= inner.bounds.y + inner.bounds.height
                && (outer.bounds.width > inner.bounds.width
                    || outer.bounds.height > inner.bounds.height);
            if !contains {
                continue;
            }
            total += ir
                .clusters
                .get(outer.cluster_index)
                .map_or(0, |cluster| c4_caption_push(ir, cluster));
        }
        if total > 0 {
            pushes.insert(index, total);
        }
    }
    pushes
}

impl TermRenderer {
    /// Create a new renderer with resolved configuration.
    #[must_use]
    pub fn new(config: ResolvedConfig) -> Self {
        Self {
            highlighted_nodes: None,
            box_glyphs: BoxGlyphs::for_mode(config.glyph_mode),
            edge_glyphs: EdgeGlyphs::for_mode(config.glyph_mode),
            cluster_glyphs: ClusterGlyphs::for_mode(config.glyph_mode),
            config,
        }
    }

    fn for_diagram(
        ir: &MermaidDiagramIr,
        config: &TermRenderConfig,
        cols: usize,
        rows: usize,
    ) -> Self {
        let mut resolved = ResolvedConfig::resolve(config, cols, rows);
        resolved.selected_node = resolved.selected_node.filter(|&index| {
            ir.nodes
                .get(index)
                .is_some_and(|node| !is_layout_only_node(node))
        });
        let mut renderer = Self::new(resolved);
        if resolved.show_selection {
            let nodes = if config.highlighted_nodes.is_empty() {
                resolved.selected_node.map_or_else(Vec::new, |index| {
                    crate::SelectionState::from_selected(index, ir).highlighted_nodes
                })
            } else {
                let mut nodes = config.highlighted_nodes.clone();
                nodes.sort_unstable();
                nodes.dedup();
                nodes
            };
            renderer.highlighted_nodes = Some(nodes);
        }
        renderer
    }

    /// Render an IR diagram to terminal output.
    #[must_use]
    pub fn render(&self, ir: &MermaidDiagramIr) -> TermRenderResult {
        let layout = layout_diagram(ir);
        self.render_layout(ir, &layout)
    }

    /// Render a pre-computed layout to terminal output.
    #[must_use]
    pub fn render_layout(&self, ir: &MermaidDiagramIr, layout: &DiagramLayout) -> TermRenderResult {
        let normalized_layout = layout_at_origin(layout);
        let layout = normalized_layout.as_ref().unwrap_or(layout);
        // Packet scales may use several lanes above the first field. Reserve that measured
        // space before fitting to cells, and translate a private copy so callers keep their
        // original geometry. Other diagram families retain their existing coordinate system.
        let packet_layout = if self.config.show_labels
            && ir.diagram_type == fm_core::DiagramType::PacketBeta
        {
            let labels =
                fm_layout::packet_bit_labels(ir, layout, &fm_core::FontMetrics::default_metrics());
            (!labels.is_empty()).then(|| {
                let mut min_x = layout.bounds.x.min(0.0);
                let mut min_y = layout.bounds.y.min(0.0);
                let mut right = layout.bounds.x + layout.bounds.width;
                let mut bottom = layout.bounds.y + layout.bounds.height;
                for label in &labels {
                    min_x = min_x.min(label.bounds.x);
                    min_y = min_y.min(label.bounds.y);
                    right = right.max(label.bounds.x + label.bounds.width);
                    bottom = bottom.max(label.bounds.y + label.bounds.height);
                }
                let mut shifted = layout.clone();
                for node in &mut shifted.nodes {
                    node.bounds.x -= min_x;
                    node.bounds.y -= min_y;
                }
                for continuation in &mut shifted.extensions.packet_field_continuations {
                    continuation.bounds.x -= min_x;
                    continuation.bounds.y -= min_y;
                }
                for edge in &mut shifted.edges {
                    for point in &mut edge.points {
                        point.x -= min_x;
                        point.y -= min_y;
                    }
                }
                shifted.bounds = fm_layout::LayoutRect {
                    x: 0.0,
                    y: 0.0,
                    width: right - min_x,
                    height: bottom - min_y,
                };
                shifted
            })
        } else {
            None
        };
        let layout = packet_layout.as_ref().unwrap_or(layout);
        let (cell_width, cell_height, scale_x, scale_y) =
            self.fit_cell_dimensions(&layout.bounds, ir.direction, &layout.nodes);

        // Chart marks are data, not graph nodes. Every fidelity uses the same laid-out bars,
        // points and value scale; only the raster resolution and text budget may change.
        if ir.diagram_type == fm_core::DiagramType::XyChart
            && let Some(meta) = &ir.xy_chart_meta
        {
            return self.render_xychart(
                ir,
                meta,
                layout,
                (cell_width, cell_height, scale_x, scale_y),
            );
        }

        if ir.diagram_type == fm_core::DiagramType::Pie
            && let Some(meta) = &ir.pie_meta
        {
            return self.render_pie(ir, meta, layout, (cell_width, cell_height));
        }

        if ir.diagram_type == fm_core::DiagramType::Sankey {
            return self.render_sankey(ir, layout, (cell_width, cell_height, scale_x, scale_y));
        }

        // Outline fidelity stays on the compact cell renderer so specialized geometry (pie
        // wedges, gantt bars, quadrant marks) survives while labels are suppressed. The legacy
        // id-marker skeleton is retained only for direct unit-test coverage.

        // Use cell-based rendering for Compact tier or CellOnly mode.
        if matches!(self.config.tier, MermaidTier::Compact)
            || matches!(self.config.render_mode, MermaidRenderMode::CellOnly)
        {
            // Gantt lays out a text gutter and a proportional timeline in cell space. A
            // generic node-box fit can discard usable columns before that gutter is measured
            // (a 100-unit supplied layout shrinks to 17 cells even in a 60-column viewport).
            // Let the timeline use the resolved width, including the caller's max-width cap.
            let cell_width =
                if ir.diagram_type == fm_core::DiagramType::Gantt && ir.gantt_meta.is_some() {
                    self.config.cols.max(1)
                } else {
                    cell_width
                };
            return self.render_cell_mode(ir, layout, cell_width, cell_height, scale_x, scale_y);
        }

        // Use sub-cell canvas rendering for higher fidelity.
        self.render_subcell_mode(ir, layout, cell_width, cell_height, scale_x, scale_y)
    }

    /// Return the CGA-backed [`TermTransform`] that maps layout coordinates to terminal cells
    /// for `layout` (`bd-z8971`).
    #[must_use]
    pub fn layout_transform(
        &self,
        layout: &DiagramLayout,
        direction: GraphDirection,
    ) -> Option<TermTransform> {
        let normalized = layout_at_origin(layout);
        let fitted = normalized.as_ref().unwrap_or(layout);
        let (_cell_width, _cell_height, scale_x, scale_y) =
            self.fit_cell_dimensions(&fitted.bounds, direction, &fitted.nodes);
        let mut transform = TermTransform::new(scale_x, scale_y)?;
        if normalized.is_some() {
            transform.translate(-layout.bounds.x, -layout.bounds.y);
        }
        Some(transform)
    }

    /// Map a layout-space point into padded terminal cell coordinates `(col, row)` (`bd-z8971`).
    #[must_use]
    pub fn map_layout_point_to_cells(
        &self,
        layout: &DiagramLayout,
        direction: GraphDirection,
        point: fm_layout::LayoutPoint,
    ) -> (usize, usize) {
        if let Some(transform) = self.layout_transform(layout, direction) {
            let (x, y) = transform.apply(point.x, point.y);
            return (
                x as usize + self.config.padding,
                y as usize + self.config.padding,
            );
        }
        let (_cell_width, _cell_height, scale_x, scale_y) =
            self.fit_cell_dimensions(&layout.bounds, direction, &layout.nodes);
        self.point_to_cells(&point, scale_x, scale_y)
    }

    /// Render skeleton outline (Outline fidelity mode) for tight viewports or dense graphs.
    #[cfg(test)]
    fn render_outline_mode(
        &self,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        cell_width: usize,
        cell_height: usize,
        scale_x: f32,
        scale_y: f32,
    ) -> TermRenderResult {
        let mut buffer = CellBuffer::new(cell_width, cell_height);

        let outline_styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
        for edge_path in &layout.edges {
            self.render_edge_cell(
                &mut buffer,
                ir,
                edge_path,
                scale_x,
                scale_y,
                &outline_styles,
            );
        }

        for node_box in &layout.nodes {
            let ir_node = ir.nodes.get(node_box.node_index);
            if ir_node.is_some_and(is_layout_only_node) {
                continue;
            }
            let (x, y, w, h) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
            let cy = y + h / 2;
            let raw_id = self.truncate_label(&node_box.node_id);
            let marker = if self.is_selected_node(node_box.node_index) {
                if matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii) {
                    format!(">[{raw_id}]")
                } else {
                    format!("▶[{raw_id}]")
                }
            } else if w >= 3 {
                format!("[{raw_id}]")
            } else if matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii) {
                String::from("*")
            } else {
                String::from("▪")
            };
            let marker_len = compact_label_width(&marker);
            let start_x = x + w.saturating_sub(marker_len) / 2;
            buffer.set_string(start_x, cy, &marker);
        }

        self.render_generic_diagram_title(&mut buffer, ir);
        let mut output = buffer.to_output_string();
        let (legend_rows, legend_width) = append_c4_legend(&mut output, ir);
        let (links_rows, links_width) =
            append_footnote_links(&mut output, ir, self.config.link_mode);
        let (debug_rows, debug_width) = if self.config.debug_overlay {
            append_term_debug_overlay(&mut output, layout)
        } else {
            (0, 0)
        };

        let debug_metrics = self
            .config
            .debug_overlay
            .then(|| TermDebugMetrics::from_layout(ir, layout));
        let styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
        let result_width = cell_width
            .max(legend_width)
            .max(links_width)
            .max(debug_width);
        let result_height = cell_height + legend_rows + links_rows + debug_rows;
        let cells = plain_cell_grid_from_string(&output, result_width, result_height);
        let styled_rows = cells.styled_rows();
        TermRenderResult {
            output,
            width: result_width,
            height: result_height,
            tier: MermaidTier::Compact,
            render_mode: MermaidRenderMode::CellOnly,
            node_count: layout.nodes.len(),
            edge_count: layout.edges.len(),
            occluded_node_count: count_occluded_nodes(
                &layout.nodes,
                scale_x,
                scale_y,
                cell_width,
                cell_height,
            ),
            occluded_edge_label_count: 0,
            debug_metrics,
            cells,
            styled_rows,
            style_diagnostics: styles.diagnostics,
        }
    }

    /// Render using character cells (Compact mode).
    fn render_cell_mode(
        &self,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        cell_width: usize,
        cell_height: usize,
        scale_x: f32,
        scale_y: f32,
    ) -> TermRenderResult {
        let styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
        // Create character buffer.
        let mut buffer = CellBuffer::new(cell_width, cell_height);

        // Render clusters first (background).
        if self.config.show_clusters {
            for cluster_box in &layout.clusters {
                self.render_cluster_cell(&mut buffer, ir, cluster_box, scale_x, scale_y, &styles);
            }
        }

        // Concurrent-state regions are separated in either axis, depending on their layout.
        // Keep real cell gaps so the boundary remains distinct from the enclosing solid frame,
        // including Compact/Outline and ASCII output.
        for divider in &layout.extensions.cluster_dividers {
            let (x0, y0) = self.point_to_cells(&divider.start, scale_x, scale_y);
            let (x1, y1) = self.point_to_cells(&divider.end, scale_x, scale_y);
            let dx = x1 as isize - x0 as isize;
            let dy = y1 as isize - y0 as isize;
            let steps = dx.abs().max(dy.abs());
            let glyph = if dx.abs() >= dy.abs() {
                self.edge_glyphs.dotted_h
            } else {
                self.edge_glyphs.dotted_v
            };
            for step in (0..=steps).step_by(2) {
                let x = x0 as isize + dx * step / steps.max(1);
                let y = y0 as isize + dy * step / steps.max(1);
                if x >= 0 && y >= 0 {
                    buffer.set(x as usize, y as usize, glyph);
                }
            }
        }

        if ir.diagram_type == fm_core::DiagramType::Sequence {
            // Lifeline bands already encode creation and destruction boundaries. Draw their
            // exact interval before messages so Compact and CellOnly retain participant time.
            for band in &layout.extensions.bands {
                if band.kind != fm_layout::LayoutBandKind::Lane || band.bounds.height <= 0.0 {
                    continue;
                }
                let center_x = band.bounds.center().x;
                let (x, top) = self.point_to_cells(
                    &fm_layout::LayoutPoint {
                        x: center_x,
                        y: band.bounds.y,
                    },
                    scale_x,
                    scale_y,
                );
                let (_, bottom) = self.point_to_cells(
                    &fm_layout::LayoutPoint {
                        x: center_x,
                        y: band.bounds.y + band.bounds.height,
                    },
                    scale_x,
                    scale_y,
                );
                if x < cell_width && top < cell_height {
                    for row in top..=bottom.min(cell_height - 1) {
                        buffer.set(x, row, self.edge_glyphs.dotted_v);
                    }
                }
            }
            // Activation width is independent of node-box minimums. A narrow activation is
            // still a visible solid cell, distinguishable from its dashed lifeline.
            for bar in &layout.extensions.activation_bars {
                let (x, y) = self.point_to_cells(
                    &fm_layout::LayoutPoint {
                        x: bar.bounds.x,
                        y: bar.bounds.y,
                    },
                    scale_x,
                    scale_y,
                );
                let w = ((bar.bounds.width * scale_x).ceil() as usize).max(1);
                let h = ((bar.bounds.height * scale_y).ceil() as usize).max(1);
                for row in y..y.saturating_add(h).min(cell_height) {
                    for col in x..x.saturating_add(w).min(cell_width) {
                        buffer.set(col, row, self.box_glyphs.block_full);
                    }
                }
            }
        }

        // Compact state markers occupy one character at their actual layout centre. Route
        // their incident segments to that character rather than leaving an empty circle-sized
        // gap between the connector's geometric port and the displayed dot.
        let state_marker_centers: std::collections::BTreeMap<_, _> = layout
            .nodes
            .iter()
            .filter(|node| self.state_marker_cell_glyph(ir, node.node_index).is_some())
            .map(|node| (node.node_index, node.bounds.center()))
            .collect();
        let central_metrics = (ir.diagram_type == fm_core::DiagramType::Sequence)
            .then(fm_core::FontMetrics::default_metrics);

        // Render edges.
        for edge_path in &layout.edges {
            if is_invisible_edge(ir, edge_path) {
                continue;
            }
            let marker_path = ir.edges.get(edge_path.edge_index).and_then(|edge| {
                let from = ir
                    .resolve_endpoint_node(edge.from)
                    .and_then(|id| state_marker_centers.get(&id.0));
                let to = ir
                    .resolve_endpoint_node(edge.to)
                    .and_then(|id| state_marker_centers.get(&id.0));
                if from.is_none() && to.is_none() {
                    return None;
                }
                let mut path = edge_path.clone();
                if let (Some(center), Some(point)) = (from, path.points.first_mut()) {
                    *point = *center;
                }
                if let (Some(center), Some(point)) = (to, path.points.last_mut()) {
                    *point = *center;
                }
                Some(path)
            });
            self.render_edge_cell(
                &mut buffer,
                ir,
                marker_path.as_ref().unwrap_or(edge_path),
                scale_x,
                scale_y,
                &styles,
            );
        }
        for marker in &layout.extensions.sequence_lifecycle_markers {
            match marker.kind {
                fm_layout::LayoutSequenceLifecycleMarkerKind::Destroy => {
                    let (x, y) = self.point_to_cells(&marker.center, scale_x, scale_y);
                    if x < cell_width && y < cell_height {
                        buffer.set(x, y, 'X');
                    }
                }
            }
        }

        // Chart-specific terminal rendering.
        if ir.diagram_type == fm_core::DiagramType::Gantt && ir.gantt_meta.is_some() {
            render_gantt_cell(&mut buffer, ir, layout, &self.config);
        } else if ir.diagram_type == fm_core::DiagramType::QuadrantChart
            && ir.quadrant_meta.is_some()
        {
            render_quadrant_cell(
                &mut buffer,
                ir,
                layout,
                (cell_width, cell_height),
                scale_x,
                scale_y,
                self.config.show_labels,
            );
        } else if ir.diagram_type == fm_core::DiagramType::Treemap {
            if let Some(meta) = ir.treemap_meta.as_ref() {
                for tile in &layout.extensions.treemap_tiles {
                    let (x, y, w, h) = self.bounds_to_cells(&tile.bounds, scale_x, scale_y);
                    if w >= 3 && h >= 2 {
                        self.draw_shape_border(&mut buffer, x, y, w, h, NodeShape::Rect);
                    }
                    if let Some(item) = meta.nodes.get(tile.node) {
                        let caption = self.truncate_label(&format!(
                            "{} {}",
                            item.label,
                            format_terminal_treemap_value(tile.value)
                        ));
                        let width = caption.width();
                        if width + 2 <= w {
                            let (row, col) = if tile.is_leaf {
                                (y + h / 2, x + (w.saturating_sub(width)) / 2)
                            } else {
                                (y + 1, x + 1)
                            };
                            buffer.set_label(col, row, &caption, w.saturating_sub(2));
                        }
                    }
                }
            }
        } else if ir.diagram_type == fm_core::DiagramType::Radar {
            if let Some((meta, radar)) =
                ir.radar_meta.as_ref().zip(layout.extensions.radar.as_ref())
            {
                let (cx, cy) = self.point_to_cells(&radar.center, scale_x, scale_y);
                for axis in &radar.axes {
                    let (tx, ty) = self.point_to_cells(&axis.tip, scale_x, scale_y);
                    self.draw_line_cell(&mut buffer, cx, cy, tx, ty, EdgeStroke::Solid);
                }
                for curve in &radar.curves {
                    let pts: Vec<(usize, usize)> = curve
                        .points
                        .iter()
                        .map(|pt| self.point_to_cells(pt, scale_x, scale_y))
                        .collect();
                    for idx in 0..pts.len() {
                        let (x0, y0) = pts[idx];
                        let (x1, y1) = pts[(idx + 1) % pts.len()];
                        self.draw_line_cell(&mut buffer, x0, y0, x1, y1, EdgeStroke::Solid);
                    }
                }
                for (index, axis) in radar.axes.iter().enumerate() {
                    if let Some(declared) = meta.axes.get(index) {
                        let (ax, ay) = self.point_to_cells(&axis.label_anchor, scale_x, scale_y);
                        let caption =
                            fit_cell_text(&self.truncate_label(declared.display()), cell_width);
                        let width = caption.width();
                        let col = ax
                            .saturating_sub(width / 2)
                            .min(cell_width.saturating_sub(width));
                        let row = ay.min(cell_height.saturating_sub(1));
                        buffer.set_label(col, row, &caption, width);
                    }
                }
                if meta.show_legend {
                    for (index, curve) in meta.curves.iter().enumerate() {
                        let caption = self.truncate_label(curve.display());
                        buffer.set_label(1, 1 + index, &caption, cell_width.saturating_sub(1));
                    }
                }
            }
        } else if ir.diagram_type == fm_core::DiagramType::Info {
            let version = concat!("v", env!("CARGO_PKG_VERSION"));
            let row = cell_height / 2;
            let col = cell_width.saturating_sub(version.chars().count()) / 2;
            for (idx, ch) in version.chars().enumerate() {
                if col + idx < cell_width && row < cell_height {
                    buffer.set(col + idx, row, ch);
                }
            }
        } else {
            // Render nodes (foreground).
            for node_box in &layout.nodes {
                self.render_node_cell(
                    &mut buffer,
                    ir,
                    node_box,
                    scale_x,
                    scale_y,
                    ir.diagram_type == fm_core::DiagramType::Kanban
                        || layout
                            .extensions
                            .journey
                            .as_ref()
                            .is_some_and(|journey| journey.step(node_box.node_index).is_some()),
                    &styles,
                );
            }
            for node_box in &layout.extensions.sequence_mirror_headers {
                self.render_node_cell(&mut buffer, ir, node_box, scale_x, scale_y, false, &styles);
            }
            for continuation in &layout.extensions.packet_field_continuations {
                let (x, y, w, h) = self.bounds_to_cells(&continuation.bounds, scale_x, scale_y);
                if w >= 3 && h >= 1 {
                    self.draw_shape_border(&mut buffer, x, y, w, h, NodeShape::Rect);
                    if let Some(node) = ir.nodes.get(continuation.node_index)
                        && let Some(label) = self.node_display_label(ir, Some(node), &node.id)
                    {
                        let label = fit_cell_text(&label, w.saturating_sub(2));
                        let label_len = label.width();
                        let label_x = x + (w.saturating_sub(label_len)) / 2;
                        buffer.set_label(label_x, y + h / 2, &label, w.saturating_sub(2));
                    }
                }
            }
            for note in &layout.extensions.state_notes {
                let (x, y, w, h) = self.bounds_to_cells(&note.bounds, scale_x, scale_y);
                if w >= 3 && h >= 2 {
                    self.draw_shape_border(&mut buffer, x, y, w, h, NodeShape::Note);
                    let budget = w.saturating_sub(2);
                    for (row, line) in note.text.lines().enumerate() {
                        if row >= h {
                            break;
                        }
                        let clipped = fit_cell_text(&self.truncate_label(line), budget);
                        buffer.set_label(x + 1, y + row, &clipped, budget);
                    }
                }
            }
            for (fragment_index, fragment) in
                layout.extensions.sequence_fragments.iter().enumerate()
            {
                let (fx, fy, fw, fh) = self.bounds_to_cells(&fragment.bounds, scale_x, scale_y);
                if fw >= 3 && fh >= 3 {
                    self.draw_shape_border(&mut buffer, fx, fy, fw, fh, NodeShape::Rect);
                    for (branch_y, _) in sequence_fragment_branches(ir, layout, fragment_index) {
                        let (_, row) = self.layout_point_to_cells(0.0, branch_y, scale_x, scale_y);
                        let row = (row + self.config.padding).clamp(fy + 1, fy + fh - 2);
                        self.draw_line_cell(
                            &mut buffer,
                            fx + 1,
                            row,
                            fx + fw - 2,
                            row,
                            EdgeStroke::Dotted,
                        );
                    }
                }
            }
            for note in &layout.extensions.sequence_notes {
                let (nx, ny, nw, nh) = self.bounds_to_cells(&note.bounds, scale_x, scale_y);
                if nw >= 3 && nh >= 2 {
                    self.draw_shape_border(&mut buffer, nx, ny, nw, nh, NodeShape::Note);
                }
            }
        }

        if let Some(metrics) = &central_metrics {
            // Creation headers can occupy a message endpoint. Put explicit connections above
            // their geometry and staged names; sequence captions and counters are placed later.
            for edge_path in &layout.edges {
                self.render_sequence_central_markers_cell(
                    &mut buffer,
                    ir,
                    edge_path,
                    metrics,
                    (scale_x, scale_y),
                );
            }
        }
        if self.config.show_labels {
            self.render_generic_diagram_title(&mut buffer, ir);
        }
        let mut grid: Vec<Vec<char>> = buffer
            .cells
            .chunks(cell_width)
            .map(<[char]>::to_vec)
            .collect();
        let mut style_grid: Vec<Vec<TermCellStyle>> = buffer
            .styles
            .chunks(cell_width)
            .map(<[TermCellStyle]>::to_vec)
            .collect();
        let mut text_labels = buffer.labels;
        // Raster mode and content fidelity are independent: Normal/Rich CellOnly keeps the same
        // typed rows as subcell rendering, at its existing unshifted node coordinates.
        for node_box in &layout.nodes {
            let bounds = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
            let node = ir.nodes.get(node_box.node_index);
            if self.use_cell_compartments(node, bounds.2, bounds.3)
                && let Some(node) = node
            {
                let before = text_labels.len();
                self.overlay_node_compartments(
                    &mut grid,
                    &mut text_labels,
                    bounds,
                    ir,
                    node,
                    cell_width,
                );
                let label_style = styles.node_label_style(node_box.node_index);
                if label_style.has_sgr() {
                    for label in &mut text_labels[before..] {
                        label.style = label_style;
                    }
                }
            }
        }
        self.overlay_journey_labels(&mut grid, &mut text_labels, ir, layout, (scale_x, scale_y));
        let mut protected = cell_label_rects(&text_labels);
        let mut central_cells = std::collections::BTreeSet::new();
        if let Some(metrics) = &central_metrics {
            for edge in &layout.edges {
                if edge_has_hidden_stroke(ir, edge) {
                    continue;
                }
                for marker in fm_layout::LayoutSequenceCentralMarker::for_edge(ir, edge, metrics) {
                    if let Some(cell) = self.marker_point_to_cells(&marker.center, scale_x, scale_y)
                    {
                        central_cells.insert(cell);
                    }
                }
            }
        }
        let edge_foreground = self.overlay_edge_markers(
            &mut grid,
            Some(&mut style_grid),
            &styles,
            ir,
            layout,
            scale_x,
            scale_y,
            &protected,
            &central_cells,
        );
        protected.extend(
            central_cells
                .into_iter()
                .chain(edge_foreground.into_iter().map(|(x, y, _)| (x, y)))
                .map(|(x, y)| (x, y, x.saturating_add(1), y.saturating_add(1))),
        );
        if ir.diagram_type == fm_core::DiagramType::Er
            || (self.config.show_labels && ir.diagram_type == fm_core::DiagramType::Class)
        {
            // A blank cell inside a class or entity belongs to its body. Keep endpoint
            // multiplicities in the corridor between boxes, even for a bundled shaft.
            for node in &layout.nodes {
                let (x, y, w, h) = self.bounds_to_cells(&node.bounds, scale_x, scale_y);
                protected.push((x, y, x.saturating_add(w), y.saturating_add(h)));
            }
        }
        for path in &layout.edges {
            if ir.diagram_type == fm_core::DiagramType::Er && !self.config.show_labels {
                self.overlay_er_cell_symbols(
                    &mut grid,
                    &mut protected,
                    ir,
                    path,
                    (scale_x, scale_y),
                );
                continue;
            }
            self.overlay_edge_cardinalities(
                &mut grid,
                &mut text_labels,
                &mut protected,
                ir,
                path,
                (scale_x, scale_y),
            );
        }
        self.overlay_packet_bit_labels(&mut grid, ir, layout, scale_x, scale_y);
        let (mut edge_labels, occluded_edge_label_count) =
            if ir.diagram_type == fm_core::DiagramType::Sequence {
                self.overlay_sequence_labels(&mut grid, ir, layout, scale_x, scale_y, &protected)
            } else {
                self.overlay_graph_edge_labels(&mut grid, ir, layout, scale_x, scale_y, &protected)
            };
        edge_labels.extend(self.kanban_cell_labels(&grid, ir, layout, scale_x, scale_y));
        for label in &mut edge_labels {
            if label.edge_index != usize::MAX && !label.style.has_sgr() {
                label.style = styles.edge_label_style(label.edge_index);
            }
        }
        text_labels.extend(edge_labels);
        let cells = compose_cell_labels_grid(&grid, &style_grid, &text_labels);
        let styled_rows = cells.styled_rows();
        let mut output = if self.config.color_mode.is_enabled() {
            cells.to_ansi_string(self.config.color_mode, true)
        } else {
            serialize_cell_labels(&grid, &text_labels, true)
        };
        let debug_metrics = self
            .config
            .debug_overlay
            .then(|| TermDebugMetrics::from_layout(ir, layout));
        if let Some(metrics) = debug_metrics {
            overlay_debug_panel(&mut output, cell_width, cell_height, metrics);
        }
        let (legend_rows, legend_width) = if self.config.show_labels {
            append_c4_legend(&mut output, ir)
        } else {
            (0, 0)
        };
        let (links_rows, links_width) =
            append_footnote_links(&mut output, ir, self.config.link_mode);

        TermRenderResult {
            output,
            width: cell_width.max(legend_width).max(links_width),
            height: cell_height + legend_rows + links_rows,
            tier: self.config.tier,
            render_mode: self.config.render_mode,
            node_count: layout.nodes.len(),
            edge_count: layout.edges.len(),
            occluded_node_count: count_occluded_nodes(
                &layout.nodes,
                scale_x,
                scale_y,
                cell_width,
                cell_height,
            ),
            occluded_edge_label_count,
            debug_metrics,
            cells,
            styled_rows,
            style_diagnostics: styles.diagnostics,
        }
    }

    /// Render using sub-cell canvas (Normal/Rich mode).
    fn render_subcell_mode(
        &self,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        cell_width: usize,
        cell_height: usize,
        scale_x: f32,
        scale_y: f32,
    ) -> TermRenderResult {
        let styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
        let track_styles = self.config.color_mode.is_enabled();
        let (mult_x, mult_y) = self.config.subcell_multiplier();
        let mut canvas = Canvas::new(cell_width, cell_height, self.config.render_mode);
        let mut tag_styles: Vec<TermCellStyle> = vec![TermCellStyle::default()];
        if track_styles {
            canvas.enable_style_tracking();
        }
        let mut next_tag = |style: TermCellStyle| -> u32 {
            if !track_styles || !style.has_sgr() {
                return 0;
            }
            let tag = u32::try_from(tag_styles.len()).unwrap_or(0);
            if tag != 0 {
                tag_styles.push(style);
            }
            tag
        };

        // Scale factors from layout coordinates to pixels.
        // We scale into the padded area of the cell grid.
        let pixel_scale_x = scale_x * mult_x as f32;
        let pixel_scale_y = scale_y * mult_y as f32;
        let padding_x = self.config.padding * mult_x;
        let padding_y = self.config.padding * mult_y;

        // C4 boundary caption reservations, in cell rows (bd-c23yq). Empty for every diagram
        // that has no captioned boundary, so every other family draws exactly as before.
        let caption_pushes = c4_node_pushes(ir);

        // Render clusters.
        if self.config.show_clusters {
            let ancestor_pushes = c4_cluster_pushes(ir, &layout.clusters);
            for (index, cluster_box) in layout.clusters.iter().enumerate() {
                let own = ir
                    .clusters
                    .get(cluster_box.cluster_index)
                    .map_or(0, |cluster| c4_caption_push(ir, cluster));
                let inherited = ancestor_pushes.get(&index).copied().unwrap_or(0);
                let tag = next_tag(styles.cluster_border_style(cluster_box.cluster_index));
                canvas.set_paint_tag(tag);
                self.render_cluster_canvas(
                    &mut canvas,
                    cluster_box,
                    pixel_scale_x,
                    pixel_scale_y,
                    padding_x,
                    padding_y + inherited * CANVAS_ROWS_PER_CELL,
                    own,
                );
                canvas.set_paint_tag(0);
            }
        }

        // PACKET FIELD CONTINUATIONS (bd-t1jj). A packet-beta field that crosses a 32-bit row
        // boundary is laid out as a primary box plus one continuation box per extra row, and the
        // terminal drew only the primary. Measured on `24-47: "CrossingField"`: layout emits the
        // primary at (768, 0, 256, 55) and a continuation at (0, 70, 512, 55), and the terminal drew
        // the 256-wide box alone -- so a 24-bit field was rendered with the extent of an 8-bit one.
        //
        // That is not a missing decoration. A packet diagram exists to show how wide each field is,
        // so dropping two thirds of a field's extent misstates the one thing the diagram is for.
        for continuation in &layout.extensions.packet_field_continuations {
            let x = (continuation.bounds.x * pixel_scale_x) as isize + padding_x as isize;
            let y = (continuation.bounds.y * pixel_scale_y) as isize + padding_y as isize;
            let w = (continuation.bounds.width * pixel_scale_x) as isize;
            let h = (continuation.bounds.height * pixel_scale_y) as isize;
            if w > 2 && h > 2 && x >= 0 && y >= 0 {
                canvas.draw_rect(
                    usize::try_from(x).unwrap_or(0),
                    usize::try_from(y).unwrap_or(0),
                    usize::try_from(w).unwrap_or(0),
                    usize::try_from(h).unwrap_or(0),
                );
            }
        }

        // stateDiagram NOTES (bd-t1jj). `extensions.state_notes` is filled by the state layout arm
        // and drawn by fm-render-svg; the terminal referenced it nowhere, so `note right of X : ...`
        // produced a note that existed in the layout and appeared in no terminal output.
        //
        // Both the box AND the leader are drawn here, unlike the band and cluster overlays which only
        // needed text: those had geometry already on the canvas to attach to, and a note has none. A
        // bare string floating beside a state would read as another node's label rather than as an
        // annotation of that state, which is a different wrong picture, not a smaller one.
        for note in &layout.extensions.state_notes {
            let x = (note.bounds.x * pixel_scale_x) as isize + padding_x as isize;
            let y = (note.bounds.y * pixel_scale_y) as isize + padding_y as isize;
            let w = (note.bounds.width * pixel_scale_x) as isize;
            let h = (note.bounds.height * pixel_scale_y) as isize;
            if w > 2 && h > 2 && x >= 0 && y >= 0 {
                canvas.draw_rect(
                    usize::try_from(x).unwrap_or(0),
                    usize::try_from(y).unwrap_or(0),
                    usize::try_from(w).unwrap_or(0),
                    usize::try_from(h).unwrap_or(0),
                );
            }
            // The leader is what makes the box an annotation OF something rather than a second node.
            let lx0 = (note.leader_start.x * pixel_scale_x) as isize + padding_x as isize;
            let ly0 = (note.leader_start.y * pixel_scale_y) as isize + padding_y as isize;
            let lx1 = (note.leader_end.x * pixel_scale_x) as isize + padding_x as isize;
            let ly1 = (note.leader_end.y * pixel_scale_y) as isize + padding_y as isize;
            // `draw_line` takes isize and clips internally, so negatives are safe to pass and the
            // guard would only drop leaders that are partly on-canvas. A note on the whole diagram
            // has no leader.
            if note.leader_start != note.leader_end {
                canvas.draw_line(lx0, ly0, lx1, ly1);
            }
        }

        // STATE CONCURRENCY-REGION DIVIDERS (bd-dgnm4). `state Big { A --> B  --  C --> D }`
        // declares two regions running in parallel, and the `--` separator is SYNTAX the author
        // wrote, not decoration. The layout records each boundary in
        // `extensions.cluster_dividers` (built by `build_state_cluster_dividers`, keyed on the
        // `__state_region_` subgraphs the `--` creates); fm-render-svg drew one dashed line per
        // divider and fm-render-canvas now does too, but this surface referenced that extension
        // NOWHERE — so the two regions ran together into one box and a terminal reader could not
        // tell there were two.
        //
        // Drawn on the CANVAS layer rather than the text overlay for the reason the gantt today
        // marker gives above: the overlay carries state names, and a rule written there would erase
        // one. A divider is worth less than the label it would cover.
        //
        // Dash gaps survive quantisation in both axes: Braille uses two pixels per column but
        // four per row, so a vertical boundary needs a longer cadence than a horizontal one.
        // A solid rule would read as another enclosing frame instead of a concurrent region.
        for divider in &layout.extensions.cluster_dividers {
            let x0 = (divider.start.x * pixel_scale_x) as isize + padding_x as isize;
            let y0 = (divider.start.y * pixel_scale_y) as isize + padding_y as isize;
            let x1 = (divider.end.x * pixel_scale_x) as isize + padding_x as isize;
            let y1 = (divider.end.y * pixel_scale_y) as isize + padding_y as isize;
            Self::draw_dashed_segment(&mut canvas, x0, y0, x1, y1);
        }

        // Render layout bands based on their kind.
        for band in &layout.extensions.bands {
            // Journey sections already have cluster frames. Its per-task Lane bands are
            // grouping metadata, not sequence lifelines through each card's content.
            if layout.extensions.journey.is_some() {
                continue;
            }
            use fm_layout::LayoutBandKind;
            let bx = (band.bounds.x * pixel_scale_x) as isize + padding_x as isize;
            let by = (band.bounds.y * pixel_scale_y) as isize + padding_y as isize;
            let bw = (band.bounds.width * pixel_scale_x) as isize;
            let bh = (band.bounds.height * pixel_scale_y) as isize;

            match band.kind {
                LayoutBandKind::Lane => {
                    // Sequence lifeline: dashed vertical line at band center.
                    let cx = bx + bw / 2;
                    let dash = 3_isize;
                    let mut y_pos = by;
                    while y_pos < by + bh {
                        let end = (y_pos + dash).min(by + bh);
                        canvas.draw_line(cx, y_pos, cx, end);
                        y_pos += dash * 2;
                    }
                }
                LayoutBandKind::Section => {
                    // Gantt section: horizontal top/bottom border lines.
                    canvas.draw_line(bx, by, bx + bw, by);
                    canvas.draw_line(bx, by + bh, bx + bw, by + bh);
                }
                LayoutBandKind::Column => {
                    // Kanban column: vertical separator on right edge.
                    canvas.draw_line(bx + bw, by, bx + bw, by + bh);
                }
            }
        }

        // TREEMAP tiles and the RADAR wheel (bd-dw450). Both families put their whole diagram in a
        // layout extension that only fm-render-svg read, so a `treemap` or `radar-beta` document
        // rendered to the terminal as a completely BLANK canvas — no error, no warning, nothing to
        // suggest the diagram had been understood perfectly one layer earlier.
        //
        // Drawn here, in the geometry pass, for the same reason bands are: this is where layout
        // coordinates become canvas pixels. The labels go on in `overlay_labels` with the rest of
        // the text.
        for tile in &layout.extensions.treemap_tiles {
            let tx = (tile.bounds.x * pixel_scale_x) as isize + padding_x as isize;
            let ty = (tile.bounds.y * pixel_scale_y) as isize + padding_y as isize;
            let tw = (tile.bounds.width * pixel_scale_x) as isize;
            let th = (tile.bounds.height * pixel_scale_y) as isize;
            if tw <= 0 || th <= 0 {
                continue;
            }
            // Outline only, never a fill: a treemap nests, so filling a section would bury every
            // child it contains under its own parent.
            canvas.draw_line(tx, ty, tx + tw, ty);
            canvas.draw_line(tx, ty + th, tx + tw, ty + th);
            canvas.draw_line(tx, ty, tx, ty + th);
            canvas.draw_line(tx + tw, ty, tx + tw, ty + th);
        }

        if let Some(radar) = layout.extensions.radar.as_ref() {
            let to_cell = |x: f32, y: f32| {
                (
                    (x * pixel_scale_x) as isize + padding_x as isize,
                    (y * pixel_scale_y) as isize + padding_y as isize,
                )
            };
            let (cx, cy) = to_cell(radar.center.x, radar.center.y);

            // Graticule. Sampled as a closed polyline rather than drawn as a shape, because the
            // canvas has straight segments and nothing else — 48 samples is well past the point
            // where a braille cell can tell a circle from a polygon.
            let ring_samples = 48_usize;
            for &ring in &radar.rings {
                let mut previous: Option<(isize, isize)> = None;
                let mut first: Option<(isize, isize)> = None;
                for step in 0..ring_samples {
                    let angle = std::f32::consts::TAU * step as f32 / ring_samples as f32;
                    let point = to_cell(
                        ring.mul_add(angle.cos(), radar.center.x),
                        ring.mul_add(angle.sin(), radar.center.y),
                    );
                    if let Some((px, py)) = previous {
                        canvas.draw_line(px, py, point.0, point.1);
                    } else {
                        first = Some(point);
                    }
                    previous = Some(point);
                }
                if let (Some((px, py)), Some((fx, fy))) = (previous, first) {
                    canvas.draw_line(px, py, fx, fy);
                }
            }

            // Spokes.
            for axis in &radar.axes {
                let (tx, ty) = to_cell(axis.tip.x, axis.tip.y);
                canvas.draw_line(cx, cy, tx, ty);
            }

            // Each series, closed. Straight segments here even though SVG smooths the default
            // graticule: a cubic through three braille cells is the same three cells, so spending
            // the arithmetic would buy nothing and the vertices are what carry the data.
            for curve in &radar.curves {
                let points: Vec<(isize, isize)> = curve
                    .points
                    .iter()
                    .map(|point| to_cell(point.x, point.y))
                    .collect();
                for index in 0..points.len() {
                    let (x0, y0) = points[index];
                    let (x1, y1) = points[(index + 1) % points.len()];
                    canvas.draw_line(x0, y0, x1, y1);
                }
            }
        }

        // The gantt TODAY MARKER: a vertical line across the chart at the supplied date (bd-t1jj).
        //
        // `extensions.gantt_day_axis` is the only thing that answers "where is a given DATE on this
        // chart", and this renderer referenced it nowhere — so a terminal gantt drew no today line
        // while the same source exported to SVG drew one, and `todayMarker off`, which a user writes
        // precisely to turn the line off, was equally invisible because there was nothing to turn
        // off.
        //
        // Drawn on the CANVAS layer, not the text overlay below, deliberately: the overlay writes
        // task names and axis dates, and a marker written there would erase one of them. That is the
        // trade bd-u3fo's kanban case warned about — one piece of dropped content swapped for
        // another — and a marker is worth less than the name it would cover.
        //
        // Four conditions, mirroring the SVG and canvas arms so no two backends disagree about
        // whether a marker belongs: the date is supplied (never the clock, see the config field),
        // it parses as a calendar date via the SAME `parse_iso_day_number` the layout used to place
        // the bars (done once in `ResolvedConfig::resolve`, so this file holds no second copy of
        // that arithmetic), it falls inside the charted span, and `todayMarker off` suppresses it.
        // The x comes from `axis.x_for_day` and is never re-derived here — `LayoutGanttDayAxis`'s
        // own doc warns that re-deriving day positions is how a marker and its axis come to
        // disagree about where a day is.
        if let (Some(day), Some(axis)) = (
            self.config.gantt_today_day,
            layout.extensions.gantt_day_axis,
        ) {
            let disabled = ir
                .gantt_meta
                .as_ref()
                .and_then(|meta| meta.today_marker_style.as_deref())
                .is_some_and(|style| style.trim().eq_ignore_ascii_case("off"));
            if !disabled && let Some(marker_x) = axis.x_for_day(day) {
                // `draw_line` takes `isize` and clips internally. Casting to `usize` here would wrap
                // a negative coordinate into an enormous positive one and lose the marker entirely —
                // the same mistake the state-note leader made in this file (1d7324f7).
                let mx = (marker_x * pixel_scale_x) as isize + padding_x as isize;
                let top = (layout.bounds.y * pixel_scale_y) as isize + padding_y as isize;
                let bottom = ((layout.bounds.y + layout.bounds.height) * pixel_scale_y) as isize
                    + padding_y as isize;
                canvas.draw_line(mx, top, mx, bottom);
            }
        }

        // Render activation bars on sequence lifelines.
        for bar in &layout.extensions.activation_bars {
            let bx = (bar.bounds.x * pixel_scale_x) as usize + padding_x;
            let by = (bar.bounds.y * pixel_scale_y) as usize + padding_y;
            let bw = (bar.bounds.width * pixel_scale_x) as usize;
            let bh = (bar.bounds.height * pixel_scale_y) as usize;
            canvas.draw_rect(bx, by, bw.max(1), bh.max(1));
        }

        // Render sequence fragment boxes (loop/alt/par, etc.).
        for (fragment_index, fragment) in layout.extensions.sequence_fragments.iter().enumerate() {
            let fx = (fragment.bounds.x * pixel_scale_x) as usize + padding_x;
            let fy = (fragment.bounds.y * pixel_scale_y) as usize + padding_y;
            let fw = (fragment.bounds.width * pixel_scale_x) as usize;
            let fh = (fragment.bounds.height * pixel_scale_y) as usize;
            if fw > 2 && fh > 2 {
                canvas.draw_rect(fx, fy, fw, fh);
                for (branch_y, _) in sequence_fragment_branches(ir, layout, fragment_index) {
                    let row = ((branch_y * pixel_scale_y) as isize + padding_y as isize)
                        .clamp((fy + 1) as isize, (fy + fh - 2) as isize);
                    Self::draw_dashed_segment(
                        &mut canvas,
                        (fx + 1) as isize,
                        row,
                        (fx + fw - 2) as isize,
                        row,
                    );
                }
            }
        }

        // Render sequence notes as small rectangles.
        for note in &layout.extensions.sequence_notes {
            let nx = (note.bounds.x * pixel_scale_x) as usize + padding_x;
            let ny = (note.bounds.y * pixel_scale_y) as usize + padding_y;
            let nw = (note.bounds.width * pixel_scale_x) as usize;
            let nh = (note.bounds.height * pixel_scale_y) as usize;
            if nw > 1 && nh > 1 {
                canvas.draw_rect(nx, ny, nw.max(1), nh.max(1));
            }
        }

        for marker in &layout.extensions.sequence_lifecycle_markers {
            match marker.kind {
                fm_layout::LayoutSequenceLifecycleMarkerKind::Destroy => {
                    let half = ((marker.size * pixel_scale_x.max(pixel_scale_y)) * 0.5) as isize;
                    let cx = (marker.center.x * pixel_scale_x) as isize + padding_x as isize;
                    let cy = (marker.center.y * pixel_scale_y) as isize + padding_y as isize;
                    let reach = half.max(1);
                    canvas.draw_line(cx - reach, cy - reach, cx + reach, cy + reach);
                    canvas.draw_line(cx - reach, cy + reach, cx + reach, cy - reach);
                }
            }
        }

        // Connection dots are independent of the message stroke and use the same measured
        // positions as the vector renderers, including counter clearance and self messages.
        let central_metrics = (ir.diagram_type == fm_core::DiagramType::Sequence)
            .then(fm_core::FontMetrics::default_metrics);

        // Render edges.
        for edge_path in &layout.edges {
            if is_invisible_edge(ir, edge_path) {
                continue;
            }
            let tag = next_tag(styles.edge_stroke_style(edge_path.edge_index));
            canvas.set_paint_tag(tag);
            self.render_edge_canvas(
                &mut canvas,
                ir,
                edge_path,
                pixel_scale_x,
                pixel_scale_y,
                padding_x,
                padding_y,
            );
            canvas.set_paint_tag(0);
        }

        // Render nodes.
        for node_box in &layout.nodes {
            let tag = next_tag(styles.node_border_style(node_box.node_index));
            canvas.set_paint_tag(tag);
            self.render_node_canvas(
                &mut canvas,
                ir,
                node_box,
                pixel_scale_x,
                pixel_scale_y,
                padding_x,
                padding_y,
                caption_pushes
                    .get(&node_box.node_index)
                    .copied()
                    .unwrap_or(0),
            );
            canvas.set_paint_tag(0);
        }
        for node_box in &layout.extensions.sequence_mirror_headers {
            // Sequence mirror headers are never inside a C4 boundary, so no push applies.
            let tag = next_tag(styles.node_border_style(node_box.node_index));
            canvas.set_paint_tag(tag);
            self.render_node_canvas(
                &mut canvas,
                ir,
                node_box,
                pixel_scale_x,
                pixel_scale_y,
                padding_x,
                padding_y,
                0,
            );
            canvas.set_paint_tag(0);
        }

        // A creation header shares its center with the first target connection. Paint dots
        // above all node geometry and retain their occupied cells across the text overlay.
        // The mask is allocated only when a visible central connection is actually emitted.
        let mut central_mask = None;
        if let Some(metrics) = &central_metrics {
            for edge in &layout.edges {
                if edge_has_hidden_stroke(ir, edge) {
                    continue;
                }
                for marker in fm_layout::LayoutSequenceCentralMarker::for_edge(ir, edge, metrics) {
                    let Some((x, y)) = Self::padded_raster_point(
                        (
                            marker.center.x * pixel_scale_x,
                            marker.center.y * pixel_scale_y,
                        ),
                        (padding_x, padding_y),
                    ) else {
                        continue;
                    };
                    let radius = marker.radius * pixel_scale_x.min(pixel_scale_y);
                    if !radius.is_finite() {
                        continue;
                    }
                    let radius = (radius.round() as isize).max(1);
                    let (width, height) = canvas.pixel_dimensions();
                    let (wide_x, wide_y, wide_radius) = (x as i128, y as i128, radius as i128);
                    // Cull by the circle's extent, not just its center: a boundary dot may
                    // still paint visible pixels. Widen before adding the radius so an extreme
                    // supplied endpoint never reaches fill_circle's unchecked center offsets.
                    if width == 0
                        || height == 0
                        || wide_x + wide_radius < 0
                        || wide_y + wide_radius < 0
                        || wide_x - wide_radius >= width as i128
                        || wide_y - wide_radius >= height as i128
                    {
                        continue;
                    }
                    canvas.fill_circle(x, y, radius);
                    central_mask
                        .get_or_insert_with(|| {
                            Canvas::new(cell_width, cell_height, self.config.render_mode)
                        })
                        .fill_circle(x, y, radius);
                }
            }
        }

        // Render the canvas straight to its char grid (skipping the String the overlay would re-parse)
        // and overlay labels.
        let mut base_grid = canvas.render_char_grid();
        let mut style_grid = vec![vec![TermCellStyle::default(); cell_width]; cell_height];
        if track_styles {
            if self.config.show_clusters {
                let ancestor_pushes = c4_cluster_pushes(ir, &layout.clusters);
                for (index, cluster_box) in layout.clusters.iter().enumerate() {
                    let fill_style = styles.cluster_fill_style(cluster_box.cluster_index);
                    if !fill_style.has_sgr() {
                        continue;
                    }
                    let (x, y, w, h) = self.bounds_to_cells(&cluster_box.bounds, scale_x, scale_y);
                    let y = y + ancestor_pushes.get(&index).copied().unwrap_or(0);
                    if w >= 3 && h >= 3 {
                        for row_styles in style_grid
                            .iter_mut()
                            .take((y + h - 1).min(cell_height))
                            .skip(y + 1)
                        {
                            for cell_style in row_styles
                                .iter_mut()
                                .take((x + w - 1).min(cell_width))
                                .skip(x + 1)
                            {
                                *cell_style = fill_style;
                            }
                        }
                    }
                }
            }
            for node_box in &layout.nodes {
                if ir
                    .nodes
                    .get(node_box.node_index)
                    .is_some_and(is_layout_only_node)
                {
                    continue;
                }
                let (x, y, w, h) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
                let y = y + caption_pushes
                    .get(&node_box.node_index)
                    .copied()
                    .unwrap_or(0);
                let fill_style = styles.node_fill_style(node_box.node_index);
                if w >= 3 && h >= 3 {
                    for row_styles in style_grid
                        .iter_mut()
                        .take((y + h - 1).min(cell_height))
                        .skip(y + 1)
                    {
                        for cell_style in row_styles
                            .iter_mut()
                            .take((x + w - 1).min(cell_width))
                            .skip(x + 1)
                        {
                            *cell_style = fill_style;
                        }
                    }
                }
            }
            for (cy, row) in base_grid.iter().enumerate().take(cell_height) {
                for (cx, &glyph) in row.iter().enumerate().take(cell_width) {
                    if blank_terminal_cell(glyph) {
                        continue;
                    }
                    let tag = canvas.cell_tag(cx, cy) as usize;
                    if tag > 0
                        && let Some(&tag_style) = tag_styles.get(tag)
                        && tag_style.has_sgr()
                    {
                        style_grid[cy][cx].fg = tag_style.fg;
                        style_grid[cy][cx].source = tag_style.source;
                    }
                }
            }
        }
        let mut central_foreground = Vec::new();
        if let Some(mask) = central_mask {
            for (y, row) in mask.render_char_grid().into_iter().enumerate() {
                for (x, glyph) in row.into_iter().enumerate() {
                    if !blank_terminal_cell(glyph) {
                        central_foreground.push((x, y, base_grid[y][x]));
                    }
                }
            }
        }
        let central_cells = central_foreground.iter().map(|&(x, y, _)| (x, y)).collect();
        central_foreground.extend(self.overlay_edge_markers(
            &mut base_grid,
            Some(&mut style_grid),
            &styles,
            ir,
            layout,
            scale_x,
            scale_y,
            &[],
            &central_cells,
        ));
        let (cells, mut output, occluded_edge_label_count) = self.overlay_labels(
            base_grid,
            style_grid,
            &styles,
            ir,
            layout,
            cell_width,
            cell_height,
            scale_x,
            scale_y,
            &central_foreground,
        );
        let styled_rows = cells.styled_rows();
        let debug_metrics = self
            .config
            .debug_overlay
            .then(|| TermDebugMetrics::from_layout(ir, layout));
        if let Some(metrics) = debug_metrics {
            overlay_debug_panel(&mut output, cell_width, cell_height, metrics);
        }
        let (legend_rows, legend_width) = if self.config.show_labels {
            append_c4_legend(&mut output, ir)
        } else {
            (0, 0)
        };
        let (links_rows, links_width) =
            append_footnote_links(&mut output, ir, self.config.link_mode);

        TermRenderResult {
            output,
            width: cell_width.max(legend_width).max(links_width),
            height: cell_height + legend_rows + links_rows,
            tier: self.config.tier,
            render_mode: self.config.render_mode,
            node_count: layout.nodes.len(),
            edge_count: layout.edges.len(),
            occluded_node_count: count_occluded_nodes(
                &layout.nodes,
                scale_x,
                scale_y,
                cell_width,
                cell_height,
            ),
            occluded_edge_label_count,
            debug_metrics,
            cells,
            styled_rows,
            style_diagnostics: styles.diagnostics,
        }
    }

    /// Canvas size, growing toward the viewport only while nodes are still being lost.
    ///
    /// `base_scale` used to act as an absolute CEILING: the canvas was `bounds * base_scale` and the
    /// terminal could only clamp that DOWN, so a 400x400 terminal produced the same 47x40 canvas —
    /// and lost the same 12 nodes — as an 80x400 one. Enlarging the terminal bought nothing, which
    /// left a user with a clipped diagram no remedy at all.
    ///
    /// The growth is gated on `count_occluded_nodes`, the same measure the result reports, so a
    /// diagram that already fits is left EXACTLY as it was: the loop exits before the first step
    /// and the returned tuple is the old one, byte for byte. Only a diagram that was actually
    /// losing nodes moves, and only until the loss stops or the viewport runs out.
    fn fit_cell_dimensions(
        &self,
        bounds: &fm_layout::LayoutRect,
        direction: GraphDirection,
        nodes: &[fm_layout::LayoutNodeBox],
    ) -> (usize, usize, f32, f32) {
        let base = self.cell_dimensions_scaled(bounds, direction, 1.0);
        let occluded =
            |d: (usize, usize, f32, f32)| count_occluded_nodes(nodes, d.2, d.3, d.0, d.1);
        if occluded(base) == 0 {
            return base;
        }

        let mut best = base;
        let mut mult = 1.0_f32;
        // Doubling reaches any usable terminal in a handful of steps; the loop also stops as soon
        // as growing stops changing the size, which is what "the viewport is exhausted" looks like.
        for _ in 0..8 {
            mult *= 2.0;
            let candidate = self.cell_dimensions_scaled(bounds, direction, mult);
            if candidate.0 == best.0 && candidate.1 == best.1 {
                break;
            }
            best = candidate;
            if occluded(candidate) == 0 {
                break;
            }
        }
        best
    }

    fn cell_dimensions_scaled(
        &self,
        bounds: &fm_layout::LayoutRect,
        direction: GraphDirection,
        mult: f32,
    ) -> (usize, usize, f32, f32) {
        let padding_total = self.config.padding * 2;
        let max_width = self.config.cols.saturating_sub(padding_total).max(1);
        let max_height = self.config.rows.saturating_sub(padding_total).max(1);
        let base_scale = match self.config.tier {
            MermaidTier::Compact => 0.15,
            MermaidTier::Normal => 0.2,
            MermaidTier::Rich | MermaidTier::Auto => 0.25,
        };

        let base_width = (bounds.width * base_scale * mult) as usize;
        let base_height = (bounds.height * base_scale * mult) as usize;

        // Adjust for direction (LR/RL diagrams are wider).
        let (width, height) = match direction {
            GraphDirection::LR | GraphDirection::RL => (
                base_width.max(20).min(max_width),
                base_height.max(10).min(max_height),
            ),
            _ => (
                base_width.max(15).min(max_width),
                base_height.max(15).min(max_height),
            ),
        };

        // Calculate fitted scale factors for the diagram content.
        let scale_x = if bounds.width > 0.0 {
            width as f32 / bounds.width
        } else {
            1.0
        };
        let scale_y = if bounds.height > 0.0 {
            height as f32 / bounds.height
        } else {
            1.0
        };

        (
            width.saturating_add(padding_total),
            height.saturating_add(padding_total),
            scale_x,
            scale_y,
        )
    }

    fn render_cluster_cell(
        &self,
        buffer: &mut CellBuffer,
        ir: &MermaidDiagramIr,
        cluster_box: &LayoutClusterBox,
        scale_x: f32,
        scale_y: f32,
        styles: &ResolvedDiagramStyles,
    ) {
        let (x, y, w, h) = self.bounds_to_cells(&cluster_box.bounds, scale_x, scale_y);
        if w < 3 || h < 3 {
            return;
        }

        let glyphs = &self.cluster_glyphs;

        // Paint interior cluster fill before drawing borders.
        let fill_style = styles.cluster_fill_style(cluster_box.cluster_index);
        if fill_style.has_sgr() {
            buffer.fill_style_rect(x + 1, y + 1, w - 2, h - 2, fill_style);
        }

        let border_style = styles.cluster_border_style(cluster_box.cluster_index);
        buffer.current_style = border_style;

        // Top border.
        buffer.set(x, y, glyphs.corner_tl);
        for dx in 1..w - 1 {
            buffer.set(x + dx, y, glyphs.border_h);
        }
        buffer.set(x + w - 1, y, glyphs.corner_tr);

        // Side borders.
        for dy in 1..h - 1 {
            buffer.set(x, y + dy, glyphs.border_v);
            buffer.set(x + w - 1, y + dy, glyphs.border_v);
        }

        // Bottom border.
        buffer.set(x, y + h - 1, glyphs.corner_bl);
        for dx in 1..w - 1 {
            buffer.set(x + dx, y + h - 1, glyphs.border_h);
        }
        buffer.set(x + w - 1, y + h - 1, glyphs.corner_br);
        buffer.current_style = TermCellStyle::default();

        if ir.diagram_type == fm_core::DiagramType::Kanban {
            // Kanban titles and WIP status share the measured, width-aware overlay below.
            return;
        }

        // Cluster title if available.
        let title_text = cluster_box.title.as_deref().or_else(|| {
            ir.clusters
                .get(cluster_box.cluster_index)
                .and_then(|cluster| cluster.title)
                .and_then(|label_id| ir.labels.get(label_id.0))
                .map(|label| label.text.as_str())
        });

        if let Some(title_text) = title_text {
            let title = self.truncate_label(title_text);
            let title_x = x + 2;
            buffer.set_label_styled(
                title_x,
                y,
                &title,
                w.saturating_sub(3),
                styles.cluster_label_style(cluster_box.cluster_index),
            );
        }
    }

    fn render_edge_cell(
        &self,
        buffer: &mut CellBuffer,
        ir: &MermaidDiagramIr,
        edge_path: &LayoutEdgePath,
        scale_x: f32,
        scale_y: f32,
        styles: &ResolvedDiagramStyles,
    ) {
        if edge_path.points.len() < 2 || edge_path.bundled || is_invisible_edge(ir, edge_path) {
            return;
        }

        let stroke = edge_stroke(ir, edge_path);
        if stroke == EdgeStroke::Hidden {
            return;
        }

        buffer.current_style = styles.edge_stroke_style(edge_path.edge_index);

        // Draw line segments.
        for window in painted_route(ir, edge_path).points.windows(2) {
            let Some((x0, y0)) = self.line_point_to_cells(&window[0], scale_x, scale_y) else {
                continue;
            };
            let Some((x1, y1)) = self.line_point_to_cells(&window[1], scale_x, scale_y) else {
                continue;
            };
            self.draw_raster_line_cell(buffer, RasterLine::signed(x0, y0, x1, y1), stroke);
        }

        for (x, y, glyph) in self
            .edge_marker_cells(ir, edge_path, scale_x, scale_y)
            .into_iter()
            .flatten()
        {
            buffer.set(x, y, glyph);
        }

        buffer.current_style = TermCellStyle::default();
    }

    fn render_sequence_central_markers_cell(
        &self,
        buffer: &mut CellBuffer,
        ir: &MermaidDiagramIr,
        edge_path: &LayoutEdgePath,
        metrics: &fm_core::FontMetrics,
        (scale_x, scale_y): (f32, f32),
    ) {
        if edge_stroke(ir, edge_path) == EdgeStroke::Hidden {
            return;
        }
        let markers: std::collections::BTreeSet<_> =
            fm_layout::LayoutSequenceCentralMarker::for_edge(ir, edge_path, metrics)
                .filter_map(|marker| self.marker_point_to_cells(&marker.center, scale_x, scale_y))
                .collect();
        if markers.is_empty() {
            return;
        }
        for (index, endpoint) in self
            .edge_marker_cells(ir, edge_path, scale_x, scale_y)
            .into_iter()
            .enumerate()
        {
            let Some((x, y, glyph)) = endpoint else {
                continue;
            };
            if !markers.contains(&(x, y)) {
                continue;
            }
            // A circle and an arrowhead cannot share a character. Keep the circle on the
            // lifeline and retain the semantic glyph on the adjacent message segment.
            if let Some((arrow_x, arrow_y)) = self.edge_marker_inward_cell(
                edge_path,
                index == 0,
                (x, y),
                (scale_x, scale_y),
                &markers,
            ) {
                buffer.set(arrow_x, arrow_y, glyph);
            }
        }
        let glyph = if self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii {
            'o'
        } else {
            '●'
        };
        // Under extreme compression two endpoints can occupy one cell; preserve the explicit
        // connection symbol rather than allowing a later arrowhead to erase it.
        for (x, y) in markers {
            buffer.set(x, y, glyph);
        }
    }

    fn draw_line_cell(
        &self,
        buffer: &mut CellBuffer,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
        stroke: EdgeStroke,
    ) {
        self.draw_raster_line_cell(buffer, RasterLine::unsigned(x0, y0, x1, y1), stroke);
    }

    fn draw_raster_line_cell(&self, buffer: &mut CellBuffer, line: RasterLine, stroke: EdgeStroke) {
        if stroke == EdgeStroke::Hidden {
            return;
        }
        let glyphs = &self.edge_glyphs;
        let (dx, dy) = line.delta();
        let line_char = if matches!(stroke, EdgeStroke::Dotted | EdgeStroke::ThickDotted) {
            if stroke == EdgeStroke::ThickDotted
                && !matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii)
            {
                if dx == 0 { '┋' } else { '┉' }
            } else if dx == 0 {
                glyphs.dotted_v
            } else {
                glyphs.dotted_h
            }
        } else if stroke == EdgeStroke::Thick {
            match (self.config.glyph_mode, dx == 0) {
                (fm_core::MermaidGlyphMode::Ascii, true) => '#',
                (fm_core::MermaidGlyphMode::Ascii, false) => '=',
                (_, true) => '┃',
                (_, false) => '━',
            }
        } else if dx == 0 {
            glyphs.line_v
        } else if dy == 0 {
            glyphs.line_h
        } else if dx.abs() == dy.abs() {
            // Check for perfect diagonal
            if (dx > 0) == (dy > 0) {
                glyphs.line_diag_nw
            } else {
                glyphs.line_diag_ne
            }
        } else {
            // Default to horizontal for mixed diagonal segments in cell mode
            glyphs.line_h
        };

        line.visit(buffer.width, buffer.height, |x, y| {
            buffer.set(x, y, line_char)
        });
    }

    /// Use the same f32 grid projection as shafts and central dots, with checked padding for
    /// extreme supplied routes. Truncating an f64 product instead moves 10 * 0.7 to cell 6, not 7.
    fn marker_point_to_cells(
        &self,
        point: &fm_layout::LayoutPoint,
        scale_x: f32,
        scale_y: f32,
    ) -> Option<(usize, usize)> {
        let (x, y) = self.line_point_to_cells(point, scale_x, scale_y)?;
        Some((usize::try_from(x).ok()?, usize::try_from(y).ok()?))
    }

    /// Share semantic endpoint resolution with the vector renderers, including a distinct
    /// co-arrow at the other end. Use the unquantized tangent so short segments keep direction.
    fn edge_marker_cells(
        &self,
        ir: &MermaidDiagramIr,
        path: &LayoutEdgePath,
        scale_x: f32,
        scale_y: f32,
    ) -> [Option<(usize, usize, char)>; 2] {
        let Some(edge) = ir.edges.get(path.edge_index) else {
            return [None; 2];
        };
        if path.bundled
            || edge_stroke(ir, path) == EdgeStroke::Hidden
            || path
                .points
                .iter()
                .any(|point| !point.x.is_finite() || !point.y.is_finite())
        {
            return [None; 2];
        }
        let Some(endpoints) = fm_layout::edge_paths::emit_diagram_edge_path(
            ir,
            path.edge_index,
            &path.points,
            |_| {},
        ) else {
            return [None; 2];
        };
        let (start, end) = fm_layout::edge_marker_kinds(edge, path.reversed);
        [(start, endpoints.start, -1.0), (end, endpoints.end, 1.0)].map(|(kind, endpoint, sign)| {
            let (x, y) = self.marker_point_to_cells(&endpoint.point, scale_x, scale_y)?;
            let dx = f64::from(endpoint.tangent.x) * f64::from(scale_x) * sign;
            let dy = f64::from(endpoint.tangent.y) * f64::from(scale_y) * sign;
            if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
                return None;
            }
            Some((x, y, self.marker_glyph(kind, dx, dy)?))
        })
    }

    fn marker_glyph(&self, kind: MarkerKind, dx: f64, dy: f64) -> Option<char> {
        if kind == MarkerKind::None || kind.is_er_cardinality() {
            // Cell output retains exact cardinality captions; subcell output also draws the
            // shared ER geometry. An unavailable crow's foot must never become an arrow.
            return None;
        }
        let ascii = self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii;
        let direction = if dx.abs() > dy.abs() {
            if dx > 0.0 { 0 } else { 1 }
        } else if dy > 0.0 {
            2
        } else {
            3
        };
        let arrow = [
            self.edge_glyphs.arrow_right,
            self.edge_glyphs.arrow_left,
            self.edge_glyphs.arrow_down,
            self.edge_glyphs.arrow_up,
        ][direction];
        Some(match kind {
            MarkerKind::Circle => self.edge_glyphs.circle_head,
            MarkerKind::Cross => self.edge_glyphs.cross_head,
            MarkerKind::Diamond => {
                if ascii {
                    '*'
                } else {
                    '◆'
                }
            }
            MarkerKind::DiamondOpen => {
                if ascii {
                    'o'
                } else {
                    '◇'
                }
            }
            MarkerKind::Lollipop | MarkerKind::LollipopStart => {
                if ascii {
                    'o'
                } else {
                    '○'
                }
            }
            MarkerKind::TriangleOpen | MarkerKind::TriangleOpenStart if !ascii => {
                ['▷', '◁', '▽', '△'][direction]
            }
            MarkerKind::Open if !ascii => ['→', '←', '↓', '↑'][direction],
            MarkerKind::HalfArrowTop | MarkerKind::StickArrowTop if !ascii => {
                ['⇀', '↽', '⇂', '↿'][direction]
            }
            MarkerKind::HalfArrowBottom | MarkerKind::StickArrowBottom if !ascii => {
                ['⇁', '↼', '⇃', '↾'][direction]
            }
            _ => arrow,
        })
    }

    /// Find room on the adjacent segment, strictly before its bend/opposite endpoint. Walk
    /// both coordinates so diagonal arrows remain on their shaft after clearing a dot's mask.
    fn edge_marker_inward_cell(
        &self,
        path: &LayoutEdgePath,
        at_start: bool,
        anchor: (usize, usize),
        (scale_x, scale_y): (f32, f32),
        occupied: &std::collections::BTreeSet<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        let project = |point| self.marker_point_to_cells(point, scale_x, scale_y);
        let inner = if at_start {
            path.points
                .iter()
                .filter_map(project)
                .find(|point| *point != anchor)
        } else {
            path.points
                .iter()
                .rev()
                .filter_map(project)
                .find(|point| *point != anchor)
        }?;
        // Wide signed accumulators keep differences and doubled error safe for usize inputs.
        let (mut x, mut y) = (anchor.0 as i128, anchor.1 as i128);
        let (to_x, to_y) = (inner.0 as i128, inner.1 as i128);
        let dx = (to_x - x).abs();
        let dy = -(to_y - y).abs();
        let sx = if x < to_x { 1 } else { -1 };
        let sy = if y < to_y { 1 } else { -1 };
        let mut error = dx + dy;
        while (x, y) != (to_x, to_y) {
            let twice = error * 2;
            if twice >= dy {
                error += dy;
                x += sx;
            }
            if twice <= dx {
                error += dx;
                y += sy;
            }
            let cell = (x as usize, y as usize);
            if cell == inner {
                return None;
            }
            if !occupied.contains(&cell) {
                return Some(cell);
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn overlay_edge_markers(
        &self,
        grid: &mut [Vec<char>],
        mut style_grid: Option<&mut Vec<Vec<TermCellStyle>>>,
        styles: &ResolvedDiagramStyles,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        scale_x: f32,
        scale_y: f32,
        protected: &[(usize, usize, usize, usize)],
        central_cells: &std::collections::BTreeSet<(usize, usize)>,
    ) -> Vec<(usize, usize, char)> {
        // State and lifecycle marks retain priority over a coincident connector endpoint.
        let semantic_cells: std::collections::BTreeSet<_> = layout
            .nodes
            .iter()
            .filter(|node| self.state_marker_cell_glyph(ir, node.node_index).is_some())
            .map(|node| self.point_to_cells(&node.bounds.center(), scale_x, scale_y))
            .chain(
                layout
                    .extensions
                    .sequence_lifecycle_markers
                    .iter()
                    .map(|marker| self.point_to_cells(&marker.center, scale_x, scale_y)),
            )
            .collect();
        let mut foreground = Vec::new();
        for path in &layout.edges {
            let edge_style = styles.edge_stroke_style(path.edge_index);
            for (index, endpoint) in self
                .edge_marker_cells(ir, path, scale_x, scale_y)
                .into_iter()
                .enumerate()
            {
                let Some((mut x, mut y, glyph)) = endpoint else {
                    continue;
                };
                if semantic_cells.contains(&(x, y)) {
                    continue;
                }
                let displaced = central_cells.contains(&(x, y));
                if displaced {
                    let Some(cell) = self.edge_marker_inward_cell(
                        path,
                        index == 0,
                        (x, y),
                        (scale_x, scale_y),
                        central_cells,
                    ) else {
                        continue;
                    };
                    (x, y) = cell;
                }
                if semantic_cells.contains(&(x, y))
                    || protected.iter().any(|&(left, top, right, bottom)| {
                        x >= left && x < right && y >= top && y < bottom
                    })
                {
                    continue;
                }
                if let Some(cell) = grid.get_mut(y).and_then(|row| row.get_mut(x)) {
                    *cell = glyph;
                    if edge_style.has_sgr()
                        && let Some(sg) = style_grid.as_deref_mut()
                        && let Some(style_cell) = sg.get_mut(y).and_then(|row| row.get_mut(x))
                    {
                        style_cell.fg = edge_style.fg;
                        style_cell.source = edge_style.source;
                    }
                    if displaced {
                        // Created participant headers must not erase the arrow beside their dot.
                        foreground.push((x, y, glyph));
                    }
                }
            }
        }
        foreground
    }

    fn state_marker_cell_glyph(&self, ir: &MermaidDiagramIr, node_index: usize) -> Option<char> {
        if ir.diagram_type != fm_core::DiagramType::State {
            return None;
        }
        let node = ir.nodes.get(node_index)?;
        if node.hidden || !ir.is_textless_ornament_node(node) {
            return None;
        }
        let ascii = matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii);
        match node.shape {
            NodeShape::FilledCircle => Some(if ascii { '*' } else { '●' }),
            NodeShape::DoubleCircle => Some(if ascii { '@' } else { '◉' }),
            _ => None,
        }
    }

    /// Keep participant names in the shared caption band rather than through the UML symbol.
    /// The same placement is used for initial, creation, and mirrored headers in every mode.
    fn sequence_participant_label_placements(
        &self,
        ir: &MermaidDiagramIr,
        node_box: &LayoutNodeBox,
        bounds: fm_layout::LayoutRect,
        scale: (f32, f32),
    ) -> Vec<(usize, usize, String)> {
        if !self.config.show_labels || bounds.width <= 0.0 || bounds.height <= 0.0 {
            return Vec::new();
        }
        let node = ir.nodes.get(node_box.node_index);
        let Some(label) = self.node_display_label(ir, node, &node_box.node_id) else {
            return Vec::new();
        };
        let (x, y) = self.point_to_cells(
            &fm_layout::LayoutPoint {
                x: bounds.x,
                y: bounds.y,
            },
            scale.0,
            scale.1,
        );
        let width = ((bounds.width * scale.0) as usize).max(1);
        let height = ((bounds.height * scale.1) as usize).max(1);
        let lines: Vec<_> = label.lines().take(height).collect();
        let first_row = y + height.saturating_sub(lines.len()) / 2;
        lines
            .into_iter()
            .enumerate()
            .map(|(offset, line)| {
                let text = self.fit_node_label_line(ir, node, line, width);
                let column = x + width.saturating_sub(text.width()) / 2;
                (column, first_row + offset, text)
            })
            .collect()
    }

    fn overlay_sequence_participant_labels(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        ir: &MermaidDiagramIr,
        node_box: &LayoutNodeBox,
        scale: (f32, f32),
    ) -> bool {
        let Some(kind) = fm_layout::shapes::sequence_participant_kind(ir, node_box.node_index)
        else {
            return false;
        };
        let geometry = fm_layout::shapes::sequence_participant_geometry(node_box.bounds, kind);
        for (column, row, text) in
            self.sequence_participant_label_placements(ir, node_box, geometry.label_bounds, scale)
        {
            if let Some(cells) = grid.get_mut(row) {
                stage_cell_label(cells, labels, (column, row), &text, text.width(), false);
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn render_node_cell(
        &self,
        buffer: &mut CellBuffer,
        ir: &MermaidDiagramIr,
        node_box: &LayoutNodeBox,
        scale_x: f32,
        scale_y: f32,
        measured_card: bool,
        styles: &ResolvedDiagramStyles,
    ) {
        let ir_node = ir.nodes.get(node_box.node_index);
        if ir_node.is_some_and(is_layout_only_node) {
            return;
        }

        if let Some(glyph) = self.state_marker_cell_glyph(ir, node_box.node_index) {
            let (cx, cy) = self.point_to_cells(&node_box.bounds.center(), scale_x, scale_y);
            buffer.current_style = styles.node_border_style(node_box.node_index);
            buffer.set(cx, cy, glyph);
            buffer.current_style = TermCellStyle::default();
            return;
        }

        if let Some(kind) = fm_layout::shapes::sequence_participant_kind(ir, node_box.node_index) {
            let geometry = fm_layout::shapes::sequence_participant_geometry(node_box.bounds, kind);
            if geometry.paths.is_empty() {
                return;
            }
            let (x, y, width, _) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
            let label_top = self
                .point_to_cells(
                    &fm_layout::LayoutPoint {
                        x: geometry.label_bounds.x,
                        y: geometry.label_bounds.y,
                    },
                    scale_x,
                    scale_y,
                )
                .1;
            let symbol_row = self
                .point_to_cells(&geometry.symbol_bounds.center(), scale_x, scale_y)
                .1
                .min(label_top.saturating_sub(1))
                .max(y);
            // At cell resolution a named stereotype is more legible than a compressed UML
            // outline. Narrow headers retain distinct symbols without replacing their names.
            let stereotype = format!("[{}]", kind.as_str());
            let symbol = if stereotype.len() <= width {
                stereotype.as_str()
            } else {
                use fm_layout::shapes::SequenceParticipantKind;
                match kind {
                    SequenceParticipantKind::Actor => "o/\\",
                    SequenceParticipantKind::Boundary => "|o",
                    SequenceParticipantKind::Control => "^o",
                    SequenceParticipantKind::Entity => "o_",
                    SequenceParticipantKind::Database => "[=]",
                    SequenceParticipantKind::Collections => "[+]",
                    SequenceParticipantKind::Queue => "(=)",
                }
            };
            buffer.set_label(
                x + width.saturating_sub(symbol.len()) / 2,
                symbol_row,
                symbol,
                symbol.len(),
            );
            for (column, row, text) in self.sequence_participant_label_placements(
                ir,
                node_box,
                geometry.label_bounds,
                (scale_x, scale_y),
            ) {
                buffer.set_label(column, row, &text, text.width());
            }
            return;
        }

        let (x, y, w, h) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
        if w < 3 || h < 1 {
            return;
        }

        // Get node shape.
        let shape = ir_node.map(|n| n.shape).unwrap_or(NodeShape::Rect);

        if shape == NodeShape::HorizontalBar {
            buffer.current_style = styles.node_border_style(node_box.node_index);
            for row in y..y + h {
                for col in x..x + w {
                    buffer.set(col, row, self.box_glyphs.block_full);
                }
            }
            buffer.current_style = TermCellStyle::default();
            return;
        }

        // Paint interior fill (or reset prior cluster/edge styles inside this node box).
        let node_fill_style = styles.node_fill_style(node_box.node_index);
        if w >= 3 && h >= 3 {
            buffer.fill_style_rect(x + 1, y + 1, w - 2, h - 2, node_fill_style);
        }

        // Border weight and cadence are independent, as on the vector surfaces.
        let stroke = node_stroke(ir, node_box.node_index);
        buffer.current_style = styles.node_border_style(node_box.node_index);
        if stroke != EdgeStroke::Hidden {
            let mut glyphs = self.box_glyphs;
            if matches!(stroke, EdgeStroke::Thick | EdgeStroke::ThickDotted) {
                glyphs = if self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii {
                    BoxGlyphs {
                        horizontal: '=',
                        ..glyphs
                    }
                } else {
                    BoxGlyphs::UNICODE_HEAVY
                };
            }
            if matches!(stroke, EdgeStroke::Dotted | EdgeStroke::ThickDotted) {
                (glyphs.horizontal, glyphs.vertical) =
                    if self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii {
                        if stroke == EdgeStroke::ThickDotted {
                            (':', ':')
                        } else {
                            ('.', '.')
                        }
                    } else if stroke == EdgeStroke::ThickDotted {
                        ('┉', '┋')
                    } else {
                        ('┄', '┆')
                    };
            }
            if !Self::draw_shape_border_with_glyphs(buffer, &glyphs, x, y, w, h, shape) {
                // Project composite symbols and open outlines into the same inclusive cell
                // bounds as compact box glyphs, keeping fixed-size details in layout units.
                let bounds = node_box.bounds;
                let project = |point: fm_layout::LayoutPoint| {
                    let local_x = (point.x - bounds.x) / bounds.width.max(f32::EPSILON);
                    let local_y = (point.y - bounds.y) / bounds.height.max(f32::EPSILON);
                    (
                        (x as f32 + local_x * (w - 1) as f32).round() as isize,
                        (y as f32 + local_y * (h - 1) as f32).round() as isize,
                    )
                };
                let mut collapsed = None;
                let mut has_segment = false;
                visit_node_strokes(bounds, shape, |from, to, _| {
                    let (x0, y0) = project(from);
                    let (x1, y1) = project(to);
                    if (x0, y0) == (x1, y1) {
                        collapsed = Some((x0, y0));
                        return;
                    }
                    has_segment = true;
                    let line = RasterLine::signed(x0, y0, x1, y1);
                    if x0 != x1 && y0 != y1 && stroke == EdgeStroke::Solid {
                        self.draw_raster_line_cell(buffer, line, stroke);
                    } else {
                        // Node borders have their own weight and cadence, including distinct
                        // thin and heavy dots in ASCII. Edge glyphs only supply the diagonals.
                        let glyph = if x0 == x1 {
                            glyphs.vertical
                        } else {
                            glyphs.horizontal
                        };
                        line.visit(buffer.width, buffer.height, |x, y| buffer.set(x, y, glyph));
                    }
                });
                if !has_segment && let Some((cx, cy)) = collapsed {
                    // A fixed-radius symbol can quantize to a single cell in a large diagram.
                    let point = RasterLine::signed(cx, cy, cx, cy);
                    point.visit(buffer.width, buffer.height, |x, y| {
                        buffer.set(x, y, self.edge_glyphs.circle_head);
                    });
                }
            }
        }
        if self.is_selected_node(node_box.node_index) && w >= 2 && h >= 2 {
            let (tl, tr, bl, br) =
                if matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii) {
                    ('#', '#', '#', '#')
                } else {
                    ('╔', '╗', '╚', '╝')
                };
            buffer.set(x, y, tl);
            buffer.set(x + w - 1, y, tr);
            buffer.set(x, y + h - 1, bl);
            buffer.set(x + w - 1, y + h - 1, br);
        }
        buffer.current_style = TermCellStyle::default();

        if measured_card {
            // Full card content is placed once, after both cell and subcell geometry passes.
            return;
        }

        if self.use_cell_compartments(ir_node, w, h) {
            // The shared typed-caption pass runs after all cell geometry has been drawn.
            return;
        }

        // Get label.
        let Some(label) = self.node_display_label(ir, ir_node, &node_box.node_id) else {
            return;
        };

        // Center label in node.
        let label_style = styles.node_label_style(node_box.node_index);
        let lines: Vec<&str> = label.lines().collect();
        let start_y = y + (h.saturating_sub(lines.len())) / 2;

        for (i, line) in lines.iter().enumerate() {
            let line = self.fit_node_label_line(ir, ir_node, line, w.saturating_sub(2));
            let label_len = compact_label_width(&line);
            let label_x = x + (w.saturating_sub(label_len)) / 2;
            buffer.set_label_styled(
                label_x,
                start_y + i,
                &line,
                w.saturating_sub(2),
                label_style,
            );
        }
    }

    fn draw_shape_border(
        &self,
        buffer: &mut CellBuffer,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        shape: NodeShape,
    ) {
        Self::draw_shape_border_with_glyphs(buffer, &self.box_glyphs, x, y, w, h, shape);
    }

    fn draw_shape_border_with_glyphs(
        buffer: &mut CellBuffer,
        glyphs: &BoxGlyphs,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        shape: NodeShape,
    ) -> bool {
        match shape {
            NodeShape::Diamond => {
                let mid_x = x + w / 2;
                let mid_y = y + h / 2;
                buffer.set(mid_x, y, '/');
                buffer.set(mid_x + 1, y, '\\');
                buffer.set(x, mid_y, '<');
                buffer.set(x + w - 1, mid_y, '>');
                buffer.set(mid_x, y + h - 1, '\\');
                buffer.set(mid_x + 1, y + h - 1, '/');
            }
            NodeShape::Circle | NodeShape::DoubleCircle | NodeShape::CrossedCircle => {
                let mid_y = y + h / 2;
                buffer.set(x, mid_y, '(');
                buffer.set(x + w - 1, mid_y, ')');
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
            }
            NodeShape::Rounded | NodeShape::Stadium | NodeShape::Cloud => {
                buffer.set(x, y, '(');
                buffer.set(x + w.saturating_sub(1), y, ')');
                buffer.set(x, y + h.saturating_sub(1), '(');
                buffer.set(x + w.saturating_sub(1), y + h.saturating_sub(1), ')');
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                for dy in 1..h.saturating_sub(1) {
                    buffer.set(x, y + dy, glyphs.vertical);
                    buffer.set(x + w.saturating_sub(1), y + dy, glyphs.vertical);
                }
            }
            NodeShape::Hexagon => {
                buffer.set(x, y + h / 2, '<');
                buffer.set(x + w.saturating_sub(1), y + h / 2, '>');
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
            }
            NodeShape::Subroutine => {
                // Double vertical borders on left and right.
                buffer.set(x, y, glyphs.top_left);
                buffer.set(x + w.saturating_sub(1), y, glyphs.top_right);
                buffer.set(x, y + h.saturating_sub(1), glyphs.bottom_left);
                buffer.set(
                    x + w.saturating_sub(1),
                    y + h.saturating_sub(1),
                    glyphs.bottom_right,
                );
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                for dy in 1..h.saturating_sub(1) {
                    buffer.set(x, y + dy, glyphs.vertical);
                    buffer.set(x + w.saturating_sub(1), y + dy, glyphs.vertical);
                    // Inner vertical lines for subroutine double-border.
                    if w > 3 {
                        buffer.set(x + 1, y + dy, glyphs.vertical);
                        buffer.set(x + w.saturating_sub(2), y + dy, glyphs.vertical);
                    }
                }
            }
            NodeShape::Asymmetric | NodeShape::Tag => {
                // Flag/tag shape: rectangle with pointed right side.
                buffer.set(x, y, glyphs.top_left);
                buffer.set(x, y + h.saturating_sub(1), glyphs.bottom_left);
                buffer.set(x + w.saturating_sub(1), y + h / 2, '>');
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                for dy in 1..h.saturating_sub(1) {
                    buffer.set(x, y + dy, glyphs.vertical);
                }
            }
            NodeShape::Cylinder => {
                // Database cylinder: curved top/bottom, straight sides.
                buffer.set(x, y, '(');
                buffer.set(x + w.saturating_sub(1), y, ')');
                buffer.set(x, y + h.saturating_sub(1), '(');
                buffer.set(x + w.saturating_sub(1), y + h.saturating_sub(1), ')');
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    // Double line at top to suggest cylinder cap.
                    if h > 2 {
                        buffer.set(x + dx, y + 1, glyphs.horizontal);
                    }
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                for dy in 2..h.saturating_sub(1) {
                    buffer.set(x, y + dy, glyphs.vertical);
                    buffer.set(x + w.saturating_sub(1), y + dy, glyphs.vertical);
                }
            }
            NodeShape::Trapezoid => {
                // Wider top, narrower bottom.
                let inset = w / 6;
                buffer.set(x, y, '/');
                buffer.set(x + w.saturating_sub(1), y, '\\');
                buffer.set(x + inset, y + h.saturating_sub(1), '\\');
                buffer.set(
                    x + w.saturating_sub(1).saturating_sub(inset),
                    y + h.saturating_sub(1),
                    '/',
                );
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                }
                for dx in (inset + 1)..w.saturating_sub(1).saturating_sub(inset) {
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
            }
            NodeShape::InvTrapezoid => {
                // Narrower top, wider bottom.
                let inset = w / 6;
                buffer.set(x + inset, y, '\\');
                buffer.set(x + w.saturating_sub(1).saturating_sub(inset), y, '/');
                buffer.set(x, y + h.saturating_sub(1), '\\');
                buffer.set(x + w.saturating_sub(1), y + h.saturating_sub(1), '/');
                for dx in (inset + 1)..w.saturating_sub(1).saturating_sub(inset) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                }
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
            }
            NodeShape::Parallelogram => {
                let inset = w / 5;
                for dx in inset..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                }
                for dx in 0..w.saturating_sub(inset) {
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                buffer.set(x + inset, y, '/');
                buffer.set(x, y + h.saturating_sub(1), '/');
            }
            NodeShape::InvParallelogram => {
                let inset = w / 5;
                for dx in 0..w.saturating_sub(inset) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                }
                for dx in inset..w.saturating_sub(1) {
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                buffer.set(x + w.saturating_sub(1).saturating_sub(inset), y, '\\');
                buffer.set(x + w.saturating_sub(1), y + h.saturating_sub(1), '\\');
            }
            NodeShape::Triangle => {
                let mid_x = x + w / 2;
                buffer.set(mid_x, y, '^');
                for dx in 0..w {
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                buffer.set(x, y + h.saturating_sub(1), '/');
                buffer.set(x + w.saturating_sub(1), y + h.saturating_sub(1), '\\');
            }
            NodeShape::Pentagon | NodeShape::Star => {
                // Pentagon/star approximation: use hexagon-like shape.
                buffer.set(x, y + h / 2, '<');
                buffer.set(x + w.saturating_sub(1), y + h / 2, '>');
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                for dy in 1..h.saturating_sub(1) {
                    buffer.set(x, y + dy, glyphs.vertical);
                    buffer.set(x + w.saturating_sub(1), y + dy, glyphs.vertical);
                }
            }
            NodeShape::Note => {
                // Note shape: rectangle with folded corner.
                buffer.set(x, y, glyphs.top_left);
                buffer.set(x + w.saturating_sub(1), y, '+');
                buffer.set(x, y + h.saturating_sub(1), glyphs.bottom_left);
                buffer.set(
                    x + w.saturating_sub(1),
                    y + h.saturating_sub(1),
                    glyphs.bottom_right,
                );
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                for dy in 1..h.saturating_sub(1) {
                    buffer.set(x, y + dy, glyphs.vertical);
                    buffer.set(x + w.saturating_sub(1), y + dy, glyphs.vertical);
                }
            }
            // No border: a text block is drawn as its label alone on every surface.
            NodeShape::TextBlock => {}
            NodeShape::Rect => {
                buffer.set(x, y, glyphs.top_left);
                buffer.set(x + w.saturating_sub(1), y, glyphs.top_right);
                buffer.set(x, y + h.saturating_sub(1), glyphs.bottom_left);
                buffer.set(
                    x + w.saturating_sub(1),
                    y + h.saturating_sub(1),
                    glyphs.bottom_right,
                );
                for dx in 1..w.saturating_sub(1) {
                    buffer.set(x + dx, y, glyphs.horizontal);
                    buffer.set(x + dx, y + h.saturating_sub(1), glyphs.horizontal);
                }
                for dy in 1..h.saturating_sub(1) {
                    buffer.set(x, y + dy, glyphs.vertical);
                    buffer.set(x + w.saturating_sub(1), y + dy, glyphs.vertical);
                }
            }
            _ => return false,
        }
        true
    }

    /// Draw a dashed segment whose gaps remain visible at the canvas's cell resolution.
    ///
    /// Concurrent-state layouts emit horizontal or vertical dividers. The same interpolation
    /// handles diagonal supplied segments without forcing their geometry into one axis.
    ///
    /// Start at the original dash containing the first visible major-axis step. Clipping must not
    /// restart the dash pattern, and offscreen distance must not determine the number of dashes.
    fn draw_dashed_segment(canvas: &mut Canvas, x0: isize, y0: isize, x1: isize, y1: isize) {
        Self::draw_dashed_segment_at(canvas, x0, y0, x1, y1, 0);
    }

    fn canvas_dash_length(canvas: &Canvas, line: RasterLine) -> u128 {
        let (dx, dy) = line.delta();
        let (pixel_width, pixel_height) = canvas.pixel_dimensions();
        let (cell_width, cell_height) = canvas.cell_dimensions();
        let pixels_per_cell = if dx.abs() >= dy.abs() {
            pixel_width / cell_width.max(1)
        } else {
            pixel_height / cell_height.max(1)
        };
        // An off run of 2*n-1 pixels contains a whole n-pixel cell at every phase.
        // Three off pixels work horizontally in Braille, but cannot empty a four-pixel row.
        (pixels_per_cell.saturating_mul(2).saturating_sub(1)).max(3) as u128
    }

    fn draw_dashed_segment_at(
        canvas: &mut Canvas,
        x0: isize,
        y0: isize,
        x1: isize,
        y1: isize,
        phase: u128,
    ) {
        let line = RasterLine::signed(x0, y0, x1, y1);
        let steps = line.steps();

        let (pixel_width, pixel_height) = canvas.pixel_dimensions();
        let Some((first, last)) = line.clipped_steps(pixel_width, pixel_height) else {
            return;
        };
        let dash = Self::canvas_dash_length(canvas, line);
        let period = dash * 2;
        let phase = phase % period;
        let mut run = (first + phase) / period * period;
        while run <= last + phase {
            let run_end = run + dash - 1;
            if run_end < phase {
                run += period;
                continue;
            }
            let step = run.saturating_sub(phase);
            let end = (run_end - phase).min(steps);
            // Endpoints of this dash, interpolated along the segment. Integer arithmetic keeps the
            // result deterministic across platforms, which the terminal output determinism test
            // depends on.
            let (ax, ay) = line.interpolate(step);
            let (bx, by) = line.interpolate(end);
            canvas.draw_line(ax as isize, ay as isize, bx as isize, by as isize);
            run += period;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_cluster_canvas(
        &self,
        canvas: &mut Canvas,
        cluster_box: &LayoutClusterBox,
        scale_x: f32,
        scale_y: f32,
        padding_x: usize,
        padding_y: usize,
        // Cell rows this boundary's caption reserves, which it must also GROW BY so the push
        // applied to its members costs it no content (bd-c23yq).
        caption_push: usize,
    ) {
        let x = (cluster_box.bounds.x * scale_x) as usize + padding_x;
        let y = (cluster_box.bounds.y * scale_y) as usize + padding_y;
        let w = (cluster_box.bounds.width * scale_x) as usize;
        let h =
            (cluster_box.bounds.height * scale_y) as usize + caption_push * CANVAS_ROWS_PER_CELL;

        if w > 2 && h > 2 {
            canvas.draw_rect(x, y, w, h);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_edge_canvas(
        &self,
        canvas: &mut Canvas,
        ir: &MermaidDiagramIr,
        edge_path: &LayoutEdgePath,
        scale_x: f32,
        scale_y: f32,
        padding_x: usize,
        padding_y: usize,
    ) {
        if edge_path.bundled || is_invisible_edge(ir, edge_path) {
            return;
        }
        let rendered = painted_route(ir, edge_path);
        if rendered.points.is_empty() {
            return;
        }
        let stroke = edge_stroke(ir, edge_path);
        if stroke == EdgeStroke::Hidden {
            return;
        }
        let mut phase = EdgeDashPhase::default();
        for pair in rendered.points.windows(2) {
            Self::draw_canvas_shaft(
                canvas,
                stroke,
                pair[0],
                pair[1],
                (scale_x, scale_y),
                (padding_x, padding_y),
                &mut phase,
            );
        }
        if let Some(edge) = ir.edges.get(edge_path.edge_index)
            && let Some(endpoints) = fm_layout::edge_paths::emit_diagram_edge_path(
                ir,
                edge_path.edge_index,
                &edge_path.points,
                |_| {},
            )
        {
            let (start, end) = fm_layout::edge_marker_kinds(edge, edge_path.reversed);
            for (kind, endpoint) in [(start, endpoints.start), (end, endpoints.end)] {
                Self::draw_er_marker_canvas(
                    canvas, kind, endpoint, scale_x, scale_y, padding_x, padding_y,
                );
            }
        }
    }

    fn draw_canvas_shaft(
        canvas: &mut Canvas,
        stroke: EdgeStroke,
        from: fm_layout::LayoutPoint,
        to: fm_layout::LayoutPoint,
        (scale_x, scale_y): (f32, f32),
        (padding_x, padding_y): (usize, usize),
        phase: &mut EdgeDashPhase,
    ) {
        let Some((x0, y0)) =
            Self::padded_raster_point((from.x * scale_x, from.y * scale_y), (padding_x, padding_y))
        else {
            return;
        };
        let Some((x1, y1)) =
            Self::padded_raster_point((to.x * scale_x, to.y * scale_y), (padding_x, padding_y))
        else {
            return;
        };
        let line = RasterLine::signed(x0, y0, x1, y1);
        if line.steps() == 0 && phase.period > 0 {
            // Flattening can place several samples in one pixel. Its preceding nonempty leg
            // already painted that endpoint with the correct direction and dash cadence.
            return;
        }
        let phase_offset = if line.steps() == 0 {
            0
        } else {
            // Preserve on/off position when a turn changes Braille's horizontal/vertical
            // periods. A raw step count can turn an off-run into an on-run at the bend.
            phase.advance(line.steps(), Self::canvas_dash_length(canvas, line) * 2)
        };
        match stroke {
            EdgeStroke::Hidden => {}
            EdgeStroke::Solid => canvas.draw_line(x0, y0, x1, y1),
            EdgeStroke::Dotted => {
                Self::draw_dashed_segment_at(canvas, x0, y0, x1, y1, phase_offset)
            }
            EdgeStroke::Thick | EdgeStroke::ThickDotted => {
                let (ox, oy) = if x1.abs_diff(x0) >= y1.abs_diff(y0) {
                    (0, 1)
                } else {
                    (1, 0)
                };
                for offset in -1..=1 {
                    let from = (
                        x0.saturating_add(ox * offset),
                        y0.saturating_add(oy * offset),
                    );
                    let to = (
                        x1.saturating_add(ox * offset),
                        y1.saturating_add(oy * offset),
                    );
                    if stroke == EdgeStroke::ThickDotted {
                        Self::draw_dashed_segment_at(
                            canvas,
                            from.0,
                            from.1,
                            to.0,
                            to.1,
                            phase_offset,
                        );
                    } else {
                        canvas.draw_line(from.0, from.1, to.0, to.1);
                    }
                }
            }
        }
    }

    /// Consume shared ER geometry in forward tangent space: source and target variants have
    /// different local offsets. A hollow zero marker clears the connector underneath its ring.
    #[allow(clippy::too_many_arguments)]
    fn draw_er_marker_canvas(
        canvas: &mut Canvas,
        kind: MarkerKind,
        endpoint: fm_layout::edge_paths::PathEndpoint,
        scale_x: f32,
        scale_y: f32,
        padding_x: usize,
        padding_y: usize,
    ) {
        let Some(glyph) = kind.er_glyph() else {
            return;
        };
        let (dx, dy) = (f64::from(endpoint.tangent.x), f64::from(endpoint.tangent.y));
        let length = dx.hypot(dy);
        if !length.is_finite() || length == 0.0 || !scale_x.is_finite() || !scale_y.is_finite() {
            return;
        }
        let (ux, uy) = (dx / length, dy / length);
        let (width, height) = canvas.pixel_dimensions();
        let center_x = f64::from(endpoint.point.x) * f64::from(scale_x) + padding_x as f64;
        let center_y = f64::from(endpoint.point.y) * f64::from(scale_y) + padding_y as f64;
        let extent_x = 45.0 * f64::from(scale_x.abs());
        let extent_y = 45.0 * f64::from(scale_y.abs());
        if !center_x.is_finite()
            || !center_y.is_finite()
            || center_x + extent_x < 0.0
            || center_y + extent_y < 0.0
            || center_x - extent_x >= width as f64
            || center_y - extent_y >= height as f64
        {
            return;
        }
        let project = |x: f32, y: f32| {
            let wx = f64::from(endpoint.point.x) + ux * f64::from(x) - uy * f64::from(y);
            let wy = f64::from(endpoint.point.y) + uy * f64::from(x) + ux * f64::from(y);
            (
                (wx * f64::from(scale_x) + padding_x as f64) as isize,
                (wy * f64::from(scale_y) + padding_y as f64) as isize,
            )
        };
        for x in glyph.bars {
            let (x0, y0) = project(x, -fm_layout::ErMarkerGlyph::BAR_HALF_HEIGHT);
            let (x1, y1) = project(x, fm_layout::ErMarkerGlyph::BAR_HALF_HEIGHT);
            canvas.draw_line(x0, y0, x1, y1);
        }
        if glyph.foot {
            let points = fm_layout::ErMarkerGlyph::foot_polyline(12);
            for (index, &(x, y)) in points.iter().enumerate() {
                let (x0, y0) = project(x, y);
                let next = points[(index + 1) % points.len()];
                let (x1, y1) = project(next.0, next.1);
                canvas.draw_line(x0, y0, x1, y1);
            }
        }
        if let Some(x) = glyph.bubble {
            let (cx, cy) = project(x, 0.0);
            let rx = (fm_layout::ErMarkerGlyph::BUBBLE_RADIUS * scale_x.abs())
                .round()
                .max(1.0) as isize;
            let ry = (fm_layout::ErMarkerGlyph::BUBBLE_RADIUS * scale_y.abs())
                .round()
                .max(1.0) as isize;
            for py in (cy - ry).max(0)..=(cy + ry).min(height as isize - 1) {
                for px in (cx - rx).max(0)..=(cx + rx).min(width as isize - 1) {
                    let nx = (px - cx) as f64 / rx as f64;
                    let ny = (py - cy) as f64 / ry as f64;
                    if nx * nx + ny * ny < 1.0 {
                        canvas.unset_pixel(px as usize, py as usize);
                    }
                }
            }
            canvas.draw_ellipse(cx, cy, rx, ry);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_node_canvas(
        &self,
        canvas: &mut Canvas,
        ir: &MermaidDiagramIr,
        node_box: &LayoutNodeBox,
        scale_x: f32,
        scale_y: f32,
        padding_x: usize,
        padding_y: usize,
        // Cell rows this node is pushed down to clear its C4 boundary's caption (bd-c23yq). Zero
        // for every node that is not inside a captioned boundary, which is every node in every
        // other diagram type — so nothing else moves.
        caption_push: usize,
    ) {
        let ir_node = ir.nodes.get(node_box.node_index);
        if ir_node.is_some_and(is_layout_only_node) {
            return;
        }

        if let Some(kind) = fm_layout::shapes::sequence_participant_kind(ir, node_box.node_index) {
            let geometry = fm_layout::shapes::sequence_participant_geometry(node_box.bounds, kind);
            raster_sequence_participant(
                canvas,
                &geometry.paths,
                (scale_x, scale_y),
                (padding_x as f32, padding_y as f32),
            );
            return;
        }

        let x = (node_box.bounds.x * scale_x) as usize + padding_x;
        // Pushed in CANVAS rows, four per cell row, so the shift lands on a cell boundary and the
        // node's border does not straddle two rows.
        let y = (node_box.bounds.y * scale_y) as usize
            + padding_y
            + caption_push * CANVAS_ROWS_PER_CELL;
        let w = (node_box.bounds.width * scale_x) as usize;
        // Height is NOT reduced by the push. Shrinking it was tried and measured: the node's own
        // content rows stop fitting `max_content_row` and `Alice` / `<<person>>` vanished from the
        // output entirely — a caption bought with the contained content is not a fix. The boundary
        // grows instead, below.
        let h = (node_box.bounds.height * scale_y) as usize;

        let shape = ir_node.map(|n| n.shape).unwrap_or(NodeShape::Rect);

        let stroke = node_stroke(ir, node_box.node_index);
        match shape {
            NodeShape::Circle | NodeShape::FilledCircle | NodeShape::DoubleCircle
                if stroke == EdgeStroke::Solid
                    || shape == NodeShape::FilledCircle
                    || (ir.diagram_type == fm_core::DiagramType::State
                        && shape == NodeShape::DoubleCircle) =>
            {
                // Scale the layout circle along both axes, just like its connector ports.
                // Taking min(w, h) after scaling shrank the outline away from those ports.
                let center = node_box.bounds.center();
                let radius = node_box.bounds.width.min(node_box.bounds.height) * 0.5;
                let cx = (center.x * scale_x) as isize + padding_x as isize;
                let cy = (center.y * scale_y) as isize
                    + padding_y as isize
                    + (caption_push * CANVAS_ROWS_PER_CELL) as isize;
                let rx = (radius * scale_x) as isize;
                let ry = (radius * scale_y) as isize;
                if shape == NodeShape::FilledCircle {
                    canvas.fill_ellipse(cx, cy, rx, ry);
                } else {
                    canvas.draw_ellipse(cx, cy, rx, ry);
                }
                if shape == NodeShape::DoubleCircle {
                    let inner_radius = (radius - 4.0).max(radius * 0.5);
                    let inner_x = (inner_radius * scale_x) as isize;
                    let inner_y = (inner_radius * scale_y) as isize;
                    if ir.diagram_type == fm_core::DiagramType::State {
                        canvas.fill_ellipse(cx, cy, inner_x, inner_y);
                    } else {
                        canvas.draw_ellipse(cx, cy, inner_x, inner_y);
                    }
                }
            }
            NodeShape::HorizontalBar => {
                canvas.fill_rect(x, y, w.max(1), h.max(1));
            }
            // Keep the common rectangle on the allocation-free cell-grid primitive.
            NodeShape::Rect if stroke == EdgeStroke::Solid => {
                canvas.draw_rect(x, y, w.max(1), h.max(1));
            }
            NodeShape::TextBlock => {}
            _ if stroke == EdgeStroke::Hidden => {}
            _ => {
                let padding = (
                    padding_x,
                    padding_y.saturating_add(caption_push.saturating_mul(CANVAS_ROWS_PER_CELL)),
                );
                visit_node_strokes(node_box.bounds, shape, |from, to, phase| {
                    Self::draw_canvas_shaft(
                        canvas,
                        stroke,
                        from,
                        to,
                        (scale_x, scale_y),
                        padding,
                        phase,
                    );
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn overlay_labels(
        &self,
        mut lines: Vec<Vec<char>>,
        mut style_grid: Vec<Vec<TermCellStyle>>,
        styles: &ResolvedDiagramStyles,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        cell_width: usize,
        cell_height: usize,
        scale_x: f32,
        scale_y: f32,
        foreground: &[(usize, usize, char)],
    ) -> (TermCellGrid, String, usize) {
        // `lines` arrives as the canvas's char grid (`Canvas::render_char_grid`) — one row per cell
        // row — instead of a rendered `String` this fn used to re-parse with `lines().chars().collect()`.
        // Skips a full encode+decode of the whole raster.

        // Pad lines to consistent width.
        for line in &mut lines {
            while line.len() < cell_width {
                line.push(' ');
            }
        }
        while lines.len() < cell_height {
            lines.push(vec![' '; cell_width]);
        }
        for row in &mut style_grid {
            while row.len() < cell_width {
                row.push(TermCellStyle::default());
            }
        }
        while style_grid.len() < cell_height {
            style_grid.push(vec![TermCellStyle::default(); cell_width]);
        }
        let mut text_labels = Vec::new();

        // Overlay BAND labels (kanban columns, gantt sections).
        //
        // The band loop in `render_subcell_mode` draws each kind's GEOMETRY -- a dashed lifeline, a
        // section's rules, a column's separator -- and no text for any kind, while `LayoutBand`
        // carries a `label` that fm-render-svg does draw.
        //
        // ⚠️ CORRECTION to what this comment used to say: it cited a kanban column named `Alpha` as
        // the motivating case. That was wrong. A parsed kanban reaches the renderer with ZERO bands
        // — `layout_diagram_kanban_traced` returns before the band block when the columns are
        // declared lanes — so its columns are CLUSTERS and are handled by the cluster-title overlay
        // below. This loop's live users are journey lanes and gantt sections.
        //
        // Drawing this was only made safe by the layout half of bd-u3fo. Before it, the Column
        // band's label was `format!("column {}", rank + 1)`, so an overlay here would have printed
        // "column 1" over the user's own name -- a placeholder rendered confidently, which is worse
        // than a blank.
        for band in &layout.extensions.bands {
            if band.label.is_empty() || layout.extensions.journey.is_some() {
                continue;
            }
            let (x, y, w, h) = self.bounds_to_cells(&band.bounds, scale_x, scale_y);
            if w < 3 || y >= lines.len() {
                continue;
            }
            // FIT the label to the band rather than dropping it. A gantt section band spans the
            // whole chart and has room to spare; a kanban column band is one card wide, so an
            // all-or-nothing guard silently discarded exactly the labels this fix exists to draw.
            // The band's own width is the budget, so a label can still never spill across a
            // neighbouring band's geometry.
            // FIT the label to the band rather than dropping it. A gantt section band spans the
            // whole chart and has room to spare; a kanban column band is one card wide, so an
            // all-or-nothing guard silently discarded exactly the labels this fix exists to draw.
            // The band's own width is the budget, so a label can still never spill across a
            // neighbouring band's geometry.
            //
            // ⚠️ THE CAP IS LOAD-BEARING AND TRUNCATES (bd-039t). Measured: a gantt section band is
            // SIX cells wide here, so `Build` draws as `Buil` and `Engineering` as `Engi` — the
            // surviving prefix is 4 characters regardless of name length. Removing the cap was
            // TRIED and reverted: writing along the row displaces content and breaks both
            // `band_label_overlay_does_not_invent_or_displace` and
            // `a_sequence_diagram_is_unaffected_by_the_axis_overlay`, and it did not even fix the
            // gantt case. Pinned by `a_gantt_section_name_is_drawn_in_full`.
            //
            // ⚠️ WHAT IS ACTUALLY IN THE WAY — corrected after reading the grid the pinned
            // reproducer dumps, because the earlier note here named the wrong obstacle and would
            // send the next attempt at the wrong thing. It said the cells past the band hold "the
            // band's own horizontal rule". They do not. Row 2 of that dump is:
            //
            //     ⠀⠀Engi2026-01-01⠀⠀2026-01-02⠀⠀2026-01-03⠀⠀…
            //
            // `Engi` sits at columns 2-5 and the first AXIS TICK begins at column 6: the section
            // label and the gantt date axis compete for THE SAME ROW. That is why lifting the cap
            // broke the controls — it overwrote real content, not decoration — and why widening the
            // budget alone cannot work, since it only moves the collision.
            //
            // A fix should DECONFLICT THE ROWS rather than widen the budget. In the same dump rows
            // 3-5 are blank across the full width, between the tick row and the chart box top, and
            // columns 0-5 are blank on every body row, so there is somewhere to go.
            // ⚠️ AND IT IS AN ORDERING COLLISION, not merely a spatial one. This band loop runs
            // BEFORE the axis-tick overlay below, so a label written along the tick row is
            // OVERWRITTEN by the ticks a few dozen lines later. That is the missing half of why the
            // earlier attempt "did not even fix the gantt case": widening the budget wrote more
            // characters that were then clobbered.
            //
            // So a SECTION band's label moves off the tick row entirely, onto an interior row of its
            // own band — which is also where the incumbent puts it. mermaid draws gantt section
            // titles from `vertLabels` at a fixed `x=10` inside its reserved `leftPadding: 75`
            // gutter, vertically CENTRED on the section's rows and never truncated; centring on the
            // band is the part of that we can reproduce without a layout gutter we do not have.
            //
            // Everything is gated on `Section` so lane and column bands keep byte-identical
            // behaviour, and the wide write happens only when every target cell is blank — so this
            // cannot displace content, which is what got the previous two attempts reverted. When
            // the blank run is not there, it falls back to exactly the old truncated write, so the
            // worst case is today's behaviour rather than a regression.
            let is_section = matches!(band.kind, fm_layout::LayoutBandKind::Section);
            // ⚠️ ONE CANDIDATE ROW WAS NOT ENOUGH, and betting on `y + h/2` was the bug. Measured on
            // the failing reproducer: the Section band is 288 x 114.5 layout units — most of the
            // chart, not the six-cell gutter I had assumed — so its middle row lands INSIDE the
            // chart box, where the box's own left border occupies a cell within the label's span.
            // The blank-run guard then correctly refused, and the fallback wrote on the tick row
            // where the axis overlay later overwrote everything past the first four characters.
            // That is why `Engineering` kept surfacing as `Engi`: never a budget truncation at all,
            // but a CLOBBER, and the truncation story sent two earlier attempts at the wrong thing.
            //
            // So SCAN the band's rows instead of picking one. Ascending from just below the band's
            // top, which is where a section header belongs and where the dump shows a full-width
            // blank run between the tick row and the top of the chart box. The first row whose span
            // is entirely blank wins; if none is, the old truncated write still runs, so the worst
            // case remains today's behaviour rather than a regression.
            let placed_wide = if is_section {
                let start = x + 1;
                let full = self.truncate_label(&band.label);
                // `y + 1` skips the band's own top rule, and the tick row when they coincide.
                let last_row = (y + h).min(lines.len());
                full.width() <= cell_width.saturating_sub(start)
                    && (y + 1..last_row).any(|row| {
                        stage_cell_label(
                            &mut lines[row],
                            &mut text_labels,
                            (start, row),
                            &full,
                            cell_width.saturating_sub(start),
                            true,
                        )
                    })
            } else {
                false
            };

            if !placed_wide {
                let budget = w - 2;
                stage_cell_label(
                    &mut lines[y],
                    &mut text_labels,
                    (x + 1, y),
                    &self.truncate_label(&band.label),
                    budget,
                    false,
                );
            }
        }

        // Overlay AXIS TICK labels (gantt dates, xychart categories).
        //
        // `layout.extensions.axis_ticks` is populated by the gantt and xychart layout arms and drawn
        // by fm-render-svg, and NOTHING in the terminal renderer referenced it — not the geometry and
        // not the labels. bd-trsd established what that costs: before it, the complete text content of
        // the shipped `gantt_basic.svg` was "Roadmap | Design | Build", two bars whose lengths encode
        // durations no reader could name. That is exactly what `-f term` still rendered for a gantt.
        //
        // Same one-cell placement discipline as the band and cluster overlays above: a tick is
        // written at its own x, and a tick whose label would run past the canvas is CLIPPED rather
        // than dropped, so a dense axis degrades to fewer readable dates instead of none.
        //
        // Ticks are drawn on the row ABOVE the diagram body where one exists, because the tick's own
        // y in layout space is the top of the chart and the bars start below it; writing at the bar
        // row would overwrite task names, which is the trade bd-u3fo's kanban case warned about —
        // one piece of dropped content swapped for another.
        if !layout.extensions.axis_ticks.is_empty() {
            let axis_rows: Vec<f32> = if layout.extensions.gantt_axis_rows.is_empty() {
                vec![layout.bounds.y]
            } else {
                layout
                    .extensions
                    .gantt_axis_rows
                    .iter()
                    .map(|axis| axis.y)
                    .collect()
            };
            for axis_y in axis_rows {
                let mut last_end: Option<usize> = None;
                for tick in &layout.extensions.axis_ticks {
                    if tick.label.is_empty() {
                        continue;
                    }
                    let (x, y, _w, _h) = self.bounds_to_cells(
                        &fm_layout::LayoutRect {
                            x: tick.position,
                            y: axis_y,
                            width: 0.0,
                            height: 0.0,
                        },
                        scale_x,
                        scale_y,
                    );
                    if y >= lines.len() {
                        continue;
                    }
                    // Never let two dates collide into an unreadable run: a tick that would start before
                    // the previous one ended is skipped, which thins a dense axis rather than corrupting
                    // it. The FIRST tick always survives, so an axis is never emptied by this rule.
                    if let Some(end) = last_end
                        && x <= end
                    {
                        continue;
                    }
                    let label = fit_cell_text(
                        &self.truncate_label(&tick.label),
                        cell_width.saturating_sub(x),
                    );
                    if stage_cell_label(
                        &mut lines[y],
                        &mut text_labels,
                        (x, y),
                        &label,
                        cell_width.saturating_sub(x),
                        false,
                    ) {
                        last_end = Some(x + label.width());
                    }
                }
            }
        }

        // PACKET CONTINUATION LABELS (bd-t1jj). fm-render-svg labels each continuation, and it is
        // right to: a second box on a later row with no name in it does not say WHICH field wrapped,
        // which is the only thing a reader needs from it. The name therefore appears on both
        // segments, exactly as the SVG arm renders it.
        for continuation in &layout.extensions.packet_field_continuations {
            let Some(node) = ir.nodes.get(continuation.node_index) else {
                continue;
            };
            let Some(label) = self.node_display_label(ir, Some(node), &node.id) else {
                continue;
            };
            let (x, y, w, h) = self.bounds_to_cells(&continuation.bounds, scale_x, scale_y);
            if w < 3 || h < 1 || y >= lines.len() {
                continue;
            }
            let label = fit_cell_text(&label, w.saturating_sub(2));
            let label_len = label.width();
            let label_x = x + (w.saturating_sub(label_len)) / 2;
            let label_y = y + h / 2;
            if label_y >= lines.len() {
                continue;
            }
            stage_cell_label(
                &mut lines[label_y],
                &mut text_labels,
                (label_x, label_y),
                &label,
                w.saturating_sub(2),
                false,
            );
        }

        // stateDiagram NOTE TEXT (bd-t1jj). The box above is empty without it, and an empty box
        // beside a state is arguably worse than nothing: it asserts an annotation exists and withholds
        // it.
        //
        // Multi-line aware, because `note right of X … end note` is the form that carries more than a
        // sentence and truncating it to one line would silently drop the rest. Lines that do not fit
        // the box height are dropped rather than spilling onto the diagram below, and each line is
        // clipped to the box width for the same reason.
        for note in &layout.extensions.state_notes {
            if note.text.is_empty() {
                continue;
            }
            let (x, y, w, h) = self.bounds_to_cells(&note.bounds, scale_x, scale_y);
            if w < 3 || h < 1 || y >= lines.len() {
                continue;
            }
            let budget = w - 2;
            for (row, line) in note.text.lines().enumerate() {
                if row >= h {
                    break;
                }
                let label_y = y + row;
                if label_y >= lines.len() {
                    break;
                }
                stage_cell_label(
                    &mut lines[label_y],
                    &mut text_labels,
                    (x + 1, label_y),
                    &self.truncate_label(line),
                    budget,
                    false,
                );
            }
        }

        // Overlay QUADRANT AXIS labels (bd-59o4).
        //
        // ROOT CAUSE, measured rather than guessed: `render_quadrant_cell` DOES draw these — but it
        // is called only from `render_cell_mode`, and `TermRenderConfig::rich()` selects
        // `MermaidRenderMode::Braille`, which routes to `render_subcell_mode`. So the axis labels
        // live exclusively on a path this mode never takes. The quadrant TITLE and POINTS still
        // appear because they come from the generic title overlay and the generic node loop, which
        // is why only the axis labels went missing and the diagram looked almost right.
        //
        // The same shape explains bd-039t's gantt_section: `render_gantt_cell` is likewise
        // cell-mode-only. Recorded here because the next person to find a missing chart label in
        // the terminal should suspect the MODE before the drawing code.
        //
        // Drawn along the canvas edges rather than at chart-relative offsets: this overlay works in
        // cell space and has no access to the chart margins `render_quadrant_cell` computes, and an
        // invented margin would drift from the axis it labels.
        if let Some(quad) = ir.quadrant_meta.as_ref() {
            let bottom = lines.len().saturating_sub(1);
            // Computed HERE, beside `bottom`, and not at the call sites below: `place` borrows
            // `lines` mutably for the rest of the block, so reading `lines.len()` after it exists
            // is a borrow error. Quarter heights keep the quadrant names clear of the axis labels,
            // which occupy rows 1, `bottom - 1` and `bottom`.
            let upper_quarter = (lines.len() / 4).max(1);
            let lower_quarter = lines.len().saturating_mul(3) / 4;
            let mut place = |text: Option<&String>, row: usize, right_aligned: bool| {
                let Some(text) = text.map(String::as_str).filter(|t| !t.is_empty()) else {
                    return;
                };
                if row >= lines.len() {
                    return;
                }
                let text = fit_cell_text(&self.truncate_label(text), cell_width.saturating_sub(2));
                let width = text.width();
                let start = if right_aligned {
                    cell_width.saturating_sub(width + 1)
                } else {
                    1
                };
                stage_cell_label(
                    &mut lines[row],
                    &mut text_labels,
                    (start, row),
                    &text,
                    width,
                    false,
                );
            };
            place(quad.x_axis_left.as_ref(), bottom, false);
            place(quad.x_axis_right.as_ref(), bottom, true);
            place(quad.y_axis_top.as_ref(), 1, false);
            place(quad.y_axis_bottom.as_ref(), bottom.saturating_sub(1), false);

            // The quadrant NAMES, which this overlay drew none of (bd-039t, third widening of
            // `renderer_agreement.rs`). bd-59o4 fixed the four AXIS labels here and stopped there,
            // so `quadrant-1 Do it` reached the SVG and neither the terminal nor the canvas — and
            // the chart still looked almost right, because the title, the points and the axes were
            // all present. A quadrant chart whose quadrants are unnamed has lost the thing the
            // four regions MEAN.
            //
            // `quadrant_labels` is documented index-ordered [Q1 top-right, Q2 top-left,
            // Q3 bottom-left, Q4 bottom-right], so the placement follows the index rather than a
            // guess; `.get()` rather than indexing, because a chart may declare fewer than four.
            // Rows come from `upper_quarter`/`lower_quarter`, computed above beside `bottom`.
            place(quad.quadrant_labels.first(), upper_quarter, true);
            place(quad.quadrant_labels.get(1), upper_quarter, false);
            place(quad.quadrant_labels.get(2), lower_quarter, false);
            place(quad.quadrant_labels.get(3), lower_quarter, true);
        }

        // Overlay CLUSTER titles (bd-u3fo).
        //
        // `render_cluster_canvas` draws each cluster's RECTANGLE and nothing else, while
        // fm-render-svg draws the box AND its title. So every subgraph name — a flowchart
        // `subgraph Backend`, a kanban column — was a nameless box in `-f term`.
        //
        // This is the path a real kanban column actually takes, which is NOT the band path the
        // comment above describes. `layout_diagram_kanban_traced` returns early when the columns
        // are declared lanes (fm-layout `columns_are_declared_lanes`), so a parsed kanban reaches
        // the renderer with ZERO bands and its columns as clusters; measured on `kanban / Alpha /
        // t1[Beta]`: 1 node, 0 bands, and the terminal drew the card `Beta` and the column box but
        // never `Alpha`. The band overlay stays for journey, whose lanes are bands.
        //
        // Placed at the first INTERIOR row rather than over the top border: the border row is the
        // box's own geometry and overwriting it would trade a drawn edge for the text. Skipped
        // entirely unless every target cell is blank, so a title can never displace a card label or
        // a nested cluster's border — a name that overwrote the content it names is a worse outcome
        // than the missing name this fixes.
        if self.config.show_clusters && ir.diagram_type != fm_core::DiagramType::Kanban {
            // The same ancestor reservation the canvas pass applied, so a nested boundary's caption
            // is written at the row its box was actually drawn at (bd-c23yq). Without it the inner
            // `Core` and `[SYSTEM]` were written at the un-pushed row, where the blank-cell guard
            // correctly refused them — the outer boundary's own caption was already there.
            let overlay_ancestor_pushes = c4_cluster_pushes(ir, &layout.clusters);
            for (cluster_order, cluster_box) in layout.clusters.iter().enumerate() {
                let title = cluster_box
                    .title
                    .as_deref()
                    .or_else(|| {
                        ir.clusters
                            .get(cluster_box.cluster_index)
                            .and_then(|cluster| cluster.title)
                            .and_then(|label_id| ir.labels.get(label_id.0))
                            .map(|label| label.text.as_str())
                    })
                    .unwrap_or("");
                if title.is_empty() {
                    continue;
                }
                let (x, y, w, h) = self.bounds_to_cells(&cluster_box.bounds, scale_x, scale_y);
                let y = y + overlay_ancestor_pushes
                    .get(&cluster_order)
                    .copied()
                    .unwrap_or(0);
                // `h < 3` has no interior row at all, and `w < 3` no room between the side borders.
                if w < 3 || h < 3 {
                    continue;
                }
                let row = y + 1;
                if row >= lines.len() {
                    continue;
                }
                let text = fit_cell_text(&self.truncate_label(title), w - 2);
                let start = x + 1;
                // The canvas fills empty cells with the BLANK BRAILLE PATTERN, not a space, so a
                // space-only check would read every empty cell as occupied and drop every title.
                let is_free = (0..text.width()).all(|offset| {
                    let col = start + offset;
                    col < cell_width
                        && lines[row]
                            .get(col)
                            .is_some_and(|cell| *cell == ' ' || *cell == '\u{2800}')
                });
                if !is_free {
                    continue;
                }
                let cluster_label_style = styles.cluster_label_style(cluster_box.cluster_index);
                stage_cell_label_styled(
                    &mut lines[row],
                    &mut text_labels,
                    (start, row),
                    &text,
                    w - 2,
                    true,
                    cluster_label_style,
                );

                // THE C4 BOUNDARY TYPE, on its own row beneath the label (bd-c23yq).
                //
                // mermaid draws a boundary as label-then-type and both the SVG and canvas arms do.
                // The terminal could not, because a contained node's box began on the very row the
                // type needed. It now begins `C4_CAPTION_ROWS + 1` rows lower — the `+ 1` clears the
                // node's own top border, which a two-row reservation measurably did not and which
                // is why the first attempt at this concluded the row was unreachable.
                //
                // Still written under the blank-cell guard: if anything did reach this row the type
                // yields, because a type that overwrote a node border would trade one piece of
                // dropped content for another.
                if let Some(kind) = ir
                    .clusters
                    .get(cluster_box.cluster_index)
                    .and_then(|cluster| cluster.c4_boundary_type.as_deref())
                {
                    let type_row = row + 1;
                    let type_text = fit_cell_text(&format!("[{kind}]"), w.saturating_sub(2));
                    if type_row < lines.len() && !type_text.is_empty() {
                        stage_cell_label(
                            &mut lines[type_row],
                            &mut text_labels,
                            (start, type_row),
                            &type_text,
                            w.saturating_sub(2),
                            true,
                        );
                    }
                }

                // ⚠️ HISTORY, kept because it records two measured dead ends and their causes.
                //
                // mermaid draws a boundary as two rows (label, then its bracketed type) and both the
                // SVG and canvas arms do the same. TWO attempts at the terminal twin were written,
                // measured, and reverted:
                //
                //   1. Write `[SYSTEM]` into `row + 1` under the blank-cell guard above. Never drew
                //      anything at width 80, 160 or 240 -- the guard refused every time.
                //   2. Additionally reserve a caption row in fm-layout, which is what the incumbent
                //      does (`drawInsideBoundary` advances its cursor past the type before placing
                //      any child). That made the row REACH `lines` -- instrumented and confirmed
                //      written -- and it still did not survive to the output.
                //
                // THE REASON, measured rather than reasoned: the node overlay runs AFTER this one
                // and does not check what it paints over. A C4 node draws a name header, a divider
                // and its type rows, and that divider lands exactly on the caption band, so the
                // written `[SYSTEM]` is overwritten before the frame is emitted. Where a boundary
                // contains only other BOUNDARIES the row does survive -- `[ENTERPRISE]` and
                // `[custom]` appeared at widths 160 and 240 -- which is how partial, inconsistent
                // coverage would have shipped had this not been checked per-fixture.
                //
                // A correct fix has to give the caption its own cell rows in the TERMINAL's own
                // coordinate space and offset node drawing accordingly; reserving pixels upstream
                // cannot do it, because this surface scales the whole diagram to fit its row count.
            }
        }

        // Resolved gantt name placements, indexed by node. Built once rather than scanned per node,
        // and only when the diagram actually has any -- every other diagram type leaves this `None`
        // and takes exactly the path it took before.
        let gantt_label_by_node: Option<
            std::collections::HashMap<usize, &fm_layout::LayoutGanttTaskLabel>,
        > = if layout.extensions.gantt_task_labels.is_empty() {
            None
        } else {
            Some(
                layout
                    .extensions
                    .gantt_task_labels
                    .iter()
                    .map(|entry| (entry.node_index, entry))
                    .collect(),
            )
        };

        // Overlay node labels.
        // Same reservation the canvas pass applied, so the text follows the box it belongs to
        // rather than staying where the box used to be (bd-c23yq).
        let overlay_caption_pushes = c4_node_pushes(ir);
        for node_box in &layout.nodes {
            let (x, y, w, h) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
            let y = y + overlay_caption_pushes
                .get(&node_box.node_index)
                .copied()
                .unwrap_or(0);
            let ir_node = ir.nodes.get(node_box.node_index);

            if ir_node.is_some_and(is_layout_only_node) {
                continue;
            }

            if ir.diagram_type == fm_core::DiagramType::Kanban
                || layout
                    .extensions
                    .journey
                    .as_ref()
                    .is_some_and(|journey| journey.step(node_box.node_index).is_some())
            {
                continue;
            }

            if self.overlay_sequence_participant_labels(
                &mut lines,
                &mut text_labels,
                ir,
                node_box,
                (scale_x, scale_y),
            ) {
                continue;
            }

            if let Some(node) = ir_node {
                let before = text_labels.len();
                if self.overlay_node_compartments(
                    &mut lines,
                    &mut text_labels,
                    (x, y, w, h),
                    ir,
                    node,
                    cell_width,
                ) {
                    let label_style = styles.node_label_style(node_box.node_index);
                    if label_style.has_sgr() {
                        for label in &mut text_labels[before..] {
                            label.style = label_style;
                        }
                    }
                    continue;
                }
            }

            let Some(label) = self.node_display_label(ir, ir_node, &node_box.node_id) else {
                continue;
            };

            // GANTT TASK NAMES honour the placement layout resolved for them (bd-t1jj).
            //
            // The generic path below centres a label on its node and lets an oversized one overflow
            // to the RIGHT. For a gantt bar that is wrong in one specific, measured way: a task whose
            // name is wider than its bar AND whose bar sits near the right edge has nowhere to
            // overflow, so the name is clipped at the canvas edge and LOST. Measured on a three-task
            // chart at 80 columns, `FinalIntegrationAndSignoffPhase` did not appear at all, while the
            // same chart at 120 columns showed it -- a name that survives only if the terminal is
            // wide enough is not a name the reader can rely on.
            //
            // `extensions.gantt_task_labels` already solved this: layout resolves each task to
            // Inside / OutsideRight / OutsideLeft and hands back the anchor x, choosing OutsideLeft
            // precisely when there is no room to the right. fm-render-svg consumes it; the terminal
            // did not.
            //
            // ANCHOR CONVENTION matches the SVG arm exactly, which is why the two backends cannot
            // disagree about where a name sits: OutsideRight anchors the text's LEFT edge ("start"),
            // OutsideLeft its RIGHT edge ("end"), Inside its CENTRE ("middle"). In cells the start
            // column is therefore the anchor, the anchor minus the length, or the anchor minus half
            // the length.
            let gantt_anchor = gantt_label_by_node
                .as_ref()
                .and_then(|map| map.get(&node_box.node_index));

            let label_lines: Vec<&str> = label.lines().collect();
            let start_y = if fm_layout::edge_labels::uses_graph_edge_labels(ir.diagram_type) {
                // A 2.8-cell-high box has an interior row. Flooring its height before centering
                // puts the text on its top border instead of that actual geometric center.
                self.point_to_cells(&node_box.bounds.center(), scale_x, scale_y)
                    .1
                    .saturating_sub(label_lines.len() / 2)
            } else {
                y + (h.saturating_sub(label_lines.len())) / 2
            };

            for (i, line) in label_lines.iter().enumerate() {
                let available = if gantt_anchor.is_some() {
                    cell_width
                } else {
                    w.saturating_sub(2)
                };
                let line = self.fit_node_label_line(ir, ir_node, line, available);
                let label_len = line.width();
                let label_x = match gantt_anchor {
                    Some(entry) => {
                        // Mirror `bounds_to_cells`' x arithmetic so the anchor lands in the same cell
                        // space as every other overlay.
                        let anchor = (entry.x * scale_x) as isize + self.config.padding as isize;
                        let start = match entry.placement {
                            fm_layout::GanttLabelPlacement::OutsideRight => anchor,
                            fm_layout::GanttLabelPlacement::OutsideLeft => {
                                anchor - isize::try_from(label_len).unwrap_or(0)
                            }
                            fm_layout::GanttLabelPlacement::Inside => {
                                anchor - isize::try_from(label_len).unwrap_or(0) / 2
                            }
                        };
                        usize::try_from(start.max(0)).unwrap_or(0)
                    }
                    None => x + (w.saturating_sub(label_len)) / 2,
                };
                let label_y = start_y + i;

                if label_y < lines.len() {
                    stage_cell_label_styled(
                        &mut lines[label_y],
                        &mut text_labels,
                        (label_x, label_y),
                        &line,
                        available,
                        false,
                        styles.node_label_style(node_box.node_index),
                    );
                }
            }
        }

        for node_box in &layout.extensions.sequence_mirror_headers {
            let (x, y, w, h) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
            let ir_node = ir.nodes.get(node_box.node_index);

            if ir_node.is_some_and(is_layout_only_node) {
                continue;
            }

            if self.overlay_sequence_participant_labels(
                &mut lines,
                &mut text_labels,
                ir,
                node_box,
                (scale_x, scale_y),
            ) {
                continue;
            }

            let Some(label) = self.node_display_label(ir, ir_node, &node_box.node_id) else {
                continue;
            };

            let label_lines: Vec<&str> = label.lines().collect();
            let start_y = y + (h.saturating_sub(label_lines.len())) / 2;

            for (i, line) in label_lines.iter().enumerate() {
                let line = self.fit_node_label_line(ir, ir_node, line, w.saturating_sub(2));
                let label_len = line.width();
                let label_x = x + (w.saturating_sub(label_len)) / 2;
                let label_y = start_y + i;

                if label_y < lines.len() {
                    stage_cell_label_styled(
                        &mut lines[label_y],
                        &mut text_labels,
                        (label_x, label_y),
                        &line,
                        w.saturating_sub(2),
                        false,
                        styles.node_label_style(node_box.node_index),
                    );
                }
            }
        }

        // Central connections are foreground geometry even when a newly created participant
        // has its name at that point. Existing staged labels yield to occupied geometry cells.
        for &(x, y, glyph) in foreground {
            if let Some(cell) = lines.get_mut(y).and_then(|row| row.get_mut(x)) {
                *cell = glyph;
            }
        }

        // Overlay edge labels.
        //
        // Edges in opposite directions often share a geometric midpoint. Keep a separate record
        // of label rectangles so the later relationship does not overwrite an earlier one (for
        // example, turning `1: Place order` and `2: Confirm order` into `1:2: Confirm order`).
        let mut edge_label_rects: Vec<_> = foreground
            .iter()
            .map(|&(x, y, _)| (x, y, x.saturating_add(1), y.saturating_add(1)))
            .collect();
        // Protect the actual node and annotation boxes, not just text already stamped into them.
        // A label in a blank node interior reads as content of that node. Composite-state boxes
        // are containers: only their border is protected, so internal transitions can be named.
        for node_box in &layout.nodes {
            let (x, y, w, h) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
            let y = y + overlay_caption_pushes
                .get(&node_box.node_index)
                .copied()
                .unwrap_or(0);
            if fm_layout::is_composite_state_node(ir, node_box) {
                edge_label_rects.extend([
                    (x, y, x + w, y + 1),
                    (x, y + h, x + w + 1, y + h + 1),
                    (x, y, x + 1, y + h + 1),
                    (x + w, y, x + w + 1, y + h + 1),
                ]);
            } else if !ir
                .nodes
                .get(node_box.node_index)
                .is_some_and(is_layout_only_node)
            {
                edge_label_rects.push((x, y, x + w + 1, y + h + 1));
            }
        }
        for bounds in layout
            .extensions
            .state_notes
            .iter()
            .map(|note| &note.bounds)
            .chain(
                layout
                    .extensions
                    .sequence_notes
                    .iter()
                    .map(|note| &note.bounds),
            )
            .chain(
                layout
                    .extensions
                    .sequence_mirror_headers
                    .iter()
                    .map(|node| &node.bounds),
            )
        {
            let (x, y, w, h) = self.bounds_to_cells(bounds, scale_x, scale_y);
            edge_label_rects.push((x, y, x + w + 1, y + h + 1));
        }
        // Keep all prior overlay text, including text wider than its node's scaled box. The
        // sub-cell raster only emits block/braille glyphs; everything else is authored content
        // or an annotation border that must survive the next label.
        for (y, row) in lines.iter().enumerate() {
            for (x, ch) in row.iter().enumerate() {
                if !matches!(*ch, ' ' | '\u{2580}'..='\u{259f}' | '\u{2800}'..='\u{28ff}') {
                    edge_label_rects.push((x, y, x + 1, y + 1));
                }
            }
        }
        if generic_terminal_diagram_title(ir).is_some() {
            edge_label_rects.push((0, 0, cell_width, 1));
        }
        edge_label_rects.extend(cell_label_rects(&text_labels));
        for edge_path in &layout.edges {
            if edge_path.points.len() < 2 || is_invisible_edge(ir, edge_path) {
                continue;
            }
            if ir.diagram_type != fm_core::DiagramType::Sequence
                && !fm_layout::edge_labels::uses_graph_edge_labels(ir.diagram_type)
                && let Some(label_id) = ir.edges.get(edge_path.edge_index).and_then(|e| e.label)
                && let Some(label) = ir.labels.get(label_id.0)
            {
                let base_label = self.truncate_label(&label.text);
                let truncated = if ir.diagram_type == fm_core::DiagramType::C4Dynamic {
                    // C4Dynamic diagrams use the declaration order as part of their meaning:
                    // Mermaid numbers each relationship while drawing it, leaving the parsed label
                    // unchanged so the same relationship syntax remains bare in C4Context.
                    format!("{}: {base_label}", edge_path.edge_index + 1)
                } else {
                    base_label
                };
                let label_lines: Vec<_> = truncated
                    .lines()
                    .map(|line| fit_cell_text(line, cell_width))
                    .collect();

                let (mid_x, mid_y) = if edge_path.points.len() == 4 {
                    let p1 = &edge_path.points[1];
                    let p2 = &edge_path.points[2];
                    let px = f32::midpoint(p1.x, p2.x);
                    let py = f32::midpoint(p1.y, p2.y);
                    self.point_to_cells(&fm_layout::LayoutPoint { x: px, y: py }, scale_x, scale_y)
                } else if edge_path.points.len() == 2 {
                    let p1 = &edge_path.points[0];
                    let p2 = &edge_path.points[1];
                    let px = f32::midpoint(p1.x, p2.x);
                    let py = f32::midpoint(p1.y, p2.y);
                    self.point_to_cells(&fm_layout::LayoutPoint { x: px, y: py }, scale_x, scale_y)
                } else {
                    let mid_idx = edge_path.points.len() / 2;
                    self.point_to_cells(&edge_path.points[mid_idx], scale_x, scale_y)
                };

                let label_width = label_lines
                    .iter()
                    .map(|line| line.width())
                    .max()
                    .unwrap_or(0);
                let preferred_y = mid_y.saturating_sub(label_lines.len() / 2);
                let (label_x, start_y) = place_edge_label(
                    &edge_label_rects,
                    mid_x,
                    preferred_y,
                    label_width,
                    label_lines.len(),
                    cell_width,
                    lines.len(),
                );

                // Clear one whole backing plate, including a one-cell horizontal gutter. This
                // keeps short continuation rows from being threaded through connector glyphs.
                for row in lines.iter_mut().skip(start_y).take(label_lines.len()) {
                    let left = label_x.saturating_sub(1);
                    let right = (label_x + label_width + 1).min(cell_width).min(row.len());
                    if left < right {
                        row[left..right].fill(' ');
                    }
                }
                for (i, line) in label_lines.iter().enumerate() {
                    let line_x = label_x + label_width.saturating_sub(line.width()) / 2;
                    let label_y = start_y + i;

                    if label_y < lines.len() {
                        stage_cell_label_styled(
                            &mut lines[label_y],
                            &mut text_labels,
                            (line_x, label_y),
                            line,
                            cell_width.saturating_sub(line_x),
                            false,
                            styles.edge_label_style(edge_path.edge_index),
                        );
                    }
                }
                edge_label_rects.push((
                    label_x.saturating_sub(1),
                    start_y,
                    label_x.saturating_add(label_width + 1).min(cell_width),
                    start_y.saturating_add(label_lines.len()).min(lines.len()),
                ));
            }

            self.overlay_edge_cardinalities(
                &mut lines,
                &mut text_labels,
                &mut edge_label_rects,
                ir,
                edge_path,
                (scale_x, scale_y),
            );
        }

        // TREEMAP and RADAR text (bd-dw450). The geometry pass drew their boxes, rings and spokes;
        // without this the terminal shows a diagram whose every label is missing, which is only a
        // little better than the blank canvas it used to show.
        //
        // Every write goes through `write_if_blank`, which refuses to overwrite an occupied cell.
        // That is the rule the band and cluster overlays already work under, and for the same
        // reason: an overlay that displaces content trades a missing label for a corrupted diagram.
        let mut write_if_blank =
            |lines: &mut Vec<Vec<char>>, row: usize, col: usize, text: &str| {
                if row >= lines.len() || text.width() > cell_width.saturating_sub(col) {
                    return false;
                }
                stage_cell_label(
                    &mut lines[row],
                    &mut text_labels,
                    (col, row),
                    text,
                    cell_width.saturating_sub(col),
                    true,
                )
            };

        if let Some(meta) = ir.treemap_meta.as_ref() {
            for tile in &layout.extensions.treemap_tiles {
                let Some(item) = meta.nodes.get(tile.node) else {
                    continue;
                };
                let (x, y, w, h) = self.bounds_to_cells(&tile.bounds, scale_x, scale_y);
                let caption = self.truncate_label(&format!(
                    "{} {}",
                    item.label,
                    format_terminal_treemap_value(tile.value)
                ));
                let width = caption.width();
                if width + 2 > w {
                    continue;
                }
                // A LEAF is captioned at its centre and a SECTION just inside its top edge, which
                // is where each one has room: a section's middle is full of its children.
                let (row, col) = if tile.is_leaf {
                    (y + h / 2, x + (w.saturating_sub(width)) / 2)
                } else {
                    (y + 1, x + 1)
                };
                write_if_blank(&mut lines, row, col, &caption);
            }
        }

        if let Some((meta, radar)) = ir.radar_meta.as_ref().zip(layout.extensions.radar.as_ref()) {
            for (index, axis) in radar.axes.iter().enumerate() {
                let Some(declared) = meta.axes.get(index) else {
                    continue;
                };
                let (ax, ay) = self.point_to_cells(&axis.label_anchor, scale_x, scale_y);
                let caption = fit_cell_text(&self.truncate_label(declared.display()), cell_width);
                let width = caption.width();
                // Centre the caption on the anchor, then pull it back inside the grid rather than
                // dropping it: an axis label sits at the extreme of the wheel by construction, so
                // "off the edge" is the normal case, not an error case.
                let col = ax
                    .saturating_sub(width / 2)
                    .min(cell_width.saturating_sub(width));

                // ⚠️ ONE CANDIDATE ROW IS NOT ENOUGH, and the anchor row is the WORST single bet.
                // Measured: the label sits 15 layout units beyond the spoke's tip, which at terminal
                // resolution is less than one cell — so it lands on the spoke's own last cell, the
                // blank guard correctly refuses, and the label is dropped. The topmost axis of a
                // three-axis wheel went missing entirely that way while the other two, whose spokes
                // end mid-cell, were fine.
                //
                // So STEP AWAY FROM THE CENTRE until a clear row is found: away is where there is
                // nothing left to collide with, and it is the direction the label already points.
                // Same shape as the band overlay's row scan, and for the same reason.
                let outward: isize = if axis.label_anchor.y < radar.center.y {
                    -1
                } else {
                    1
                };
                for attempt in 0..3_isize {
                    let Ok(row) = usize::try_from(ay as isize + outward * attempt) else {
                        break;
                    };
                    if write_if_blank(&mut lines, row, col, &caption) {
                        break;
                    }
                }
            }
            if meta.show_legend {
                for (index, curve) in meta.curves.iter().enumerate() {
                    let caption = self.truncate_label(curve.display());
                    let row = 1 + index;
                    write_if_blank(&mut lines, row, 1, &caption);
                }
            }
        }

        if ir.diagram_type == fm_core::DiagramType::Info {
            let version = concat!("v", env!("CARGO_PKG_VERSION"));
            let row = cell_height / 2;
            let col = cell_width.saturating_sub(version.chars().count()) / 2;
            write_if_blank(&mut lines, row, col, version);
        }

        if let Some(title) = generic_terminal_diagram_title(ir)
            && let Some(first_line) = lines.first_mut()
        {
            let title = fit_cell_text(&self.truncate_label(title), cell_width);
            let start_x = cell_width.saturating_sub(title.width()) / 2;
            stage_cell_label(
                first_line,
                &mut text_labels,
                (start_x, 0),
                &title,
                cell_width,
                false,
            );
        }

        self.overlay_journey_labels(&mut lines, &mut text_labels, ir, layout, (scale_x, scale_y));
        self.overlay_packet_bit_labels(&mut lines, ir, layout, scale_x, scale_y);
        edge_label_rects.extend(cell_label_rects(&text_labels));
        let (mut labels, occluded) = if ir.diagram_type == fm_core::DiagramType::Sequence {
            self.overlay_sequence_labels(
                &mut lines,
                ir,
                layout,
                scale_x,
                scale_y,
                &edge_label_rects,
            )
        } else {
            self.overlay_graph_edge_labels(
                &mut lines,
                ir,
                layout,
                scale_x,
                scale_y,
                &edge_label_rects,
            )
        };
        labels.extend(self.kanban_cell_labels(&lines, ir, layout, scale_x, scale_y));
        for label in &mut labels {
            if label.edge_index != usize::MAX && !label.style.has_sgr() {
                label.style = styles.edge_label_style(label.edge_index);
            }
        }
        text_labels.extend(labels);
        let cells = compose_cell_labels_grid(&lines, &style_grid, &text_labels);
        let output = if self.config.color_mode.is_enabled() {
            cells.to_ansi_string(self.config.color_mode, false)
        } else {
            serialize_cell_labels(&lines, &text_labels, false)
        };
        (cells, output, occluded)
    }

    /// A Journey card's score and actors are content, independent of the label-line budget.
    /// Use the shared measured rows in both raster paths, with one whole cell row per item.
    /// Empty/invalid scores remain absent and actor spelling comes from the original metadata.
    fn overlay_journey_labels(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        (scale_x, scale_y): (f32, f32),
    ) {
        let Some(journey) = layout
            .extensions
            .journey
            .as_ref()
            .filter(|_| self.config.show_labels)
        else {
            return;
        };

        // Compact hides cluster decoration, not the declared section membership. Each section
        // is captioned once; per-task bands would repeat it above every card.
        if !self.config.show_clusters {
            for cluster in &layout.clusters {
                let Some(title) = cluster.title.as_deref().or_else(|| {
                    ir.clusters
                        .get(cluster.cluster_index)
                        .and_then(|cluster| cluster.title)
                        .and_then(|id| ir.labels.get(id.0))
                        .map(|label| label.text.as_str())
                }) else {
                    continue;
                };
                let (x, y, w, _) = self.bounds_to_cells(&cluster.bounds, scale_x, scale_y);
                if let Some(row) = grid.get_mut(y) {
                    stage_cell_label(row, labels, (x + 1, y), title, w.saturating_sub(2), true);
                }
            }
        }

        // Layout reserves the actor overview above the section frames. Reflow the original
        // names into that band in display columns instead of appending rows beyond the viewport.
        // Deriving the names from currently visible tasks also prevents a hidden task's actors
        // leaking through a layout that a caller computed before changing its visibility.
        if let Some(first) = journey.legend.first() {
            let mut actors: Vec<_> = ir
                .nodes
                .iter()
                .filter(|node| !is_layout_only_node(node))
                .filter_map(|node| node.journey_meta.as_deref())
                .flat_map(|meta| meta.actors.iter().map(String::as_str))
                .filter(|actor| !actor.is_empty())
                .collect();
            actors.sort_unstable();
            actors.dedup();
            let min_y = journey
                .legend
                .iter()
                .map(|row| row.bounds.y)
                .fold(first.bounds.y, f32::min);
            let max_y = journey
                .legend
                .iter()
                .map(|row| row.bounds.y + row.bounds.height)
                .fold(min_y, f32::max);
            let (_, top) = self.layout_point_to_cells(0.0, min_y, scale_x, scale_y);
            let (_, bottom) = self.layout_point_to_cells(0.0, max_y, scale_x, scale_y);
            let top = top.saturating_add(self.config.padding);
            let bottom = bottom
                .saturating_add(self.config.padding)
                .max(top.saturating_add(1))
                .min(grid.len());
            let left = self.config.padding;
            let width = grid
                .get(top)
                .map_or(0, |row| row.len().saturating_sub(left.saturating_mul(2)));
            let mut actor_lines = Vec::new();
            let mut line = String::from("Actors: ");
            for actor in actors {
                let separator = if line == "Actors: " || line.is_empty() {
                    ""
                } else {
                    ", "
                };
                if line.width() + separator.len() + actor.width() > width && line != "Actors: " {
                    actor_lines.push(line);
                    line = String::new();
                } else {
                    line.push_str(separator);
                }
                line.push_str(actor);
            }
            if line != "Actors: " {
                actor_lines.push(line);
            }
            let count = actor_lines.len().min(bottom.saturating_sub(top));
            for (index, line) in actor_lines.iter().take(count).enumerate() {
                let text = if index + 1 == count && count < actor_lines.len() {
                    "…"
                } else {
                    line
                };
                let y = top + index;
                stage_cell_label(&mut grid[y], labels, (left, y), text, width, true);
            }
        }

        for node_box in &layout.nodes {
            let Some(node) = ir
                .nodes
                .get(node_box.node_index)
                .filter(|node| !is_layout_only_node(node))
            else {
                continue;
            };
            let Some(step) = journey.step(node_box.node_index) else {
                continue;
            };
            let (x, y, w, h) = self.bounds_to_cells(&node_box.bounds, scale_x, scale_y);
            let left = x.saturating_add(1);
            let top = y.saturating_add(1);
            let bottom = y.saturating_add(h.saturating_sub(1)).min(grid.len());
            let count = step.rows.len().min(bottom.saturating_sub(top));
            if count == 0 {
                continue;
            }
            let mut next_y = top;
            for (index, row) in step.rows.iter().take(count).enumerate() {
                let (_, preferred_y) = self.point_to_cells(&row.bounds.center(), scale_x, scale_y);
                // Quantization must not put two rows on top of each other. Leave a cell for
                // every remaining row, even when a large font's measured spacing is compressed.
                let target_y = preferred_y.clamp(next_y, bottom - (count - index));
                next_y = target_y + 1;
                let cells = &mut grid[target_y];
                let width = w.saturating_sub(2).min(cells.len().saturating_sub(left));
                let text = if index + 1 == count && count < step.rows.len() {
                    // An impossible viewport must disclose omitted rows, not imply a task had
                    // no actors or no score. Outline still suppresses all text explicitly.
                    String::from("…")
                } else if index == 0 && row.role == fm_layout::JourneyTextRole::Title {
                    let text = self.decorate_node_label(ir, node, row.text.clone());
                    self.fit_node_label_line(ir, Some(node), &text, width)
                } else if row.role == fm_layout::JourneyTextRole::Score && row.text.width() > width
                {
                    // Never truncate a quantity into a different score.
                    let score = row.text.strip_prefix("Score: ").unwrap_or(&row.text);
                    if score.width() <= width {
                        score.to_owned()
                    } else {
                        String::from("…")
                    }
                } else {
                    fit_cell_text(&row.text, width)
                };
                let col = left + width.saturating_sub(text.width()) / 2;
                stage_cell_label(cells, labels, (col, target_y), &text, width, false);
            }
        }
    }

    /// Keep measured Kanban content on distinct terminal rows. Unicode text is emitted by
    /// the width-aware serializer, and constrained viewports never paint over frame borders.
    fn kanban_cell_labels(
        &self,
        grid: &[Vec<char>],
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        scale_x: f32,
        scale_y: f32,
    ) -> Vec<CellLabel> {
        let mut labels: Vec<CellLabel> = Vec::new();
        if !self.config.show_labels || ir.diagram_type != fm_core::DiagramType::Kanban {
            return labels;
        }
        let mut append = |text: &str, x: usize, y: usize, width: usize, exact: bool| {
            let Some(row) = grid.get(y) else { return };
            let width = width.min(row.len().saturating_sub(x));
            if width == 0 {
                return;
            }
            let mut text: String = text
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect();
            if text.width() > width {
                if exact {
                    // A shortened WIP count would report a different quantity.
                    return;
                }
                while text.width() >= width {
                    text.pop();
                }
                text.push('…');
            }
            let end = x + text.width();
            if text.is_empty()
                || !row[x..end].iter().copied().all(blank_terminal_cell)
                || labels
                    .iter()
                    .any(|label| label.y == y && label.x < end && x < label.x + label.width)
            {
                return;
            }
            let mut label = CellLabel::new(usize::MAX, false, vec![text]);
            label.x = x;
            label.y = y;
            labels.push(label);
        };
        if self.config.show_clusters {
            let metrics = fm_core::FontMetrics::default_metrics();
            for cluster in &layout.clusters {
                let (x, y, w, h) = self.bounds_to_cells(&cluster.bounds, scale_x, scale_y);
                let caption = fm_layout::cluster_caption::ClusterCaptionLayout::new(
                    ir,
                    cluster.cluster_index,
                    cluster.title.as_deref(),
                    &metrics,
                );
                let mut next_y = y + 1;
                for row in &caption.rows {
                    let (_, baseline) = self.point_to_cells(
                        &fm_layout::LayoutPoint {
                            x: cluster.bounds.x,
                            y: cluster.bounds.y + row.baseline,
                        },
                        scale_x,
                        scale_y,
                    );
                    let target_y = baseline.max(next_y);
                    if target_y >= y + h.saturating_sub(1) {
                        break;
                    }
                    append(
                        &row.text,
                        x + 1,
                        target_y,
                        w.saturating_sub(2),
                        matches!(
                            row.kind,
                            fm_layout::cluster_caption::ClusterCaptionRowKind::Wip
                        ),
                    );
                    next_y = target_y + 1;
                }
            }
        }
        let metrics = fm_core::FontMetrics::default_metrics();
        for node in &layout.nodes {
            let Some(ir_node) = ir.nodes.get(node.node_index) else {
                continue;
            };
            if ir_node.hidden {
                continue;
            }
            let declared = ir.resolved_node_style(node.node_index);
            let card_metrics = declared.get("font-family").map(|family| {
                fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                    preset: fm_core::FontPreset::from_family(family),
                    ..metrics.config().clone()
                })
            });
            let card = fm_core::KanbanCardLayout::new(
                ir.kanban_card(node.node_index),
                ir.node_display_text(ir_node),
                card_metrics.as_ref().unwrap_or(&metrics),
                Some(node.bounds.width),
                declared.get("font-size").map(String::as_str),
            );
            let top = node.bounds.y + ((node.bounds.height - card.height) * 0.5).max(0.0);
            let (x, y, w, h) = self.bounds_to_cells(&node.bounds, scale_x, scale_y);
            let mut next_y = y + 1;
            for row in &card.rows {
                let (left, center_y) = self.point_to_cells(
                    &fm_layout::LayoutPoint {
                        x: node.bounds.x + card.padding,
                        y: top + row.center_y,
                    },
                    scale_x,
                    scale_y,
                );
                let target_y = center_y.max(next_y);
                if target_y >= y + h.saturating_sub(1) {
                    break;
                }
                let left = left.max(x + 1);
                append(
                    &row.text,
                    left,
                    target_y,
                    (x + w.saturating_sub(1)).saturating_sub(left),
                    false,
                );
                next_y = target_y + 1;
            }
        }
        labels
    }

    /// Keep the packet scale on a complete cell row above each field segment. Numbers are
    /// indivisible data: a tight viewport may omit a range, but must never shorten its digits,
    /// join neighbouring values, or paint over the field name. Both raster paths use this pass.
    fn overlay_packet_bit_labels(
        &self,
        grid: &mut [Vec<char>],
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        scale_x: f32,
        scale_y: f32,
    ) {
        if !self.config.show_labels
            || ir.diagram_type != fm_core::DiagramType::PacketBeta
            || !scale_x.is_finite()
            || !scale_y.is_finite()
            || scale_x <= 0.0
            || scale_y <= 0.0
        {
            return;
        }
        let labels =
            fm_layout::packet_bit_labels(ir, layout, &fm_core::FontMetrics::default_metrics());
        let mut segments: std::collections::BTreeMap<_, _> = layout
            .nodes
            .iter()
            .map(|node| ((node.node_index, 0), node.bounds))
            .collect();
        for continuation in &layout.extensions.packet_field_continuations {
            if continuation.segment > 0 {
                segments
                    .entry((continuation.node_index, continuation.segment))
                    .or_insert(continuation.bounds);
            }
        }

        for range in labels.chunk_by(|left, right| {
            left.node_index == right.node_index && left.segment == right.segment
        }) {
            let first = &range[0];
            let Some(bounds) = segments.get(&(first.node_index, first.segment)) else {
                continue;
            };
            let (left, top) = self.layout_point_to_cells(bounds.x, bounds.y, scale_x, scale_y);
            let Some(top) = top.checked_add(self.config.padding) else {
                continue;
            };
            let Some(base_row) = top.checked_sub(1).filter(|_| top < grid.len()) else {
                continue;
            };
            let width = grid[base_row].len();
            if left
                .checked_add(self.config.padding)
                .is_none_or(|left| left >= width)
            {
                continue;
            }

            let runs: Option<Vec<_>> = range
                .iter()
                .map(|label| {
                    // Shared lanes are one font height plus four layout units apart. Preserve
                    // their order with at least one whole terminal row between baselines.
                    let lane_distance = (bounds.y - 4.0 - label.y).max(0.0);
                    let lane = (lane_distance / (label.font_size + 4.0)).round() as usize;
                    let row_offset = ((lane_distance * scale_y).ceil() as usize).max(lane);
                    let row = base_row.checked_sub(row_offset)?;
                    let (anchor, _) =
                        self.layout_point_to_cells(label.x, label.y, scale_x, scale_y);
                    let anchor = anchor.checked_add(self.config.padding)?;
                    let length = label.text.len(); // Shared bit labels contain ASCII digits only.
                    let col = match label.align {
                        fm_layout::TextAlign::Start => anchor,
                        fm_layout::TextAlign::Middle => anchor.checked_sub(length / 2)?,
                        fm_layout::TextAlign::End => anchor.checked_sub(length)?,
                    };
                    let end = col.checked_add(length)?;
                    (length > 0 && end <= width).then_some((row, col, label.text.as_str()))
                })
                .collect();
            let Some(mut runs) = runs else {
                continue;
            };
            runs.sort_by_key(|(row, col, _)| (*row, *col));
            if runs
                .windows(2)
                .any(|pair| pair[0].0 == pair[1].0 && pair[0].1 + pair[0].2.len() >= pair[1].1)
                || runs.iter().any(|(row, col, text)| {
                    let left = col.saturating_sub(1);
                    let right = (col + text.len()).saturating_add(1).min(width);
                    !grid[*row][left..right]
                        .iter()
                        .copied()
                        .all(blank_terminal_cell)
                })
            {
                continue;
            }
            // Check the whole range before writing either end, including one separating cell.
            for (row, col, text) in runs {
                for (offset, digit) in text.chars().enumerate() {
                    grid[row][col + offset] = digit;
                }
            }
        }
    }

    /// Sequence messages carry the same captions and directive-scoped counters in every
    /// terminal mode. Keep the counter outside the caption budget: shortening a message must
    /// never turn its ordinal into a different number, including on unlabeled self messages.
    #[allow(clippy::too_many_arguments)]
    fn overlay_sequence_labels(
        &self,
        grid: &mut [Vec<char>],
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        scale_x: f32,
        scale_y: f32,
        protected: &[(usize, usize, usize, usize)],
    ) -> (Vec<CellLabel>, usize) {
        if !self.config.show_labels || ir.diagram_type != fm_core::DiagramType::Sequence {
            return (Vec::new(), 0);
        }
        let width = grid.first().map_or(0, Vec::len);
        let height = grid.len();
        let mut labels = self.overlay_sequence_note_labels(grid, layout, scale_x, scale_y);
        let mut occluded = 0;
        let mut blocked = vec![false; width * height];
        let mut protect = |left: usize, top: usize, right: usize, bottom: usize| {
            for row in top.min(height)..bottom.min(height) {
                blocked[row * width + left.min(width)..row * width + right.min(width)].fill(true);
            }
        };
        for bounds in layout
            .nodes
            .iter()
            .chain(&layout.extensions.sequence_mirror_headers)
            .map(|node| &node.bounds)
            .chain(
                layout
                    .extensions
                    .sequence_notes
                    .iter()
                    .map(|note| &note.bounds),
            )
        {
            let (x, y, w, h) = self.bounds_to_cells(bounds, scale_x, scale_y);
            protect(x, y, x.saturating_add(w + 1), y.saturating_add(h + 1));
        }
        for &(left, top, right, bottom) in protected {
            protect(left, top, right, bottom);
        }
        self.overlay_sequence_fragment_labels(
            grid,
            ir,
            layout,
            (scale_x, scale_y),
            &blocked,
            &mut labels,
        );

        for path in &layout.edges {
            if path.bundled || path.points.len() < 2 || is_invisible_edge(ir, path) {
                continue;
            }
            let number = ir
                .sequence_meta
                .as_ref()
                .and_then(|meta| meta.autonumber_value(path.edge_index))
                .map(|value| value.to_string());
            let caption = layout
                .extensions
                .sequence_message(path.edge_index)
                .map(|message| message.text.as_str())
                .or_else(|| {
                    ir.edges
                        .get(path.edge_index)
                        .and_then(|edge| edge.label)
                        .and_then(|label| ir.labels.get(label.0))
                        .map(|label| label.text.as_str())
                })
                .unwrap_or("");
            let caption = edge_caption_text(
                caption,
                self.config
                    .max_label_chars
                    .max(1)
                    .saturating_mul(self.config.max_label_lines.max(1)),
            );
            if caption.trim().is_empty() && number.is_none() {
                continue;
            }
            if width < 3
                || height == 0
                || number
                    .as_ref()
                    .is_some_and(|number| number.len() > width - 2)
            {
                occluded += 1;
                continue;
            }
            let label_lines = sequence_message_lines(
                &caption,
                number.as_deref(),
                width - 2,
                self.config.max_label_lines.max(1),
            );
            let mut label = CellLabel::new(path.edge_index, false, label_lines);
            let route: Vec<_> = path
                .points
                .iter()
                .map(|point| {
                    (
                        point.x * scale_x + self.config.padding as f32,
                        point.y * scale_y + self.config.padding as f32,
                    )
                })
                .collect();
            // The outgoing horizontal leg anchors self-message captions, rather than the
            // vertical return leg. Layout's measured caption is preferred when available.
            let preferred = layout
                .extensions
                .sequence_message(path.edge_index)
                .map_or_else(
                    || {
                        (
                            f32::midpoint(route[0].0, route[1].0),
                            route[0].1 - label.lines.len() as f32 * 0.5,
                        )
                    },
                    |message| {
                        (
                            message.bounds.center().x * scale_x + self.config.padding as f32,
                            message.bounds.center().y * scale_y + self.config.padding as f32,
                        )
                    },
                );
            let own_route = self.painted_route_grid(
                ir,
                layout.edges.iter(),
                path,
                false,
                width,
                height,
                scale_x,
                scale_y,
            );
            let foreign_routes = self.painted_route_grid(
                ir,
                layout.edges.iter(),
                path,
                true,
                width,
                height,
                scale_x,
                scale_y,
            );
            let occupied: Vec<bool> = grid
                .iter()
                .enumerate()
                .flat_map(|(row, cells)| {
                    let blocked = &blocked;
                    let own_route = &own_route;
                    let foreign_routes = &foreign_routes;
                    cells.iter().enumerate().map(move |(col, &cell)| {
                        blocked[row * width + col]
                            || !blank_terminal_cell(foreign_routes[row][col])
                            || (!blank_terminal_cell(cell) && cell != own_route[row][col])
                    })
                })
                .collect();
            if let Some((x, y)) = fit_edge_label_cells(
                &occupied,
                &labels,
                preferred,
                &route,
                label.width,
                label.lines.len(),
                width,
                height,
                None,
            ) {
                label.x = x;
                label.y = y;
                clear_cell_label(grid, &label);
                labels.push(label);
            } else {
                occluded += 1;
            }
        }
        (labels, occluded)
    }

    /// Notes contain authored line breaks, not characters to stamp into a single grid row.
    /// Reserve their measured display columns, including blank rows and wide/combining text,
    /// and clear the note interior so lifelines do not run through the annotation.
    fn overlay_sequence_note_labels(
        &self,
        grid: &mut [Vec<char>],
        layout: &DiagramLayout,
        scale_x: f32,
        scale_y: f32,
    ) -> Vec<CellLabel> {
        let width = grid.first().map_or(0, Vec::len);
        let height = grid.len();
        let mut labels: Vec<CellLabel> = Vec::new();
        for note in &layout.extensions.sequence_notes {
            let (nx, ny, nw, nh) = self.bounds_to_cells(&note.bounds, scale_x, scale_y);
            let (x, y) = (nx + 1, ny + 1);
            let available_width = nw.saturating_sub(2).min(width.saturating_sub(x + 1));
            let available_height = nh.saturating_sub(2).min(height.saturating_sub(y + 1));
            if available_width == 0 || available_height == 0 {
                continue;
            }
            let text = edge_caption_text(
                &note.text,
                self.config
                    .max_label_chars
                    .max(1)
                    .saturating_mul(self.config.max_label_lines.max(1)),
            );
            let mut label = CellLabel::new(
                usize::MAX,
                false,
                wrap_cell_label(
                    &text,
                    available_width,
                    self.config.max_label_lines.max(1).min(available_height),
                ),
            );
            label.x = x;
            label.y = y;
            if labels.iter().any(|prior| {
                x < prior.x + prior.width
                    && prior.x < x + available_width
                    && y < prior.y + prior.lines.len()
                    && prior.y < y + available_height
            }) {
                continue;
            }
            for row in grid.iter_mut().skip(y).take(available_height) {
                row[x..x + available_width].fill(' ');
            }
            if label.width > 0 {
                // CellLabel centers unequal rows; pad each note row to keep the authored
                // left alignment while preserving the width of CJK and combining sequences.
                for line in &mut label.lines {
                    line.push_str(&" ".repeat(label.width - line.width()));
                }
                labels.push(label);
            }
        }
        labels
    }

    /// Fragment headings and alternative operands occupy their own timeline rows. Keeping
    /// them in the same display-cell overlay as messages prevents a later caption from erasing
    /// an `else`, `and`, or `option` condition. `rect` is a background, not a labeled operand.
    fn overlay_sequence_fragment_labels(
        &self,
        grid: &mut [Vec<char>],
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        (scale_x, scale_y): (f32, f32),
        blocked: &[bool],
        labels: &mut Vec<CellLabel>,
    ) {
        let width = grid.first().map_or(0, Vec::len);
        let height = grid.len();
        for (index, fragment) in layout.extensions.sequence_fragments.iter().enumerate() {
            let (fx, fy, fw, fh) = self.bounds_to_cells(&fragment.bounds, scale_x, scale_y);
            let x = fx.saturating_add(1);
            let available = fw.saturating_sub(3).min(width.saturating_sub(x + 1));
            if available == 0 || fh < 3 {
                continue;
            }
            let mut captions = Vec::new();
            if let Some(keyword) = sequence_fragment_keyword(fragment.kind) {
                let end = fragment.caption(None).map_or(fy + 2, |caption| {
                    let (_, row) = self.layout_point_to_cells(
                        0.0,
                        caption.bounds.y + caption.bounds.height,
                        scale_x,
                        scale_y,
                    );
                    row + self.config.padding + 1
                });
                captions.push((fy + 1, end, keyword, fragment.label.as_str()));
            }
            for (branch_index, (y, condition)) in sequence_fragment_branches(ir, layout, index)
                .into_iter()
                .enumerate()
            {
                let (_, row) = self.layout_point_to_cells(0.0, y, scale_x, scale_y);
                // The condition belongs immediately above its divider. In particular, an
                // empty trailing operand can quantize onto the frame's bottom border;
                // retain its caption in the final interior row instead of discarding it.
                let row = (row + self.config.padding)
                    .saturating_sub(1)
                    .clamp(fy + 1, fy + fh - 2);
                let top = fragment.caption(Some(branch_index)).map_or(row, |caption| {
                    let (_, top) =
                        self.layout_point_to_cells(0.0, caption.bounds.y, scale_x, scale_y);
                    (top + self.config.padding).clamp(fy + 1, row)
                });
                captions.push((
                    top,
                    row + 1,
                    sequence_alternative_keyword(fragment.kind),
                    condition,
                ));
            }
            for (row, end, keyword, condition) in captions {
                if row >= height || row < fy + 1 || row >= fy + fh - 1 {
                    continue;
                }
                let text = if condition.trim().is_empty() {
                    keyword.to_string()
                } else {
                    format!("{keyword} {condition}")
                };
                let text = edge_caption_text(
                    &text,
                    self.config
                        .max_label_chars
                        .max(1)
                        .saturating_mul(self.config.max_label_lines.max(1)),
                );
                let max_rows = end
                    .min(height)
                    .min(fy + fh - 1)
                    .saturating_sub(row)
                    .min(self.config.max_label_lines.max(1));
                if max_rows == 0 {
                    continue;
                }
                let mut label = CellLabel::new(
                    usize::MAX,
                    false,
                    wrap_cell_label(&text, available, max_rows),
                );
                label.x = x;
                label.y = row;
                let right = x + label.width + 1;
                let bottom = row + label.lines.len();
                if (row..bottom).any(|y| {
                    blocked[y * width + x..y * width + right]
                        .iter()
                        .any(|cell| *cell)
                }) || labels.iter().any(|prior| {
                    bottom > prior.y
                        && row < prior.y + prior.lines.len()
                        && x < prior.x + prior.width
                        && prior.x < right
                }) {
                    continue;
                }
                // Preserve the frame's side borders while clearing the operand's backing.
                for cells in grid.iter_mut().take(bottom).skip(row) {
                    cells[x..right].fill(' ');
                }
                for line in &mut label.lines {
                    line.push_str(&" ".repeat(label.width - line.width()));
                }
                labels.push(label);
            }
        }
    }

    /// A cell-only ER connector has no subpixel crow's foot. With captions disabled, put its
    /// two cardinality marks on the shaft: the bar or fork nearest the entity, and the minimum
    /// (bar or open circle) behind it. Keep each pair together, including on compressed routes.
    fn overlay_er_cell_symbols(
        &self,
        grid: &mut [Vec<char>],
        protected: &mut Vec<(usize, usize, usize, usize)>,
        ir: &MermaidDiagramIr,
        path: &LayoutEdgePath,
        (scale_x, scale_y): (f32, f32),
    ) {
        use fm_core::ErCardinality::{OneOrMore, ZeroOrMore, ZeroOrOne};

        let Some(notation) = ir
            .edges
            .get(path.edge_index)
            .and_then(fm_core::IrEdge::er_notation)
        else {
            return;
        };
        if path.bundled || edge_stroke(ir, path) == EdgeStroke::Hidden {
            return;
        }
        let route = painted_route(ir, path);
        let Some(mut points) = route
            .points
            .iter()
            .map(|p| self.line_point_to_cells(p, scale_x, scale_y))
            .collect::<Option<Vec<_>>>()
        else {
            return;
        };
        let (source, target) = fm_core::parse_er_cardinality_forms(notation);
        let width = grid.first().map_or(0, Vec::len);
        let height = grid.len();
        let ascii = self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii;
        let symbols = [(source, false), (target, true)].map(|(kind, reverse)| {
            let kind = kind?;
            if reverse {
                points.reverse();
            }
            let &anchor = points.first()?;
            if anchor.0 < 0
                || anchor.1 < 0
                || anchor.0 as usize >= width
                || anchor.1 as usize >= height
            {
                return None;
            }
            let &opposite = points.last()?;
            let mut cells = [(0, 0); 2];
            let mut count = 0;
            for leg in points.windows(2) {
                let (previous, next) = (leg[0], leg[1]);
                let line = RasterLine::signed(previous.0, previous.1, next.0, next.1);
                line.visit(width, height, |x, y| {
                    let p = (x as isize, y as isize);
                    if count < 2 && p != previous && p != opposite && p != anchor {
                        cells[count] = (x, y);
                        count += 1;
                    }
                });
                if count == 2 {
                    break;
                }
            }
            if count != 2 {
                return None;
            }
            let dx = cells[0].0 as isize - anchor.0;
            let dy = cells[0].1 as isize - anchor.1;
            if dx.abs().max(dy.abs()) != 1
                || cells[0]
                    .0
                    .abs_diff(cells[1].0)
                    .max(cells[0].1.abs_diff(cells[1].1))
                    != 1
            {
                return None;
            }
            let horizontal = dx.abs() >= dy.abs();
            let bar = if horizontal {
                self.edge_glyphs.line_v
            } else {
                self.edge_glyphs.line_h
            };
            // The braces are Mermaid's horizontal feet. A vertical chevron opens toward
            // the entity in exactly the same way.
            let outer = match kind {
                OneOrMore | ZeroOrMore if horizontal && dx > 0 => '}',
                OneOrMore | ZeroOrMore if horizontal => '{',
                OneOrMore | ZeroOrMore if dy > 0 => 'v',
                OneOrMore | ZeroOrMore => '^',
                _ => bar,
            };
            let inner = if matches!(kind, ZeroOrOne | ZeroOrMore) {
                if ascii { 'o' } else { '○' }
            } else {
                bar
            };
            Some([(cells[0], outer), (cells[1], inner)])
        });
        if let [Some(a), Some(b)] = symbols
            && a.iter()
                .any(|(cell, _)| b.iter().any(|(other, _)| cell == other))
        {
            return;
        }
        for pair in symbols.into_iter().flatten() {
            if pair.iter().any(|&((x, y), _)| {
                protected.iter().any(|&(left, top, right, bottom)| {
                    x >= left && x < right && y >= top && y < bottom
                })
            }) {
                continue;
            }
            for ((x, y), glyph) in pair {
                grid[y][x] = glyph;
                protected.push((x, y, x + 1, y + 1));
            }
        }
    }

    /// Place class multiplicities and ER cardinalities beside their own endpoints, even on a
    /// relationship with no caption. Both raster paths stage the same display-width-aware text.
    fn overlay_edge_cardinalities(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        protected: &mut Vec<(usize, usize, usize, usize)>,
        ir: &MermaidDiagramIr,
        path: &LayoutEdgePath,
        (scale_x, scale_y): (f32, f32),
    ) {
        if !self.config.show_labels || path.points.len() < 2 {
            return;
        }
        let Some(edge) = ir.edges.get(path.edge_index) else {
            return;
        };
        if edge.arrow == ArrowType::Invisible {
            return;
        }
        let er = edge.er_cardinality_labels();
        let last = path.points.len() - 1;
        for (caption, index, neighbor) in [
            (edge.source_cardinality().or_else(|| er.map(|p| p.0)), 0, 1),
            (
                edge.target_cardinality().or_else(|| er.map(|p| p.1)),
                last,
                last - 1,
            ),
        ] {
            let Some(caption) = caption.filter(|text| !text.is_empty()) else {
                continue;
            };
            let point = path.points[index];
            let toward = path.points[neighbor];
            let anchor = fm_layout::LayoutPoint {
                x: (toward.x - point.x).mul_add(0.25, point.x),
                y: (toward.y - point.y).mul_add(0.25, point.y),
            };
            let (bx, by) = self.point_to_cells(&anchor, scale_x, scale_y);
            let text = self.truncate_label(caption);
            let width = text.width();
            // Place the full run to the left of a vertical shaft if its right side is occupied.
            let left = -(width as isize);
            for (dx, dy) in [
                (1, 0),
                (left, 0),
                (2, 0),
                (left - 1, 0),
                (0, 1),
                (0, -1),
                (left + 1, 1),
                (left + 1, -1),
            ] {
                let (Some(x), Some(y)) = (bx.checked_add_signed(dx), by.checked_add_signed(dy))
                else {
                    continue;
                };
                let Some(row) = grid.get_mut(y) else {
                    continue;
                };
                if width > row.len().saturating_sub(x)
                    || protected.iter().any(|&(left, top, right, bottom)| {
                        y >= top && y < bottom && x < right && x.saturating_add(width) > left
                    })
                {
                    continue;
                }
                if stage_cell_label(row, labels, (x, y), &text, width, true) {
                    protected.push((
                        x.saturating_sub(1),
                        y,
                        (x + width + 1).min(row.len()),
                        y + 1,
                    ));
                    break;
                }
            }
        }
    }

    /// Use shared geometric placement with terminal-sized measurements, then validate the
    /// quantized painted cells. A pixel-space clearance smaller than one column is insufficient
    /// here: it can merge captions or erase a neighbouring connector after rasterization.
    #[allow(clippy::too_many_arguments)]
    fn overlay_graph_edge_labels(
        &self,
        grid: &mut [Vec<char>],
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        scale_x: f32,
        scale_y: f32,
        protected: &[(usize, usize, usize, usize)],
    ) -> (Vec<CellLabel>, usize) {
        let width = grid.first().map_or(0, Vec::len);
        let height = grid.len();
        if !self.config.show_labels
            || !fm_layout::edge_labels::uses_graph_edge_labels(ir.diagram_type)
        {
            return (Vec::new(), 0);
        }
        if width < 3 || height == 0 {
            let occluded = layout
                .edges
                .iter()
                .filter(|path| {
                    !path.bundled
                        && path.points.len() >= 2
                        && !is_invisible_edge(ir, path)
                        && ir
                            .graph_edge_caption(path.edge_index)
                            .is_some_and(|caption| {
                                caption.lines().any(|line| {
                                    line.chars()
                                        .any(|ch| !ch.is_control() && !ch.is_whitespace())
                                })
                            })
                })
                .count();
            return (Vec::new(), occluded);
        }
        let mut labels = Vec::new();
        let mut occluded = 0;
        let mut placer = fm_layout::edge_labels::EdgeLabelPlacer::new(ir, layout, 0.0);
        let mut node_cells = vec![false; width * height];
        let mut protect = |left: usize, top: usize, right: usize, bottom: usize| {
            for row in top.min(height)..bottom.min(height) {
                node_cells[row * width + left.min(width)..row * width + right.min(width)]
                    .fill(true);
            }
        };
        for node in &layout.nodes {
            if fm_layout::is_composite_state_node(ir, node)
                || ir
                    .nodes
                    .get(node.node_index)
                    .is_some_and(|node| node.hidden)
            {
                continue;
            }
            let (x, y, w, h) = self.bounds_to_cells(&node.bounds, scale_x, scale_y);
            protect(x, y, x.saturating_add(w + 1), y.saturating_add(h + 1));
        }
        for note in &layout.extensions.state_notes {
            let (x, y, w, h) = self.bounds_to_cells(&note.bounds, scale_x, scale_y);
            protect(x, y, x.saturating_add(w + 1), y.saturating_add(h + 1));
        }
        for &(left, top, right, bottom) in protected {
            protect(left, top, right, bottom);
        }

        let routes: Vec<_> = layout
            .edges
            .iter()
            .map(|path| painted_route(ir, path))
            .collect();
        for (path, painted) in layout.edges.iter().zip(&routes) {
            if path.bundled || path.points.len() < 2 || is_invisible_edge(ir, path) {
                continue;
            }
            let Some(caption) = ir.graph_edge_caption(path.edge_index) else {
                continue;
            };
            let text = if caption.technology.is_some() {
                std::borrow::Cow::Owned(caption.lines().collect::<Vec<_>>().join("\n"))
            } else {
                caption.label
            };
            // Preserve the configured total text budget, while fitting line lengths to the
            // available columns. The default 24-character soft wrap must not cut a 25-column
            // caption (or identifier) that fits intact in this terminal.
            let text = edge_caption_text(
                &text,
                self.config
                    .max_label_chars
                    .max(1)
                    .saturating_mul(self.config.max_label_lines.max(1)),
            );
            if text.trim().is_empty() {
                continue;
            }
            let route: Vec<_> = painted
                .points
                .iter()
                .map(|point| {
                    (
                        point.x * scale_x + self.config.padding as f32,
                        point.y * scale_y + self.config.padding as f32,
                    )
                })
                .collect();
            let own_route = self.painted_route_grid(
                ir,
                routes.iter().map(AsRef::as_ref),
                painted,
                false,
                width,
                height,
                scale_x,
                scale_y,
            );
            let foreign_routes = self.painted_route_grid(
                ir,
                routes.iter().map(AsRef::as_ref),
                painted,
                true,
                width,
                height,
                scale_x,
                scale_y,
            );
            let mut blocked_nodes = node_cells.clone();
            for node in layout
                .nodes
                .iter()
                .filter(|node| fm_layout::is_composite_state_node(ir, node))
            {
                let contains_endpoint = ir.clusters.iter().any(|cluster| {
                    fm_layout::composite_state_cluster(ir, &node.node_id) == Some(cluster.id)
                        && ir.edges.get(path.edge_index).is_some_and(|edge| {
                            [edge.from, edge.to].iter().any(|endpoint| {
                                ir.resolve_endpoint_node(*endpoint)
                                    .is_some_and(|id| cluster.members.contains(&id))
                            })
                        })
                });
                if !contains_endpoint {
                    let (x, y, w, h) = self.bounds_to_cells(&node.bounds, scale_x, scale_y);
                    for row in y..y.saturating_add(h + 1).min(height) {
                        for col in x..x.saturating_add(w + 1).min(width) {
                            blocked_nodes[row * width + col] = true;
                        }
                    }
                }
            }
            let occupied: Vec<bool> = grid
                .iter()
                .enumerate()
                .flat_map(|(row, cells)| {
                    let own_route = &own_route;
                    let foreign_routes = &foreign_routes;
                    let blocked_nodes = &blocked_nodes;
                    cells.iter().enumerate().map(move |(col, &cell)| {
                        blocked_nodes[row * width + col]
                            || !blank_terminal_cell(foreign_routes[row][col])
                            || (!blank_terminal_cell(cell) && cell != own_route[row][col])
                    })
                })
                .collect();

            let mut caption = CellLabel::new(
                path.edge_index,
                false,
                wrap_cell_label(&text, width - 2, self.config.max_label_lines.max(1)),
            );
            let preferred = placer.place(
                path,
                (caption.width + 2) as f32 / scale_x,
                caption.lines.len() as f32 / scale_y,
            );
            let preferred = (
                preferred.x * scale_x + self.config.padding as f32,
                preferred.y * scale_y + self.config.padding as f32,
            );
            if let Some((x, y)) = fit_edge_label_cells(
                &occupied,
                &labels,
                preferred,
                &route,
                caption.width,
                caption.lines.len(),
                width,
                height,
                Some(2.0),
            ) {
                caption.x = x;
                caption.y = y;
                placer.update_last_placement(Some(caption.layout_bounds(
                    scale_x,
                    scale_y,
                    self.config.padding,
                )));
                clear_cell_label(grid, &caption);
                labels.push(caption);
                continue;
            }

            // A finite grid can have enough area for the words but no sufficiently wide slot
            // beside their route. Pair that caption with a stable, compact route badge. Both
            // use the same fit checks, and neither is painted unless the complete pair fits.
            let badge_text = format!("[{}]", path.edge_index + 1);
            caption = CellLabel::new(
                path.edge_index,
                false,
                wrap_cell_label(
                    &format!("{badge_text} {text}"),
                    width - 2,
                    self.config.max_label_lines.max(1),
                ),
            );
            placer.update_last_placement(None);
            let preferred = placer.place(
                path,
                (caption.width + 2) as f32 / scale_x,
                caption.lines.len() as f32 / scale_y,
            );
            let preferred = (
                preferred.x * scale_x + self.config.padding as f32,
                preferred.y * scale_y + self.config.padding as f32,
            );
            let Some((x, y)) = fit_edge_label_cells(
                &occupied,
                &labels,
                preferred,
                &route,
                caption.width,
                caption.lines.len(),
                width,
                height,
                None,
            ) else {
                placer.update_last_placement(None);
                occluded += 1;
                continue;
            };
            caption.x = x;
            caption.y = y;
            labels.push(caption);
            let mut badge = CellLabel::new(path.edge_index, true, vec![badge_text]);
            let anchor = fm_layout::edge_label_position(painted);
            let anchor = (
                anchor.x * scale_x + self.config.padding as f32,
                anchor.y * scale_y + self.config.padding as f32,
            );
            let Some((x, y)) = fit_edge_label_cells(
                &occupied,
                &labels,
                anchor,
                &route,
                badge.width,
                1,
                width,
                height,
                Some(2.0),
            ) else {
                labels.pop();
                placer.update_last_placement(None);
                occluded += 1;
                continue;
            };
            badge.x = x;
            badge.y = y;
            let caption = labels.last().expect("paired caption was reserved");
            debug_assert!(
                caption.edge_index == badge.edge_index && !caption.is_callout && badge.is_callout
            );
            placer.update_last_placement(Some(caption.layout_bounds(
                scale_x,
                scale_y,
                self.config.padding,
            )));
            clear_cell_label(grid, caption);
            placer.place(path, (badge.width + 2) as f32 / scale_x, 1.0 / scale_y);
            placer.update_last_placement(Some(badge.layout_bounds(
                scale_x,
                scale_y,
                self.config.padding,
            )));
            clear_cell_label(grid, &badge);
            labels.push(badge);
        }
        (labels, occluded)
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    fn edge_label_route_grid(
        &self,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        own: &LayoutEdgePath,
        foreign: bool,
        width: usize,
        height: usize,
        scale_x: f32,
        scale_y: f32,
    ) -> Vec<Vec<char>> {
        let routes: Vec<_> = layout
            .edges
            .iter()
            .map(|path| painted_route(ir, path))
            .collect();
        self.painted_route_grid(
            ir,
            routes.iter().map(AsRef::as_ref),
            &painted_route(ir, own),
            foreign,
            width,
            height,
            scale_x,
            scale_y,
        )
    }

    /// Rasterize the connectors using the same cell/subcell geometry as the drawing pass.
    /// Collinear shared portions are usable by either edge; distinct crossings stay protected.
    #[allow(clippy::too_many_arguments)]
    fn painted_route_grid<'a>(
        &self,
        ir: &MermaidDiagramIr,
        routes: impl Iterator<Item = &'a LayoutEdgePath>,
        own: &LayoutEdgePath,
        foreign: bool,
        width: usize,
        height: usize,
        scale_x: f32,
        scale_y: f32,
    ) -> Vec<Vec<char>> {
        let cell_mode = self.config.tier == MermaidTier::Compact
            || self.config.render_mode == MermaidRenderMode::CellOnly;
        let (mult_x, mult_y) = self.config.subcell_multiplier();
        let mut canvas = Canvas::new(width, height, self.config.render_mode);
        let mut cells = CellBuffer::new(width, height);
        for path in routes {
            if path.bundled
                || is_invisible_edge(ir, path)
                || (path.edge_index == own.edge_index) == foreign
            {
                continue;
            }
            let stroke = edge_stroke(ir, path);
            if stroke == EdgeStroke::Hidden {
                continue;
            }
            let mut segments = Vec::new();
            for pair in path.points.windows(2) {
                if foreign {
                    fm_layout::edge_labels::append_foreign_route_obstacles(
                        own,
                        pair[0],
                        pair[1],
                        &mut segments,
                    );
                } else {
                    segments.push(fm_layout::edge_labels::EdgeLabelObstacle::Segment(
                        pair[0], pair[1],
                    ));
                }
            }
            let mut phase = EdgeDashPhase::default();
            for obstacle in segments {
                let fm_layout::edge_labels::EdgeLabelObstacle::Segment(from, to) = obstacle else {
                    continue;
                };
                if cell_mode {
                    let Some((x0, y0)) = self.line_point_to_cells(&from, scale_x, scale_y) else {
                        continue;
                    };
                    let Some((x1, y1)) = self.line_point_to_cells(&to, scale_x, scale_y) else {
                        continue;
                    };
                    self.draw_raster_line_cell(
                        &mut cells,
                        RasterLine::signed(x0, y0, x1, y1),
                        stroke,
                    );
                } else {
                    // A clipped foreign segment may start in the middle of its dash cycle.
                    // Protect its corridor through the gaps as well. On our own route only
                    // the actual painted cells may be cleared for a caption.
                    let stroke = if foreign {
                        stroke.with_dashes(false)
                    } else {
                        stroke
                    };
                    Self::draw_canvas_shaft(
                        &mut canvas,
                        stroke,
                        from,
                        to,
                        (scale_x * mult_x as f32, scale_y * mult_y as f32),
                        (self.config.padding * mult_x, self.config.padding * mult_y),
                        &mut phase,
                    );
                }
            }
        }
        if cell_mode {
            cells.cells.chunks(width).map(<[char]>::to_vec).collect()
        } else {
            canvas.render_char_grid()
        }
    }

    fn render_generic_diagram_title(&self, buffer: &mut CellBuffer, ir: &MermaidDiagramIr) {
        let Some(title) = generic_terminal_diagram_title(ir) else {
            return;
        };
        if buffer.width == 0 || buffer.height == 0 {
            return;
        }

        let title = fit_cell_text(&self.truncate_label(title), buffer.width);
        let start_x = buffer.width.saturating_sub(title.width()) / 2;
        buffer.set_label(start_x, 0, &title, buffer.width);
    }

    fn bounds_to_cells(
        &self,
        bounds: &fm_layout::LayoutRect,
        scale_x: f32,
        scale_y: f32,
    ) -> (usize, usize, usize, usize) {
        let (x, y) = self.layout_point_to_cells(bounds.x, bounds.y, scale_x, scale_y);
        let w = ((bounds.width * scale_x) as usize).max(3);
        let h = ((bounds.height * scale_y) as usize).max(2);

        (x + self.config.padding, y + self.config.padding, w, h)
    }

    fn point_to_cells(
        &self,
        point: &fm_layout::LayoutPoint,
        scale_x: f32,
        scale_y: f32,
    ) -> (usize, usize) {
        let (x, y) = self.layout_point_to_cells(point.x, point.y, scale_x, scale_y);

        (
            x.saturating_add(self.config.padding),
            y.saturating_add(self.config.padding),
        )
    }

    /// Keep signed offscreen geometry until raster clipping; clamping a negative endpoint to
    /// zero changes a diagonal's slope and can draw a visible edge that never crossed the grid.
    fn line_point_to_cells(
        &self,
        point: &fm_layout::LayoutPoint,
        scale_x: f32,
        scale_y: f32,
    ) -> Option<(isize, isize)> {
        let scaled = TermTransform::new(scale_x, scale_y)
            .map(|transform| transform.apply(point.x, point.y))
            .unwrap_or((point.x * scale_x, point.y * scale_y));
        Self::padded_raster_point(scaled, (self.config.padding, self.config.padding))
    }

    fn padded_raster_point(
        (x, y): (f32, f32),
        (padding_x, padding_y): (usize, usize),
    ) -> Option<(isize, isize)> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let padding_x = padding_x.min(isize::MAX as usize) as isize;
        let padding_y = padding_y.min(isize::MAX as usize) as isize;
        Some((
            (x as isize).saturating_add(padding_x),
            (y as isize).saturating_add(padding_y),
        ))
    }

    /// Convert one layout-space point into terminal cell space through the CGA-backed transform.
    ///
    /// The direct arithmetic fallback preserves the established degenerate-scale behavior. Normal
    /// rendering obtains positive finite scales from `fit_cell_dimensions`, so it takes the rotor
    /// path; keeping the fallback makes this low-level conversion total for direct unit callers.
    fn layout_point_to_cells(&self, x: f32, y: f32, scale_x: f32, scale_y: f32) -> (usize, usize) {
        let (x, y) = TermTransform::new(scale_x, scale_y)
            .map(|transform| transform.apply(x, y))
            .unwrap_or((x * scale_x, y * scale_y));
        (x as usize, y as usize)
    }

    fn truncate_label(&self, text: &str) -> String {
        if !self.config.show_labels {
            return String::new();
        }
        let max_chars = self.config.max_label_chars.max(1);
        let max_lines = self.config.max_label_lines.max(1);
        let bytes = text.as_bytes();
        let mut previous_space = false;
        let unchanged_short_ascii = bytes.len() <= max_chars
            && bytes.first() != Some(&b' ')
            && bytes.iter().copied().all(|byte| {
                let is_space = byte == b' ';
                let valid = byte.is_ascii_graphic() || (is_space && !previous_space);
                previous_space = is_space;
                valid
            })
            && !previous_space;
        if unchanged_short_ascii {
            return text.to_owned();
        }

        let sanitized: String = text
            .chars()
            .map(|ch| match ch {
                '\n' => '\n',
                '\r' | '\t' => ' ',
                other if other.is_control() => ' ',
                other => other,
            })
            .collect();

        let mut lines: Vec<String> = Vec::new();
        let mut source_lines: Vec<&str> = sanitized.lines().collect();
        if source_lines.is_empty() {
            source_lines.push(sanitized.as_str());
        }

        for line in source_lines {
            if lines.len() >= max_lines {
                break;
            }
            // Word-wrap long lines at word boundaries.
            let wrapped = wrap_text(line, max_chars);
            for wrapped_line in wrapped {
                if lines.len() >= max_lines {
                    // Truncate the last line with ellipsis if there's more content.
                    if let Some(last) = lines.last_mut()
                        && last.width() >= max_chars
                    {
                        *last = ellipsize_cell_text(last, max_chars);
                    }
                    break;
                }
                lines.push(wrapped_line);
            }
        }

        lines.join("\n")
    }

    const fn is_selected_node(&self, node_index: usize) -> bool {
        self.config.show_selection
            && matches!(self.config.selected_node, Some(idx) if idx == node_index)
    }

    fn is_highlighted_node(&self, ir: &MermaidDiagramIr, node_index: usize) -> bool {
        if let Some(nodes) = &self.highlighted_nodes {
            return nodes.binary_search(&node_index).is_ok();
        }
        let Some(selected) = self
            .config
            .selected_node
            .filter(|_| self.config.show_selection)
        else {
            return false;
        };
        if selected == node_index {
            return false;
        }
        crate::config::visible_connections(ir)
            .any(|(u, v)| (u == selected && v == node_index) || (v == selected && u == node_index))
    }

    fn linked_nodes(ir: &MermaidDiagramIr) -> impl Iterator<Item = &fm_core::IrNode> {
        ir.nodes
            .iter()
            .filter(|node| !node.hidden && (node.href().is_some() || !node.menu_links.is_empty()))
    }

    fn footnote_index(ir: &MermaidDiagramIr, target_node_id: &str) -> Option<usize> {
        Self::linked_nodes(ir)
            .position(|node| node.id == target_node_id)
            .map(|position| position + 1)
    }

    fn node_display_label(
        &self,
        ir: &MermaidDiagramIr,
        ir_node: Option<&fm_core::IrNode>,
        fallback_id: &str,
    ) -> Option<String> {
        let node = ir_node?;
        // A pure mark (state `[*]`, a fork bar, a Wardley dot) carries a generated id that the
        // shared rule says is never displayed; falling back to it printed `__state_start`.
        if is_layout_only_node(node) || ir.is_textless_ornament_node(node) {
            return None;
        }

        let text = node
            .label
            .and_then(|lid| ir.labels.get(lid.0))
            .map(|label| self.truncate_label(&label.text))
            .unwrap_or_else(|| self.truncate_label(fallback_id));

        Some(self.decorate_node_label(ir, node, text))
    }

    fn decorate_node_label(
        &self,
        ir: &MermaidDiagramIr,
        node: &fm_core::IrNode,
        mut text: String,
    ) -> String {
        // The parser removes leading emoji and explicit icon directives from the label. Keep
        // that authored identity on the text surface too: named vector icons have a readable
        // token, while Unicode icons keep their complete grapheme (including joiners/modifiers).
        // Final cell fitting still owns the width budget, just as it does for link markers.
        if let Some(icon) = node.icon().map(str::trim).filter(|icon| !icon.is_empty()) {
            let icon = icon
                .split_whitespace()
                .map(|part| {
                    part.chars()
                        .filter(|ch| !ch.is_control())
                        .collect::<String>()
                })
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            let icon = if icon.is_empty() {
                String::new()
            } else if icon.is_ascii() {
                format!("[{}]", fm_layout::shapes::normalize_icon_token(&icon))
            } else if matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii) {
                String::from("[icon]")
            } else {
                icon
            };
            if !icon.is_empty() {
                text = if text.is_empty() {
                    icon
                } else {
                    format!("{icon} {text}")
                };
            }
        }

        if matches!(self.config.link_mode, fm_core::MermaidLinkMode::Footnote)
            && let Some(idx) = Self::footnote_index(ir, &node.id)
        {
            text.push_str(&format!(" [{idx}]"));
        }

        if self.config.show_selection
            && let Some(node_idx) = ir
                .nodes
                .iter()
                .position(|candidate| std::ptr::eq(candidate, node))
        {
            if self.is_selected_node(node_idx) {
                let prefix = if matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii) {
                    "> "
                } else {
                    "▶ "
                };
                text = format!("{prefix}{text}");
            } else if self.is_highlighted_node(ir, node_idx) {
                let prefix = if matches!(self.config.glyph_mode, fm_core::MermaidGlyphMode::Ascii) {
                    "* "
                } else {
                    "• "
                };
                text = format!("{prefix}{text}");
            }
        }

        text
    }

    /// A clipped name must retain its link marker so readers can still find the right URL.
    fn fit_node_label_line(
        &self,
        ir: &MermaidDiagramIr,
        node: Option<&fm_core::IrNode>,
        text: &str,
        width: usize,
    ) -> String {
        if matches!(self.config.link_mode, fm_core::MermaidLinkMode::Footnote)
            && let Some(node) = node
            && let Some(index) = Self::footnote_index(ir, &node.id)
        {
            let suffix = format!(" [{index}]");
            if let Some(name) = text.strip_suffix(&suffix) {
                if suffix.len() <= width {
                    let mut fitted = fit_cell_text(name, width - suffix.len());
                    fitted.push_str(&suffix);
                    return fitted;
                }
                // Never abbreviate a footnote number into a different index.
                return if suffix.trim_start().len() <= width {
                    suffix.trim_start().to_owned()
                } else {
                    String::new()
                };
            }
        }
        fit_cell_text(text, width)
    }

    fn use_cell_compartments(
        &self,
        node: Option<&fm_core::IrNode>,
        width: usize,
        height: usize,
    ) -> bool {
        self.config.show_labels
            && self.config.tier != MermaidTier::Compact
            && matches!(
                self.config.fidelity,
                fm_core::MermaidFidelity::Normal | fm_core::MermaidFidelity::Rich
            )
            && width >= 3
            && node.is_some_and(|node| {
                if node.hidden {
                    return false;
                }
                // A stereotype must not consume the only row available for the node's name.
                let header_rows = 1 + usize::from(
                    node.class_meta
                        .as_deref()
                        .is_some_and(|meta| meta.stereotype.is_some()),
                );
                height >= header_rows + 2
                    && (node
                        .class_meta
                        .as_deref()
                        .is_some_and(fm_core::IrClassNodeMeta::has_compartments)
                        || !node.members.is_empty()
                        || node.requirement_meta.is_some()
                        || node.c4_meta.is_some())
            })
    }

    /// Shared typed-node content; each surface supplies its own already-resolved cell bounds.
    fn overlay_node_compartments(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        (x, y, w, h): (usize, usize, usize, usize),
        ir: &MermaidDiagramIr,
        node: &fm_core::IrNode,
        grid_width: usize,
    ) -> bool {
        if !self.config.show_labels || node.hidden {
            return false;
        }
        if let Some(meta) = node.class_meta.as_deref()
            && meta.has_compartments()
        {
            self.overlay_class_compartments(grid, labels, x, y, w, h, ir, node, meta, grid_width);
        } else if !node.members.is_empty() {
            self.overlay_er_compartments(grid, labels, x, y, w, h, ir, node, grid_width);
        } else if let Some(meta) = node.requirement_meta.as_deref() {
            self.overlay_requirement_rows(grid, labels, x, y, w, h, ir, node, meta, grid_width);
        } else if let Some(meta) = node.c4_meta.as_deref() {
            self.overlay_c4_rows(grid, labels, x, y, w, h, ir, node, meta, grid_width);
        } else {
            return false;
        }
        true
    }

    fn compartment_header_label(
        &self,
        ir: &MermaidDiagramIr,
        node: &fm_core::IrNode,
        name: &str,
        width: usize,
    ) -> String {
        let text = self.decorate_node_label(ir, node, self.truncate_label(name));
        self.fit_node_label_line(ir, Some(node), &text, width)
    }

    /// Draw a C4 node as a name header, a divider, then its type, technology and description
    /// (bd-039t).
    ///
    /// Decorations match fm-render-svg — `<<Person>>` and `[technology]` — so the two renderers say
    /// the same thing about the same element.
    #[allow(clippy::too_many_arguments)]
    fn overlay_c4_rows(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        ir: &MermaidDiagramIr,
        node: &fm_core::IrNode,
        meta: &fm_core::IrC4NodeMeta,
        grid_width: usize,
    ) {
        let inner_w = w.saturating_sub(2);
        let glyphs = &self.box_glyphs;

        let mut write_text =
            |grid: &mut [Vec<char>], row: usize, col: usize, text: &str, max_w: usize| {
                if let Some(cells) = grid.get_mut(row) {
                    stage_cell_label(
                        cells,
                        labels,
                        (col, row),
                        text,
                        max_w.min(grid_width.saturating_sub(col)),
                        false,
                    );
                }
            };

        let draw_separator = |grid: &mut [Vec<char>], row: usize| {
            if row >= grid.len() {
                return;
            }
            if x < grid_width && x < grid[row].len() {
                grid[row][x] = glyphs.t_right;
            }
            for dx in 1..w.saturating_sub(1) {
                let c = x + dx;
                if c < grid_width && c < grid[row].len() {
                    grid[row][c] = glyphs.horizontal;
                }
            }
            let right = x + w.saturating_sub(1);
            if right < grid_width && right < grid[row].len() {
                grid[row][right] = glyphs.t_left;
            }
        };

        let mut row = y + 1;
        let max_content_row = if h >= 2 { y + h - 1 } else { y + h };

        let name = node
            .label
            .and_then(|lid| ir.labels.get(lid.0))
            .map(|l| l.text.as_str())
            .unwrap_or(&node.id);
        let name_text = self.compartment_header_label(ir, node, name, inner_w);
        let name_x = x + 1 + inner_w.saturating_sub(name_text.width()) / 2;
        if row < max_content_row {
            write_text(grid, row, name_x, &name_text, inner_w);
            row += 1;
        }
        if row < max_content_row {
            draw_separator(grid, row);
            row += 1;
        }

        let mut rows: Vec<String> = Vec::with_capacity(3);
        if !meta.element_type.is_empty() {
            rows.push(format!("<<{}>>", meta.element_type));
        }
        if let Some(technology) = meta.technology.as_deref().filter(|t| !t.is_empty()) {
            rows.push(format!("[{technology}]"));
        }
        if let Some(description) = meta.description.as_deref().filter(|d| !d.is_empty()) {
            rows.push(description.to_string());
        }
        for text in rows {
            if row >= max_content_row {
                // Out of box: stop rather than spill rows into whatever is laid out below.
                break;
            }
            write_text(grid, row, x + 1, &self.truncate_label(&text), inner_w);
            row += 1;
        }
    }

    /// Draw a requirement node as a name header, a divider and one row per declared field (bd-039t).
    ///
    /// Mirrors `overlay_er_compartments`; the field set matches the rows fm-render-svg draws, so the
    /// two renderers say the same thing about the same requirement.
    #[allow(clippy::too_many_arguments)]
    fn overlay_requirement_rows(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        ir: &MermaidDiagramIr,
        node: &fm_core::IrNode,
        meta: &fm_core::IrRequirementNodeMeta,
        grid_width: usize,
    ) {
        let inner_w = w.saturating_sub(2);
        let glyphs = &self.box_glyphs;

        let mut write_text =
            |grid: &mut [Vec<char>], row: usize, col: usize, text: &str, max_w: usize| {
                if let Some(cells) = grid.get_mut(row) {
                    stage_cell_label(
                        cells,
                        labels,
                        (col, row),
                        text,
                        max_w.min(grid_width.saturating_sub(col)),
                        false,
                    );
                }
            };

        let draw_separator = |grid: &mut [Vec<char>], row: usize| {
            if row >= grid.len() {
                return;
            }
            if x < grid_width && x < grid[row].len() {
                grid[row][x] = glyphs.t_right;
            }
            for dx in 1..w.saturating_sub(1) {
                let c = x + dx;
                if c < grid_width && c < grid[row].len() {
                    grid[row][c] = glyphs.horizontal;
                }
            }
            let right = x + w.saturating_sub(1);
            if right < grid_width && right < grid[row].len() {
                grid[row][right] = glyphs.t_left;
            }
        };

        let mut row = y + 1;
        let max_content_row = if h >= 2 { y + h - 1 } else { y + h };

        let name = node
            .label
            .and_then(|lid| ir.labels.get(lid.0))
            .map(|l| l.text.as_str())
            .unwrap_or(&node.id);
        let name_text = self.compartment_header_label(ir, node, name, inner_w);
        let name_x = x + 1 + inner_w.saturating_sub(name_text.width()) / 2;
        if row < max_content_row {
            write_text(grid, row, name_x, &name_text, inner_w);
            row += 1;
        }
        if row < max_content_row {
            draw_separator(grid, row);
            row += 1;
        }

        // Field order matches the SVG's row order so the two renderers read alike. `type`/`doc` are
        // an ELEMENT's fields and join the same table for the same reason (bd-qdmn); the SVG orders
        // them ID, Text, Type, Doc, then Risk/Verify, so the risk and verify rows stay last here to
        // preserve that reading order rather than merely to append.
        let fields: [(&str, Option<&str>); 6] = [
            ("id: ", meta.req_id.as_deref()),
            ("text: ", meta.text.as_deref()),
            ("type: ", meta.element_type.as_deref()),
            ("doc: ", meta.doc_ref.as_deref()),
            ("risk: ", meta.risk.as_deref()),
            ("verify: ", meta.verify_method.as_deref()),
        ];
        for (prefix, value) in fields {
            let Some(value) = value.filter(|v| !v.is_empty()) else {
                continue;
            };
            if row >= max_content_row {
                // Out of box: stop rather than spill rows into whatever is laid out below.
                break;
            }
            let mut text = String::with_capacity(prefix.len() + value.len());
            text.push_str(prefix);
            text.push_str(value);
            write_text(grid, row, x + 1, &self.truncate_label(&text), inner_w);
            row += 1;
        }
    }

    /// Draw an ER entity as a name header, a divider and one row per attribute (bd-ekx2).
    ///
    /// The row text mirrors fm-render-svg EXACTLY — `{key_prefix}{data_type} {name}`, plus the
    /// comment when present — so the two renderers say the same thing about the same entity. It is
    /// also the concatenation `er_attribute_row_width` measures in layout, which is why the box
    /// already has room for it.
    #[allow(clippy::too_many_arguments)]
    fn overlay_er_compartments(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        ir: &MermaidDiagramIr,
        node: &fm_core::IrNode,
        grid_width: usize,
    ) {
        let inner_w = w.saturating_sub(2);
        let glyphs = &self.box_glyphs;

        let mut write_text =
            |grid: &mut [Vec<char>], row: usize, col: usize, text: &str, max_w: usize| {
                if let Some(cells) = grid.get_mut(row) {
                    stage_cell_label(
                        cells,
                        labels,
                        (col, row),
                        text,
                        max_w.min(grid_width.saturating_sub(col)),
                        false,
                    );
                }
            };

        let draw_separator = |grid: &mut [Vec<char>], row: usize| {
            if row >= grid.len() {
                return;
            }
            if x < grid_width && x < grid[row].len() {
                grid[row][x] = glyphs.t_right;
            }
            for dx in 1..w.saturating_sub(1) {
                let c = x + dx;
                if c < grid_width && c < grid[row].len() {
                    grid[row][c] = glyphs.horizontal;
                }
            }
            let right = x + w.saturating_sub(1);
            if right < grid_width && right < grid[row].len() {
                grid[row][right] = glyphs.t_left;
            }
        };

        let mut row = y + 1;
        // Content must stay above the bottom border row, exactly as the class overlay does: a box
        // too short for even the header draws nothing rather than writing over its own border.
        let max_content_row = if h >= 2 { y + h - 1 } else { y + h };

        let entity_name = node
            .label
            .and_then(|lid| ir.labels.get(lid.0))
            .map(|l| l.text.as_str())
            .unwrap_or(&node.id);
        let name_text = self.compartment_header_label(ir, node, entity_name, inner_w);
        let name_x = x + 1 + inner_w.saturating_sub(name_text.width()) / 2;
        if row < max_content_row {
            write_text(grid, row, name_x, &name_text, inner_w);
            row += 1;
        }

        if row < max_content_row {
            draw_separator(grid, row);
            row += 1;
        }

        // Align ER cells by terminal display columns when they fit, fused otherwise (bd-jbrzc).
        // `fm_core::er_cell_columns` measures proportional-font pixels for SVG/canvas; those
        // offsets cannot be reused in a terminal. A wide grapheme occupies two columns here and a
        // combining mark occupies none. Scaling the pixel-sized box may leave less room than the
        // terminal columns need, so retain the fused-row fallback for constrained viewports.
        let (offsets, columns_width) = Self::er_character_columns(&node.members);
        let columns_fit = columns_width <= inner_w;

        for attr in &node.members {
            if row >= max_content_row {
                // Out of box: stop rather than spill rows into whatever is laid out below.
                break;
            }
            if columns_fit {
                let key = attr.key_cell();
                let cells: [&str; 4] = [
                    attr.data_type.as_str(),
                    attr.name.as_str(),
                    key.as_ref(),
                    attr.comment.as_deref().unwrap_or(""),
                ];
                for (index, cell) in cells.iter().enumerate() {
                    if cell.is_empty() {
                        continue;
                    }
                    write_text(
                        grid,
                        row,
                        x + 1 + offsets[index],
                        cell,
                        inner_w.saturating_sub(offsets[index]),
                    );
                }
            } else {
                // Shared composition — see `IrEntityAttribute::display_row`.
                let text = attr.display_row();
                write_text(grid, row, x + 1, &self.truncate_label(&text), inner_w);
            }
            row += 1;
        }
    }

    /// Display-column offsets for an ER entity's attributes, and the total width they need.
    /// These terminal measurements are independent of the proportional-font pixel columns used
    /// by layout, SVG and canvas. Empty columns contribute neither width nor a gutter.
    pub(crate) fn er_character_columns(
        members: &[fm_core::IrEntityAttribute],
    ) -> ([usize; 4], usize) {
        let mut widths = [0_usize; 4];
        for attr in members {
            let key = attr.key_cell();
            let cells: [&str; 4] = [
                attr.data_type.as_str(),
                attr.name.as_str(),
                key.as_ref(),
                attr.comment.as_deref().unwrap_or(""),
            ];
            for (index, cell) in cells.iter().enumerate() {
                widths[index] = widths[index].max(cell.width());
            }
        }
        let mut offsets = [0_usize; 4];
        let mut cursor = 0_usize;
        for index in 0..4 {
            offsets[index] = cursor;
            if widths[index] > 0 {
                cursor += widths[index] + 1;
            }
        }
        // `cursor` overshoots by one trailing gutter, which no cell occupies.
        (offsets, cursor.saturating_sub(1))
    }

    #[allow(clippy::too_many_arguments)]
    fn overlay_class_compartments(
        &self,
        grid: &mut [Vec<char>],
        labels: &mut Vec<CellLabel>,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        ir: &MermaidDiagramIr,
        node: &fm_core::IrNode,
        meta: &fm_core::IrClassNodeMeta,
        grid_width: usize,
    ) {
        let inner_w = w.saturating_sub(2); // Width inside borders
        let glyphs = &self.box_glyphs;

        // Stage text separately from geometry so a grapheme cannot shift the right border.
        let mut write_text =
            |grid: &mut [Vec<char>], row: usize, col: usize, text: &str, max_w: usize| {
                if let Some(cells) = grid.get_mut(row) {
                    stage_cell_label(
                        cells,
                        labels,
                        (col, row),
                        text,
                        max_w.min(grid_width.saturating_sub(col)),
                        false,
                    );
                }
            };

        // Helper to draw a horizontal separator.
        let draw_separator = |grid: &mut [Vec<char>], row: usize| {
            if row >= grid.len() {
                return;
            }
            if x < grid_width && x < grid[row].len() {
                grid[row][x] = glyphs.t_right;
            }
            for dx in 1..w.saturating_sub(1) {
                let c = x + dx;
                if c < grid_width && c < grid[row].len() {
                    grid[row][c] = glyphs.horizontal;
                }
            }
            let right = x + w.saturating_sub(1);
            if right < grid_width && right < grid[row].len() {
                grid[row][right] = glyphs.t_left;
            }
        };

        let mut row = y + 1; // Start inside the top border.
        // Content must stay above the bottom border row.
        let max_content_row = if h >= 2 { y + h - 1 } else { y + h };

        // STEREOTYPE, above the name and centred, exactly where fm-render-svg puts it (bd-039t).
        //
        // Measured SVG vs terminal: `<<interface>> Alpha` drew the stereotype in the SVG and not in
        // the terminal. Unlike the ER, requirement and C4 cases in this bead — each of which needed
        // a whole new overlay — this one is a gap INSIDE an overlay that already existed: the class
        // compartments drew name, attributes and methods and simply skipped `meta.stereotype`.
        //
        // The variant-to-text mapping mirrors `write_class_stereotype_into` in fm-render-svg,
        // including that `Enum` renders as `<<enumeration>>` and a `Custom` stereotype is written
        // verbatim (the author already supplied its own brackets).
        if let Some(stereotype) = &meta.stereotype
            && row < max_content_row
        {
            let stereo_text = stereotype.label();
            let stereo = fit_cell_text(&self.truncate_label(&stereo_text), inner_w);
            let stereo_x = x + 1 + inner_w.saturating_sub(stereo.width()) / 2;
            write_text(grid, row, stereo_x, &stereo, inner_w);
            row += 1;
        }

        // Header: class name (centered).
        let class_name = node
            .label
            .and_then(|lid| ir.labels.get(lid.0))
            .map(|l| l.text.as_str())
            .unwrap_or(&node.id);
        let display_name = meta.display_header(class_name);
        let name_text = self.compartment_header_label(ir, node, &display_name, inner_w);
        let name_x = x + 1 + inner_w.saturating_sub(name_text.width()) / 2;
        if row < max_content_row {
            write_text(grid, row, name_x, &name_text, inner_w);
            row += 1;
        }

        // Separator after header.
        if row < max_content_row {
            draw_separator(grid, row);
            row += 1;
        }

        // Attributes compartment.
        for attr in &meta.attributes {
            if row >= max_content_row {
                break;
            }
            let vis = visibility_symbol(attr.visibility);
            let text = format!(
                "{vis}{}",
                fm_core::class_member_display_name(&attr.name, false)
            );
            write_text(grid, row, x + 1, &text, inner_w);
            row += 1;
        }

        // Separator before methods (only if we have both attributes and methods).
        if !meta.attributes.is_empty() && !meta.methods.is_empty() && row < max_content_row {
            draw_separator(grid, row);
            row += 1;
        }

        // Methods compartment.
        for method in &meta.methods {
            if row >= max_content_row {
                break;
            }
            let vis = visibility_symbol(method.visibility);
            // ⚠️ THIS BACKEND DELIBERATELY KEEPS THE LITERAL CHARACTER (bd-r2gll), and it is the one
            // arm of the five that does. Everywhere else the classifier became a STYLE, matching
            // mermaid: `text-decoration:underline` for static, `font-style:italic` for abstract,
            // with no `$`/`*` in the drawn text.
            //
            // A terminal grid cannot express either. `TermRenderResult.output` is a plain `String`
            // of cells with no ANSI in it anywhere in this renderer, so calling
            // `class_member_classifier_css` here would mean discarding its answer and drawing
            // nothing — silently losing the static/abstract distinction rather than rendering it
            // differently. Keeping the marker preserves the information in the only channel this
            // backend has. mermaid has no terminal target, so nothing is diverging FROM anything.
            //
            // This is why the row text is built here rather than shared: the string genuinely
            // differs between backends, and `fm_layout::class_member_row_width` measures the
            // classifier-free form the SVG and canvas draw.
            let suffix = if method.is_abstract {
                "*"
            } else if method.is_static {
                "$"
            } else {
                ""
            };
            // ` : `, matching the SVG and canvas backends and the width the layout computed
            // for this row (bd-ci658).
            let ret = method
                .return_type
                .as_deref()
                .map(|t| format!(" : {}", fm_core::parse_generic_types(t)))
                .unwrap_or_default();
            let text = format!(
                "{vis}{}{suffix}{ret}",
                fm_core::class_member_display_name(&method.name, true)
            );
            write_text(grid, row, x + 1, &text, inner_w);
            row += 1;
        }
    }
}

/// Map ClassVisibility to its UML symbol.
fn visibility_symbol(vis: fm_core::ClassVisibility) -> &'static str {
    match vis {
        fm_core::ClassVisibility::Unmarked => "",
        fm_core::ClassVisibility::Public => "+",
        fm_core::ClassVisibility::Private => "-",
        fm_core::ClassVisibility::Protected => "#",
        fm_core::ClassVisibility::Package => "~",
    }
}

/// Wrap text at word boundaries to fit within `max_width` display columns per line.
///
/// Uses greedy word-fit: words are placed on the current line until the next
/// word would exceed the width. A single word wider than the target is placed
/// on its own line and truncated with ellipsis.
fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }

    let max_width = max_width.max(1);
    let mut lines: Vec<String> = Vec::new();
    let mut current_line = String::new();

    for word in text.split_whitespace() {
        let word_len = word.width();

        if current_line.is_empty() {
            // First word on line — always place it, truncate if needed.
            if word_len <= max_width {
                current_line.push_str(word);
            } else {
                current_line = fit_cell_text(word, max_width);
            }
        } else {
            let current_len = current_line.width();
            // Check if word fits on current line (+ 1 for space).
            if current_len + 1 + word_len <= max_width {
                current_line.push(' ');
                current_line.push_str(word);
            } else {
                // Word doesn't fit — push current line and start new one.
                lines.push(current_line);
                if word_len <= max_width {
                    current_line = word.to_string();
                } else {
                    current_line = fit_cell_text(word, max_width);
                }
            }
        }
    }

    if !current_line.is_empty() {
        lines.push(current_line);
    }

    if lines.is_empty() {
        lines.push(String::new());
    }

    lines
}

/// Simple character cell buffer for cell-mode rendering.
struct CellBuffer {
    cells: Vec<char>,
    styles: Vec<TermCellStyle>,
    current_style: TermCellStyle,
    labels: Vec<CellLabel>,
    width: usize,
    height: usize,
}

impl CellBuffer {
    fn new(width: usize, height: usize) -> Self {
        let len = width * height;
        Self {
            cells: vec![' '; len],
            styles: vec![TermCellStyle::default(); len],
            current_style: TermCellStyle::default(),
            labels: Vec::new(),
            width,
            height,
        }
    }

    fn set(&mut self, x: usize, y: usize, ch: char) {
        if x < self.width && y < self.height {
            let idx = y * self.width + x;
            self.cells[idx] = ch;
            self.styles[idx] = self.current_style;
        }
    }

    fn fill_style_rect(&mut self, x: usize, y: usize, w: usize, h: usize, style: TermCellStyle) {
        let x1 = x.saturating_add(w).min(self.width);
        let y1 = y.saturating_add(h).min(self.height);
        for row in y.min(self.height)..y1 {
            let base = row * self.width;
            for col in x.min(self.width)..x1 {
                self.styles[base + col] = style;
            }
        }
    }

    fn set_string(&mut self, x: usize, y: usize, s: &str) {
        for (i, ch) in s.chars().enumerate() {
            self.set(x + i, y, ch);
        }
    }

    /// Keep text separate from single-column geometry until the final serialization pass.
    fn set_label(&mut self, x: usize, y: usize, text: &str, width: usize) {
        self.set_label_styled(x, y, text, width, TermCellStyle::default());
    }

    fn set_label_styled(
        &mut self,
        x: usize,
        y: usize,
        text: &str,
        width: usize,
        style: TermCellStyle,
    ) {
        if y >= self.height {
            return;
        }
        let row = &mut self.cells[y * self.width..(y + 1) * self.width];
        stage_cell_label_styled(row, &mut self.labels, (x, y), text, width, false, style);
    }

    fn to_output_string(&self) -> String {
        if !self.labels.is_empty() {
            let grid: Vec<_> = self
                .cells
                .chunks(self.width)
                .map(<[char]>::to_vec)
                .collect();
            return serialize_cell_labels(&grid, &self.labels, true);
        }
        let mut output = String::with_capacity(
            self.cells
                .len()
                .saturating_add(self.height.saturating_sub(1)),
        );
        for y in 0..self.height {
            if y > 0 {
                output.push('\n');
            }
            let start = y * self.width;
            let row = &self.cells[start..start + self.width];
            let retained_len = row
                .iter()
                .rposition(|ch| !ch.is_whitespace())
                .map_or(0, |index| index + 1);
            output.extend(row[..retained_len].iter().copied());
        }
        output
    }
}

impl std::fmt::Display for CellBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if !self.labels.is_empty() {
            return f.write_str(&self.to_output_string());
        }
        for y in 0..self.height {
            if y > 0 {
                writeln!(f)?;
            }
            let start = y * self.width;
            let end = start + self.width;
            let line: String = self.cells[start..end].iter().collect();
            write!(f, "{}", line.trim_end())?;
        }
        Ok(())
    }
}

/// Render an IR diagram to terminal output with default configuration.
#[must_use]
pub fn render_diagram(ir: &MermaidDiagramIr) -> TermRenderResult {
    render_diagram_with_config(ir, &TermRenderConfig::default(), 80, 24)
}

/// Render an IR diagram to terminal output with custom configuration.
#[must_use]
pub fn render_diagram_with_config(
    ir: &MermaidDiagramIr,
    config: &TermRenderConfig,
    cols: usize,
    rows: usize,
) -> TermRenderResult {
    TermRenderer::for_diagram(ir, config, cols, rows).render(ir)
}

/// Render an IR diagram to terminal output using a pre-computed layout.
#[must_use]
pub fn render_diagram_with_layout_and_config(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    config: &TermRenderConfig,
    cols: usize,
    rows: usize,
) -> TermRenderResult {
    TermRenderer::for_diagram(ir, config, cols, rows).render_layout(ir, layout)
}

pub(super) fn is_layout_only_node(node: &fm_core::IrNode) -> bool {
    node.hidden
        || node.id.starts_with("__space_")
        || node
            .classes
            .iter()
            .any(|class_name| class_name.eq_ignore_ascii_case("block-beta-space"))
}

/// Render a treemap value for a terminal caption: no trailing zeros on a whole number.
///
/// Deliberately the same rule the SVG renderer applies, so the two surfaces never disagree about
/// what a value IS — a `30` here and a `30.0` there would read as two different numbers.
fn format_terminal_treemap_value(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 {
        format!("{}", value.round() as i64)
    } else {
        let text = format!("{value:.4}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Append the C4 legend below the fixed terminal grid.
///
/// Unlike SVG, a terminal renderer cannot enlarge a completed diagram grid without changing its
/// scale and overwriting content. A footer preserves the grid exactly, remains visible at any
/// viewport size, and reports its extra rows through [`TermRenderResult`].
fn append_c4_legend(output: &mut String, ir: &MermaidDiagramIr) -> (usize, usize) {
    if !terminal_c4_legend_enabled(ir) {
        return (0, 0);
    }

    let entries = terminal_c4_legend_entries(ir);
    let rows = entries.len() + 2;
    let mut width = "C4 Legend".chars().count();
    output.push_str("\n\nC4 Legend");
    for entry in &entries {
        width = width.max(entry.chars().count());
        output.push('\n');
        output.push_str(entry);
    }
    (rows, width)
}

fn append_footnote_links(
    output: &mut String,
    ir: &MermaidDiagramIr,
    link_mode: fm_core::MermaidLinkMode,
) -> (usize, usize) {
    if !matches!(link_mode, fm_core::MermaidLinkMode::Footnote) {
        return (0, 0);
    }

    let mut rows = 0;
    let mut width = 0;
    for (position, node) in TermRenderer::linked_nodes(ir).enumerate() {
        if rows == 0 {
            output.push_str("\nLinks:");
            rows = 1;
            width = "Links:".len();
        }

        let idx = position + 1;
        let id = single_line_terminal_text(&node.id);
        let mut append = |entry: String| {
            width = width.max(entry.width());
            rows += 1;
            output.push('\n');
            output.push_str(&entry);
        };
        if let Some(url) = node.href() {
            append(format!("[{idx}] {id}: {}", single_line_terminal_text(url)));
        }
        for link in &node.menu_links {
            append(format!(
                "[{idx}] {id} ({}): {}",
                single_line_terminal_text(&link.label),
                single_line_terminal_text(&link.url),
            ));
        }
    }
    (rows, width)
}

#[cfg(test)]
fn append_term_debug_overlay(output: &mut String, layout: &DiagramLayout) -> (usize, usize) {
    let rank_count = layout.nodes.iter().map(|n| n.rank + 1).max().unwrap_or(0);
    let banner = format!(
        "[debug: nodes={} edges={} ranks={} crossings={} cycles={}]",
        layout.nodes.len(),
        layout.edges.len(),
        rank_count,
        layout.stats.crossing_count,
        layout.stats.cycle_count,
    );
    let width = banner.chars().count();
    output.push('\n');
    output.push_str(&banner);
    (1, width)
}

#[derive(Debug)]
struct CellLabel {
    edge_index: usize,
    is_callout: bool,
    x: usize,
    y: usize,
    width: usize,
    lines: Vec<String>,
    /// Generic captions yield if later geometry paints into their cleared columns.
    /// Check once when serializing rather than scanning all labels on every pixel write.
    require_clear_cells: bool,
    /// Optional resolved style applied to every grapheme of this label.
    style: TermCellStyle,
}

/// Data printed on a terminal row must not contain terminal commands or row separators.
/// URL scheme validation is a separate policy: even an allowed HTTPS URL can contain controls.
fn single_line_terminal_text(text: &str) -> std::borrow::Cow<'_, str> {
    if text.chars().any(char::is_control) {
        std::borrow::Cow::Owned(
            text.chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .collect::<String>(),
        )
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

/// Fit a caption without splitting a grapheme (combining text, emoji or a ZWJ sequence).
fn fit_cell_text(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let text = single_line_terminal_text(text);
    if text.width() <= width {
        return text.into_owned();
    }
    ellipsize_cell_text(&text, width)
}

fn ellipsize_cell_text(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut output = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let columns = grapheme.width();
        if used + columns >= width {
            break;
        }
        output.push_str(grapheme);
        used += columns;
    }
    output.push('…');
    output
}

/// Stage one text row and clear its measured columns. Later text wins overlapping runs;
/// geometry stays a one-column grid, so wide glyphs never shift a border to their right.
fn stage_cell_label(
    row: &mut [char],
    labels: &mut Vec<CellLabel>,
    pos: (usize, usize),
    text: &str,
    width: usize,
    only_if_blank: bool,
) -> bool {
    stage_cell_label_styled(
        row,
        labels,
        pos,
        text,
        width,
        only_if_blank,
        TermCellStyle::default(),
    )
}

fn stage_cell_label_styled(
    row: &mut [char],
    labels: &mut Vec<CellLabel>,
    (x, y): (usize, usize),
    text: &str,
    width: usize,
    only_if_blank: bool,
    style: TermCellStyle,
) -> bool {
    let width = width.min(row.len().saturating_sub(x));
    if width == 0 {
        return false;
    }
    let text = fit_cell_text(text, width);
    let end = x + text.width();
    if text.width() == 0
        || (only_if_blank
            && (!row[x..end].iter().copied().all(blank_terminal_cell)
                || labels.iter().any(|prior| {
                    y >= prior.y
                        && y < prior.y + prior.lines.len()
                        && x < prior.x + prior.width
                        && end > prior.x
                })))
    {
        return false;
    }
    labels.retain(|prior| {
        y < prior.y
            || y >= prior.y + prior.lines.len()
            || x >= prior.x + prior.width
            || end <= prior.x
    });
    row[x..end].fill(' ');
    let mut label = CellLabel::new(usize::MAX, false, vec![text]);
    label.x = x;
    label.y = y;
    label.require_clear_cells = true;
    label.style = style;
    labels.push(label);
    true
}

fn cell_label_rects(labels: &[CellLabel]) -> Vec<(usize, usize, usize, usize)> {
    labels
        .iter()
        .map(|label| {
            (
                label.x,
                label.y,
                label.x + label.width,
                label.y + label.lines.len(),
            )
        })
        .collect()
}

impl CellLabel {
    fn new(edge_index: usize, is_callout: bool, lines: Vec<String>) -> Self {
        let width = lines.iter().map(|line| line.width()).max().unwrap_or(0);
        Self {
            edge_index,
            is_callout,
            x: 0,
            y: 0,
            width,
            lines,
            require_clear_cells: false,
            style: TermCellStyle::default(),
        }
    }

    fn layout_bounds(&self, scale_x: f32, scale_y: f32, padding: usize) -> fm_layout::LayoutRect {
        fm_layout::LayoutRect {
            x: (self.x as f32 - 1.0 - padding as f32) / scale_x,
            y: (self.y as f32 - padding as f32) / scale_y,
            width: (self.width + 2) as f32 / scale_x,
            height: self.lines.len() as f32 / scale_y,
        }
    }
}

fn blank_terminal_cell(cell: char) -> bool {
    cell == ' ' || cell == '\u{2800}'
}

fn clear_cell_label(grid: &mut [Vec<char>], label: &CellLabel) {
    for row in &mut grid[label.y..label.y + label.lines.len()] {
        row[label.x - 1..label.x + label.width + 1].fill(' ');
    }
}

/// Fit the measured shared proposal to actual character cells. The prefix sum checks the full
/// painted backing rectangle, including separating blanks, without ever damaging occupied cells.
#[allow(clippy::too_many_arguments)]
fn fit_edge_label_cells(
    occupied: &[bool],
    labels: &[CellLabel],
    preferred: (f32, f32),
    route: &[(f32, f32)],
    label_width: usize,
    label_height: usize,
    cell_width: usize,
    cell_height: usize,
    max_route_gap: Option<f32>,
) -> Option<(usize, usize)> {
    if label_width + 2 > cell_width || label_height > cell_height || label_height == 0 {
        return None;
    }
    let mut occupied = occupied.to_vec();
    for label in labels {
        for row in label.y..label.y + label.lines.len() {
            for col in label.x..label.x + label.width {
                occupied[row * cell_width + col] = true;
            }
        }
    }
    let stride = cell_width + 1;
    let mut prefix = vec![0_usize; stride * (cell_height + 1)];
    for row in 0..cell_height {
        let mut count = 0;
        for col in 0..cell_width {
            count += usize::from(occupied[row * cell_width + col]);
            prefix[(row + 1) * stride + col + 1] = prefix[row * stride + col + 1] + count;
        }
    }
    let mut best = None;
    let mut best_score = f32::INFINITY;
    for row in 0..=cell_height - label_height {
        for col in 1..=cell_width - label_width - 1 {
            let (left, right, bottom) = (col - 1, col + label_width + 1, row + label_height);
            let count = prefix[bottom * stride + right] + prefix[row * stride + left]
                - prefix[row * stride + right]
                - prefix[bottom * stride + left];
            if count != 0 {
                continue;
            }
            let gap = cell_label_route_gap(route, col, row, label_width, label_height);
            if max_route_gap.is_some_and(|limit| gap > limit) {
                continue;
            }
            let center = (
                col as f32 + label_width as f32 / 2.0,
                row as f32 + label_height as f32 / 2.0,
            );
            let score =
                (center.0 - preferred.0).abs() + (center.1 - preferred.1).abs() * 2.0 + gap * 4.0;
            if score < best_score {
                best = Some((col, row));
                best_score = score;
            }
        }
    }
    best
}

/// Distance from the actual caption rectangle to its own polyline, with terminal rows weighted
/// twice as high as columns. Measuring from the text's center wrongly detaches long side labels.
fn cell_label_route_gap(
    route: &[(f32, f32)],
    x: usize,
    y: usize,
    width: usize,
    height: usize,
) -> f32 {
    let (left, right) = (x as f32, (x + width) as f32);
    let (top, bottom) = (y as f32 * 2.0, (y + height) as f32 * 2.0);
    let mut best = f32::INFINITY;
    for pair in route.windows(2) {
        let a = (pair[0].0, pair[0].1 * 2.0);
        let b = (pair[1].0, pair[1].1 * 2.0);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let (mut enter, mut leave) = (0.0_f32, 1.0_f32);
        let mut intersects = true;
        for (origin, delta, lo, hi) in [(a.0, dx, left, right), (a.1, dy, top, bottom)] {
            if delta.abs() <= f32::EPSILON {
                intersects &= origin >= lo && origin <= hi;
            } else {
                let (p, q) = ((lo - origin) / delta, (hi - origin) / delta);
                enter = enter.max(p.min(q));
                leave = leave.min(p.max(q));
            }
        }
        if intersects && enter <= leave {
            return 0.0;
        }
        for point in [a, b] {
            let gx = (left - point.0).max(0.0).max(point.0 - right);
            let gy = (top - point.1).max(0.0).max(point.1 - bottom);
            best = best.min(gx * gx + gy * gy);
        }
        let length = dx * dx + dy * dy;
        for corner in [(left, top), (left, bottom), (right, top), (right, bottom)] {
            let t = if length > f32::EPSILON {
                (((corner.0 - a.0) * dx + (corner.1 - a.1) * dy) / length).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let gx = corner.0 - (a.0 + dx * t);
            let gy = corner.1 - (a.1 + dy * t);
            best = best.min(gx * gx + gy * gy);
        }
    }
    best.sqrt()
}

fn edge_caption_text(text: &str, budget: usize) -> String {
    let mut chars = text.chars().map(|ch| match ch {
        '\n' => '\n',
        other if other.is_control() => ' ',
        other => other,
    });
    let mut result: String = chars.by_ref().take(budget).collect();
    if chars.next().is_some() {
        result.pop();
        result.push('…');
    }
    result
}

fn sequence_message_lines(
    caption: &str,
    number: Option<&str>,
    width: usize,
    max_lines: usize,
) -> Vec<String> {
    let Some(number) = number else {
        return wrap_cell_label(caption, width, max_lines);
    };
    if caption.trim().is_empty() || width <= number.len() + 1 {
        return vec![number.to_string()];
    }
    let mut lines = wrap_cell_label(caption, width - number.len() - 1, max_lines);
    if let Some(first) = lines.first_mut() {
        first.insert_str(0, &format!("{number} "));
    } else {
        lines.push(number.to_string());
    }
    lines
}

fn wrap_cell_label(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if width == 0 || max_lines == 0 {
        return lines;
    }
    for source_line in text.lines() {
        let mut line = String::new();
        for word in source_line.split_whitespace() {
            let needed = line.width() + usize::from(!line.is_empty()) + word.width();
            if !line.is_empty() && needed > width {
                lines.push(line);
                line = String::new();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            if word.width() <= width {
                line.push_str(word);
            } else {
                line.push_str(&fit_cell_text(word, width));
            }
        }
        lines.push(line);
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            *last = ellipsize_cell_text(last, width);
        }
    }
    lines
}

fn compose_cell_labels_grid(
    grid: &[Vec<char>],
    style_grid: &[Vec<TermCellStyle>],
    labels: &[CellLabel],
) -> TermCellGrid {
    let mut flat: Vec<(usize, usize, usize, &str, TermCellStyle, bool)> = Vec::new();
    for label in labels {
        for (offset, text) in label.lines.iter().enumerate() {
            flat.push((
                label.x,
                label.y + offset,
                label.width,
                text.as_str(),
                label.style,
                label.require_clear_cells,
            ));
        }
    }
    compose_styled_cell_grid(grid, style_grid, &flat)
}

/// Emit complete caption strings while skipping their measured columns. A Unicode scalar is
/// not a terminal cell: CJK glyphs occupy two columns and combining marks occupy none.
fn serialize_cell_labels(grid: &[Vec<char>], labels: &[CellLabel], trim: bool) -> String {
    let mut output = String::new();
    for (row_index, row) in grid.iter().enumerate() {
        if row_index > 0 {
            output.push('\n');
        }
        let mut runs: Vec<_> = labels
            .iter()
            .filter_map(|label| {
                let offset = row_index.checked_sub(label.y)?;
                let text = label.lines.get(offset)?;
                let col = label.x + label.width.saturating_sub(text.width()) / 2;
                let cells = row.get(col..col + text.width())?;
                (!label.require_clear_cells || cells.iter().copied().all(blank_terminal_cell))
                    .then_some((col, text))
            })
            .collect();
        runs.sort_by_key(|(col, _)| *col);
        let mut line = String::new();
        let mut cursor = 0;
        for (col, text) in runs {
            // At very small scales independently placed annotations can coincide. Keep the
            // first complete run; slicing backwards would panic or split another grapheme.
            if col < cursor {
                continue;
            }
            line.extend(row[cursor..col].iter());
            line.push_str(text);
            cursor = col + text.width();
        }
        line.extend(row[cursor..].iter());
        output.push_str(if trim { line.trim_end() } else { &line });
    }
    output
}

/// Place the complete label and a horizontal gutter near its route, within the cell frame.
/// The distance ordering is deterministic, preferring a vertical slide when distances tie.
/// Search both axes: fixing the column can make a clear half of the viewport unreachable.
fn place_edge_label(
    occupied: &[(usize, usize, usize, usize)],
    midpoint_x: usize,
    preferred_y: usize,
    label_width: usize,
    label_height: usize,
    cell_width: usize,
    cell_height: usize,
) -> (usize, usize) {
    let max_x = cell_width.saturating_sub(label_width);
    let max_y = cell_height.saturating_sub(label_height);
    let preferred_x = midpoint_x.saturating_sub(label_width / 2).min(max_x);
    let preferred_y = preferred_y.min(max_y);
    let mut closest = (preferred_x, preferred_y);
    let mut best = (usize::MAX, usize::MAX, usize::MAX, usize::MAX);
    for y in 0..=max_y {
        for x in 0..=max_x {
            let left = x.saturating_sub(1);
            let right = x.saturating_add(label_width + 1).min(cell_width);
            let bottom = y.saturating_add(label_height).min(cell_height);
            // In an exhausted viewport minimize the damaged area, while a free placement always
            // beats every overlapping candidate. Do not silently drop the transition text.
            let overlap = occupied
                .iter()
                .map(|&(ox, oy, oright, obottom)| {
                    right.min(oright).saturating_sub(left.max(ox))
                        * bottom.min(obottom).saturating_sub(y.max(oy))
                })
                .sum::<usize>();
            let dx = x.abs_diff(preferred_x);
            let dy = y.abs_diff(preferred_y);
            let score = (overlap, dx + dy, dx, y);
            if score < best {
                best = score;
                closest = (x, y);
            }
        }
    }
    closest
}

fn terminal_c4_legend_enabled(ir: &MermaidDiagramIr) -> bool {
    matches!(
        ir.diagram_type,
        fm_core::DiagramType::C4Context
            | fm_core::DiagramType::C4Container
            | fm_core::DiagramType::C4Component
            | fm_core::DiagramType::C4Dynamic
            | fm_core::DiagramType::C4Deployment
    ) && ir.meta.c4_show_legend
}

fn terminal_c4_legend_entries(ir: &MermaidDiagramIr) -> Vec<&'static str> {
    let has_class = |needle: &str| {
        ir.nodes
            .iter()
            .flat_map(|node| node.classes.iter())
            .any(|class_name| class_name == needle)
    };
    let has_boundary = ir.clusters.iter().any(|cluster| {
        cluster
            .title
            .and_then(|label_id| ir.labels.get(label_id.0))
            .is_some_and(|label| {
                label.text.contains("Boundary") || label.text.contains("Deployment_Node")
            })
    });

    let mut entries = Vec::new();
    if has_class("c4-person") {
        entries.push("◉ Person");
    }
    if has_class("c4-system") {
        entries.push("▭ System");
    }
    if has_class("c4-container") {
        entries.push("▣ Container");
    }
    if has_class("c4-component") {
        entries.push("◫ Component");
    }
    if has_class("c4-database") {
        entries.push("◌ Database");
    }
    if has_class("c4-queue") {
        entries.push("▱ Queue");
    }
    if has_class("c4-external") {
        entries.push("╌ External");
    }
    if has_boundary {
        entries.push("⬚ Boundary");
    }
    entries
}

fn generic_terminal_diagram_title(ir: &MermaidDiagramIr) -> Option<&str> {
    // The title used to be SUPPRESSED for pie, gantt, xychart and quadrant, on the ground that each
    // "has a specialized title renderer" that would draw it instead. None of them does. Measured
    // with the shipping binary, a `title ZZTITLE` on each of the four appears in the SVG and is
    // absent from `-f term`, while the generic types (flowchart, journey) show it in both. The
    // guard was preventing a double-draw that could not happen, and the cost was the title
    // vanishing entirely on exactly the four chart types whose title carries the most meaning.
    //
    // If a specialized renderer ever does start drawing its own title, the fix is for THAT renderer
    // to stop, or for this to test what it actually drew -- not to suppress unconditionally.
    // `every_chart_type_draws_its_title_exactly_once` fails on a double-draw.
    //
    // ⚠️ WHICH FAMILIES TAKE A TITLE IS NOT THIS BACKEND'S DECISION EITHER. Returning
    // `ir.meta.title` outright drew one on families mermaid leaves bare -- the same rule, copied
    // into three backends and wrong in all three. The measured (family, spelling) table now lives in
    // `MermaidDiagramIr::declared_title_if_drawn`; the reasoning above about specialized renderers
    // is what remains local to the terminal.
    ir.declared_title_if_drawn()
}

const PIE_SLICE_CHARS: [char; 8] = ['#', '*', '@', '+', '=', '~', '%', '&'];

/// Cumulative fractions in source order, using the same overflow-safe quantity rules as the
/// graphical composition. The final positive slice closes the circle despite rounding error.
fn pie_slice_boundaries(meta: &fm_core::IrPieMeta) -> Vec<f64> {
    let mut cumulative = 0.0;
    let mut boundaries: Vec<_> = meta
        .slice_fractions()
        .map(|fraction| {
            cumulative += fraction;
            cumulative.min(1.0)
        })
        .collect();
    if let Some(last_positive) = meta
        .slices
        .iter()
        .rposition(|slice| slice.nonnegative_value() > 0.0)
    {
        boundaries[last_positive..].fill(1.0);
    }
    boundaries
}

/// Screen coordinates grow downwards: start at noon and advance clockwise through [0, 1).
/// Repeated boundaries are zero-area slices and must never acquire a fallback wedge.
fn pie_slice_at(boundaries: &[f64], dx: f64, dy: f64) -> Option<usize> {
    use std::f64::consts::{FRAC_PI_2, TAU};
    if dx.mul_add(dx, dy * dy) > 1.0 {
        return None;
    }
    let fraction = (dy.atan2(dx) + FRAC_PI_2).rem_euclid(TAU) / TAU;
    let index = boundaries.partition_point(|&end| end <= fraction);
    (index < boundaries.len()).then_some(index)
}

/// Render gantt task bars in the terminal as horizontal block characters.
fn render_gantt_cell(
    buffer: &mut CellBuffer,
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    config: &ResolvedConfig,
) {
    let Some(gantt_meta) = &ir.gantt_meta else {
        return;
    };

    let (cell_width, cell_height) = (buffer.width, buffer.height);
    let ascii = config.glyph_mode == fm_core::MermaidGlyphMode::Ascii;
    let write_label = |buffer: &mut CellBuffer, x, y, text: &str, width| {
        let fitted = fit_cell_text(text, width);
        let fitted = if ascii {
            fitted.replace('…', "~")
        } else {
            fitted
        };
        buffer.set_label(x, y, &fitted, width);
    };
    let label_width = if config.show_labels {
        gantt_meta
            .sections
            .iter()
            .map(|s| s.name.width())
            .max()
            .unwrap_or(0)
            .max(8)
            .min(cell_width / 3)
    } else {
        0
    };
    let bar_area_width = cell_width.saturating_sub(label_width + 3);
    if bar_area_width < 4 {
        return;
    }

    // Large Gantt charts previously scanned every layout node for every task, making terminal rendering
    // O(tasks * nodes). Build an order-preserving dense index once when it can amortize the allocation.
    // Only fill an empty slot so duplicate node indexes retain `.find()`'s first-match behavior; sparse
    // external layouts keep the allocation-free linear path rather than sizing from an arbitrary index.
    let layout_nodes_by_index = (gantt_meta.tasks.len() >= 16)
        .then(|| {
            layout
                .nodes
                .iter()
                .map(|node| node.node_index)
                .max()
                .map_or(0, |max_index| max_index.saturating_add(1))
        })
        .filter(|lookup_len| *lookup_len <= layout.nodes.len().saturating_mul(2))
        .map(|lookup_len| {
            let mut nodes_by_index = vec![None; lookup_len];
            for node in &layout.nodes {
                if let Some(slot) = nodes_by_index.get_mut(node.node_index)
                    && slot.is_none()
                {
                    *slot = Some(node);
                }
            }
            nodes_by_index
        });

    let bar_origin = label_width + 2;
    let schedule_width = layout.bounds.width.max(1.0);
    let project = |x: f32| {
        let fraction = ((x - layout.bounds.x) / schedule_width).clamp(0.0, 1.0);
        bar_origin as f32 + fraction * bar_area_width as f32
    };

    if config.show_labels {
        if let Some(title) = &gantt_meta.title {
            let x = cell_width.saturating_sub(title.width()) / 2;
            write_label(buffer, x, 0, title, cell_width - x);
        }
        // Row one is reserved for the calendar. Thin dense ticks without shifting the
        // remaining dates away from the task geometry they describe.
        let mut next_free = bar_origin;
        for tick in &layout.extensions.axis_ticks {
            let x = project(tick.position).floor() as usize;
            let width = tick.label.width();
            if width > 0 && x >= next_free && width <= cell_width.saturating_sub(x) {
                write_label(buffer, x, 1, &tick.label, width);
                next_free = x + width + 1;
            }
        }
    }
    let mut row = 2_usize;

    for (section_idx, section) in gantt_meta.sections.iter().enumerate() {
        if row >= cell_height {
            break;
        }
        // Section and task names share a display-cell gutter.
        if config.show_labels {
            write_label(buffer, 0, row, &section.name, label_width);
        }
        // Separator line
        for col in label_width + 1..cell_width {
            buffer.set(col, row, if ascii { '-' } else { '─' });
        }
        row += 1;

        // Tasks belonging to this section (matched by section_idx).
        for task in &gantt_meta.tasks {
            if task.section_idx != section_idx {
                continue;
            }
            if row >= cell_height {
                break;
            }
            let task_name = ir
                .nodes
                .get(task.node.0)
                .and_then(|node| {
                    node.label
                        .and_then(|label_id| ir.labels.get(label_id.0))
                        .map(|label| label.text.as_str())
                        .or(Some(node.id.as_str()))
                })
                .unwrap_or("task");
            if config.show_labels {
                write_label(buffer, 0, row, task_name, label_width);
            }

            let node_box = match &layout_nodes_by_index {
                Some(nodes_by_index) => nodes_by_index.get(task.node.0).and_then(|node| *node),
                None => layout
                    .nodes
                    .iter()
                    .find(|node| node.node_index == task.node.0),
            };
            let (start, end) = node_box.map_or(
                (bar_origin as f32, (bar_origin + bar_area_width / 2) as f32),
                |node| {
                    (
                        project(node.bounds.x),
                        project(node.bounds.x + node.bounds.width),
                    )
                },
            );
            if task.flags.milestone {
                // A milestone's layout box is a hit target. Only its centre denotes a date.
                let col = ((start + end) * 0.5).floor() as usize;
                let glyph = match (task.flags.crit, ascii) {
                    (true, true) => 'X',
                    (true, false) => '◈',
                    (false, true) => '*',
                    (false, false) => '◆',
                };
                buffer.set(col.min(cell_width - 1), row, glyph);
            } else {
                let left = (start.floor() as usize).min(cell_width - 1);
                let right = (end.ceil() as usize).clamp(left + 1, cell_width);
                let fill = match (task.flags.primary_type(), ascii) {
                    (GanttTaskType::Done, true) => '.',
                    (GanttTaskType::Done, false) => '░',
                    (GanttTaskType::Active, true) => '=',
                    (GanttTaskType::Active, false) => '▒',
                    (GanttTaskType::Critical, true) => '!',
                    (GanttTaskType::Critical, false) => '▓',
                    (_, true) => '#',
                    (_, false) => '█',
                };
                let progress_end = task.progress.filter(|p| p.is_finite()).map_or(right, |p| {
                    left + ((right - left) as f32 * p.clamp(0.0, 1.0)).round() as usize
                });
                let track = if ascii { '-' } else { '·' };
                for col in left..right {
                    buffer.set(col, row, if col < progress_end { fill } else { track });
                }
                if task.flags.crit
                    && (task.flags.done || task.flags.active || task.progress.is_some())
                {
                    buffer.set(left, row, '!');
                }
            }
            row += 1;
        }
    }
}

impl TermRenderer {
    /// Render pie sectors in every fidelity, with one shared angular partition for cell fills,
    /// sub-cell hatching, and the legend. Generic graph nodes are only label anchors for a pie.
    fn render_pie(
        &self,
        ir: &MermaidDiagramIr,
        meta: &fm_core::IrPieMeta,
        layout: &DiagramLayout,
        (width, height): (usize, usize),
    ) -> TermRenderResult {
        use std::f64::consts::{FRAC_PI_2, TAU};

        let width = width.min(self.config.cols);
        let height = height.min(self.config.rows);
        let mode = if self.config.tier == MermaidTier::Compact
            || self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii
        {
            MermaidRenderMode::CellOnly
        } else {
            self.config.render_mode
        };
        let title = self
            .config
            .show_labels
            .then(|| ir.declared_title_if_drawn())
            .flatten();
        let boundaries = pie_slice_boundaries(meta);
        let selected = self
            .config
            .selected_node
            .filter(|&index| self.config.show_selection && index < meta.slices.len());
        let legends: Vec<_> = meta
            .slices
            .iter()
            .zip(meta.slice_fractions())
            .enumerate()
            .map(|(index, (slice, fraction))| {
                let percentage = (fraction * 100.0).round();
                let value = if meta.show_data {
                    format!(" [{}]", slice.value_label())
                } else {
                    String::new()
                };
                let label = self
                    .truncate_label(&slice.label)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                format!(
                    "{}{} {percentage:.0}%{value} {label}",
                    if selected == Some(index) { ">" } else { "" },
                    PIE_SLICE_CHARS[index % PIE_SLICE_CHARS.len()]
                )
            })
            .collect();
        let padding = self.config.padding.min(width / 2).min(height / 2);
        let top = (padding + usize::from(title.is_some()) * 2).min(height);
        let bottom = height.saturating_sub(padding).max(top);
        let left = padding;
        let mut right = width.saturating_sub(padding);
        let mut chart_bottom = bottom;
        let mut legend = None;
        if self.config.show_labels && !legends.is_empty() {
            if width >= 28 {
                let legend_width = legends
                    .iter()
                    .map(|entry| entry.width())
                    .max()
                    .unwrap_or(0)
                    .min(width / 2);
                right = right.saturating_sub(legend_width + 2);
                legend = Some((right + 2, top, legend_width, bottom - top));
            } else if bottom.saturating_sub(top) >= 8 {
                let legend_rows = legends.len().min((bottom - top) / 2);
                chart_bottom = bottom.saturating_sub(legend_rows + 1);
                legend = Some((left, chart_bottom + 1, right - left, legend_rows));
            }
        }
        let chart_width = right.saturating_sub(left);
        let chart_height = chart_bottom.saturating_sub(top);
        let cx = left as f64 + chart_width as f64 / 2.0;
        let cy = top as f64 + chart_height as f64 / 2.0;
        // A terminal cell is roughly twice as tall as it is wide.
        let rx = (chart_width as f64 / 2.0).min(chart_height as f64);
        let ry = rx / 2.0;
        let mut buffer = CellBuffer::new(width, height);
        let mut painted = vec![false; meta.slices.len()];
        if rx > 0.0 && ry > 0.0 {
            if mode == MermaidRenderMode::CellOnly {
                for row in top..chart_bottom {
                    for col in left..right {
                        let dx = (col as f64 + 0.5 - cx) / rx;
                        let dy = (row as f64 + 0.5 - cy) / ry;
                        if let Some(index) = pie_slice_at(&boundaries, dx, dy) {
                            buffer.set(col, row, PIE_SLICE_CHARS[index % PIE_SLICE_CHARS.len()]);
                            painted[index] = true;
                        }
                    }
                }
            } else {
                let (mx, my) = crate::canvas::subcell_multiplier(mode);
                let mut canvas = Canvas::new(width, height, mode);
                let outline = (1.0 - 1.0 / (rx * mx as f64).min(ry * my as f64).max(1.0)).powi(2);
                for y in top * my..chart_bottom * my {
                    for x in left * mx..right * mx {
                        let dx = ((x as f64 + 0.5) / mx as f64 - cx) / rx;
                        let dy = ((y as f64 + 0.5) / my as f64 - cy) / ry;
                        let Some(index) = pie_slice_at(&boundaries, dx, dy) else {
                            continue;
                        };
                        let hatch = match index % 8 {
                            0 => (x + y).is_multiple_of(4),
                            1 => (x + 4 - y % 4).is_multiple_of(4),
                            2 => x.is_multiple_of(3),
                            3 => y.is_multiple_of(3),
                            4 => (x + y).is_multiple_of(2),
                            5 => x.is_multiple_of(4) && y.is_multiple_of(4),
                            6 => x.is_multiple_of(4) || y.is_multiple_of(4),
                            _ => true,
                        };
                        if hatch || dx.mul_add(dx, dy * dy) >= outline {
                            canvas.set_pixel(x, y);
                            painted[index] = true;
                        }
                    }
                }
                let mut start = 0.0;
                let positive_slices = boundaries
                    .iter()
                    .filter(|&&end| {
                        let positive = end > start;
                        start = end;
                        positive
                    })
                    .count();
                start = 0.0;
                for &end in &boundaries {
                    if end > start && positive_slices > 1 {
                        let angle = start.mul_add(TAU, -FRAC_PI_2);
                        canvas.draw_line(
                            (cx * mx as f64) as isize,
                            (cy * my as f64) as isize,
                            ((cx + rx * angle.cos()) * mx as f64) as isize,
                            ((cy + ry * angle.sin()) * my as f64) as isize,
                        );
                    }
                    start = end;
                }
                buffer.cells = canvas
                    .render_char_grid()
                    .into_iter()
                    .flatten()
                    .map(|ch| if ch == '\u{2800}' { ' ' } else { ch })
                    .collect();
                if self.config.show_labels {
                    let mut occupied = std::collections::BTreeSet::new();
                    start = 0.0;
                    for (index, &end) in boundaries.iter().enumerate() {
                        if end > start {
                            let angle = ((start + end) / 2.0).mul_add(TAU, -FRAC_PI_2);
                            let col = (cx + rx * 0.65 * angle.cos()) as usize;
                            let row = (cy + ry * 0.65 * angle.sin()) as usize;
                            if occupied.insert((col, row)) {
                                buffer.set(
                                    col,
                                    row,
                                    PIE_SLICE_CHARS[index % PIE_SLICE_CHARS.len()],
                                );
                            }
                        }
                        start = end;
                    }
                }
            }
        }
        if let Some(index) = selected {
            let start = index
                .checked_sub(1)
                .map_or(0.0, |previous| boundaries[previous]);
            let end = boundaries[index];
            if end > start && rx > 0.0 && ry > 0.0 {
                let angle = ((start + end) / 2.0).mul_add(TAU, -FRAC_PI_2);
                buffer.set(
                    (cx + rx * 0.65 * angle.cos()) as usize,
                    (cy + ry * 0.65 * angle.sin()) as usize,
                    '>',
                );
            }
        }
        if let Some((column, row, budget, available)) = legend {
            let shown = if legends.len() > available {
                available.saturating_sub(1)
            } else {
                legends.len()
            };
            for (offset, entry) in legends.iter().take(shown).enumerate() {
                buffer.set_label(
                    column,
                    row + offset,
                    &self.pie_text_to_width(entry, budget),
                    budget,
                );
            }
            if shown < legends.len() && available > 0 {
                buffer.set_label(
                    column,
                    row + shown,
                    &self.pie_text_to_width(
                        &format!("+{} more slices", legends.len() - shown),
                        budget,
                    ),
                    budget,
                );
            }
        }
        if let Some(title) = title {
            let title = self.pie_text_to_width(&self.truncate_label(title), width);
            buffer.set_label(width.saturating_sub(title.width()) / 2, 0, &title, width);
        }
        let mut output = buffer.to_output_string();
        let debug_metrics = self
            .config
            .debug_overlay
            .then(|| TermDebugMetrics::from_layout(ir, layout));
        if let Some(metrics) = debug_metrics {
            overlay_debug_panel(&mut output, width, height, metrics);
        }
        let styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
        let cells = plain_cell_grid_from_string(&output, width, height);
        let styled_rows = cells.styled_rows();
        TermRenderResult {
            output,
            width,
            height,
            tier: self.config.tier,
            render_mode: mode,
            node_count: layout.nodes.len(),
            edge_count: layout.edges.len(),
            occluded_node_count: meta
                .slices
                .iter()
                .zip(painted)
                .filter(|(slice, painted)| slice.value.is_finite() && slice.value > 0.0 && !painted)
                .count(),
            occluded_edge_label_count: 0,
            debug_metrics,
            cells,
            styled_rows,
            style_diagnostics: styles.diagnostics,
        }
    }

    /// Pie captions terminate their row; measure display columns so wide text stays in the
    /// legend's reserved space without displacing chart pixels or exceeding the viewport.
    fn pie_text_to_width(&self, text: &str, budget: usize) -> String {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let text = fit_cell_text(&text, budget);
        if self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii {
            text.replace('…', "~")
        } else {
            text
        }
    }

    /// Preserve flow quantities on the terminal's raster. The shared route carries cubic
    /// controls, and its width is data; joining the controls with a one-pixel line loses both.
    fn render_sankey(
        &self,
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        dimensions: (usize, usize, f32, f32),
    ) -> TermRenderResult {
        let (width, height, scale_x, scale_y) = dimensions;
        let width = width.min(self.config.cols);
        let height = height.min(self.config.rows);
        let mode = if self.config.tier == MermaidTier::Compact {
            MermaidRenderMode::CellOnly
        } else {
            self.config.render_mode
        };
        if width == 0 || height == 0 {
            let styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
            return TermRenderResult {
                output: String::new(),
                width,
                height,
                tier: self.config.tier,
                render_mode: mode,
                node_count: layout.nodes.len(),
                edge_count: layout.edges.len(),
                occluded_node_count: layout.nodes.len(),
                occluded_edge_label_count: 0,
                debug_metrics: None,
                cells: TermCellGrid::new(0, 0),
                styled_rows: Vec::new(),
                style_diagnostics: styles.diagnostics,
            };
        }
        let (mult_x, mult_y) = crate::canvas::subcell_multiplier(mode);
        let pixel_scale = (scale_x * mult_x as f32, scale_y * mult_y as f32);
        let offset = (
            (self.config.padding * mult_x) as f32,
            (self.config.padding * mult_y) as f32,
        );
        let mut canvas = Canvas::new(width, height, mode);
        let widest = fm_layout::sankey_widest_flow(ir);
        for edge in &layout.edges {
            if edge.bundled || edge_stroke(ir, edge) == EdgeStroke::Hidden {
                continue;
            }
            // Invalid or absent weights retain a plain connector, just as on the graphical
            // backends. They never acquire a fabricated positive contribution to a node total.
            let stroke_width =
                fm_layout::sankey_flow_stroke_width(ir, ir.edges.get(edge.edge_index), widest)
                    .unwrap_or(1.5);
            raster_sankey_edge(&mut canvas, ir, edge, stroke_width, pixel_scale, offset);
        }

        // Node cards mask their incoming ribbons. Bound every clear operation to the actual
        // canvas, including supplied layouts whose coordinates extend outside the viewport.
        let (pixel_width, pixel_height) = canvas.pixel_dimensions();
        for node in &layout.nodes {
            let bounds = node.bounds;
            let x0 = (bounds.x * pixel_scale.0 + offset.0).max(0.0) as usize;
            let y0 = (bounds.y * pixel_scale.1 + offset.1).max(0.0) as usize;
            let x1 = ((bounds.x + bounds.width) * pixel_scale.0 + offset.0).max(0.0) as usize;
            let y1 = ((bounds.y + bounds.height) * pixel_scale.1 + offset.1).max(0.0) as usize;
            for y in y0.min(pixel_height)..y1.min(pixel_height) {
                for x in x0.min(pixel_width)..x1.min(pixel_width) {
                    canvas.unset_pixel(x, y);
                }
            }
            if mode != MermaidRenderMode::CellOnly {
                self.render_node_canvas(
                    &mut canvas,
                    ir,
                    node,
                    pixel_scale.0,
                    pixel_scale.1,
                    self.config.padding * mult_x,
                    self.config.padding * mult_y,
                    0,
                );
            }
        }
        let sankey_cells: Vec<char> = canvas
            .render_char_grid()
            .into_iter()
            .flatten()
            .map(|ch| match ch {
                '\u{2800}' => ' ',
                '█' if mode == MermaidRenderMode::CellOnly => self.box_glyphs.block_full,
                other => other,
            })
            .collect();
        let mut buffer = CellBuffer {
            styles: vec![TermCellStyle::default(); sankey_cells.len()],
            current_style: TermCellStyle::default(),
            labels: Vec::new(),
            cells: sankey_cells,
            width,
            height,
        };
        if mode == MermaidRenderMode::CellOnly {
            for node in &layout.nodes {
                let (x, y, w, h) = self.bounds_to_cells(&node.bounds, scale_x, scale_y);
                if x < width && y < height {
                    self.draw_shape_border(
                        &mut buffer,
                        x,
                        y,
                        w.min(width - x),
                        h.min(height - y),
                        NodeShape::Rect,
                    );
                }
            }
        }

        // Cycles and self-flows need their direction even on a monochrome raster. Derive
        // each marker from the shared curve's endpoint tangent, never from a control polygon.
        for edge in &layout.edges {
            for (x, y, glyph) in self
                .edge_marker_cells(ir, edge, scale_x, scale_y)
                .into_iter()
                .flatten()
            {
                buffer.set(x, y, glyph);
            }
        }

        let mut grid: Vec<Vec<char>> = buffer.cells.chunks(width).map(<[char]>::to_vec).collect();
        let mut captions: Vec<CellLabel> = Vec::new();
        if self.config.show_labels {
            for node in &layout.nodes {
                let Some(name) =
                    self.node_display_label(ir, ir.nodes.get(node.node_index), &node.node_id)
                else {
                    continue;
                };
                let rendered = fm_layout::sankey_node_label(ir, node.node_index);
                let total = rendered.as_deref().and_then(|text| text.rsplit_once('\n'));
                let (x, y, w, h) = self.bounds_to_cells(&node.bounds, scale_x, scale_y);
                if x >= width || y >= height {
                    continue;
                }
                let available = w.saturating_sub(2).max(1).min(width);
                let mut rows = wrap_cell_label(&name, available, self.config.max_label_lines);
                // A quantity is never shortened to fit a name's character/line budget. When
                // the viewport cannot hold it, omit the whole value rather than print a
                // different number. At useful sizes layout reserves this extra data row.
                if let Some((_, value)) = total.filter(|(_, value)| value.width() <= width) {
                    rows.push(value.to_owned());
                }
                let mut caption = CellLabel::new(node.node_index, false, rows);
                if caption.width == 0 || caption.width > width || caption.lines.len() > height {
                    continue;
                }
                caption.x = (x + w / 2)
                    .saturating_sub(caption.width / 2)
                    .min(width - caption.width);
                caption.y = (y + h / 2)
                    .saturating_sub(caption.lines.len() / 2)
                    .min(height - caption.lines.len());
                if captions.iter().any(|other| {
                    caption.x < other.x + other.width
                        && other.x < caption.x + caption.width
                        && caption.y < other.y + other.lines.len()
                        && other.y < caption.y + caption.lines.len()
                }) {
                    continue;
                }
                for row in &mut grid[caption.y..caption.y + caption.lines.len()] {
                    row[caption.x..caption.x + caption.width].fill(' ');
                }
                captions.push(caption);
            }
            if let Some(title) = generic_terminal_diagram_title(ir) {
                let text = self.pie_text_to_width(&self.truncate_label(title), width);
                let mut title = CellLabel::new(usize::MAX, false, vec![text]);
                title.x = width.saturating_sub(title.width) / 2;
                if !captions.iter().any(|caption| caption.y == 0) {
                    captions.push(title);
                }
            }
        }
        let mut output = serialize_cell_labels(&grid, &captions, true);
        let debug_metrics = self
            .config
            .debug_overlay
            .then(|| TermDebugMetrics::from_layout(ir, layout));
        if let Some(metrics) = debug_metrics {
            overlay_debug_panel(&mut output, width, height, metrics);
        }
        let (links_rows, links_width) =
            append_footnote_links(&mut output, ir, self.config.link_mode);
        let styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
        let result_width = width.max(links_width);
        let result_height = height + links_rows;
        let cells = plain_cell_grid_from_string(&output, result_width, result_height);
        let styled_rows = cells.styled_rows();
        TermRenderResult {
            output,
            width: result_width,
            height: result_height,
            tier: self.config.tier,
            render_mode: mode,
            node_count: layout.nodes.len(),
            edge_count: layout.edges.len(),
            occluded_node_count: count_occluded_nodes(
                &layout.nodes,
                scale_x,
                scale_y,
                width,
                height,
            ),
            occluded_edge_label_count: 0,
            debug_metrics,
            cells,
            styled_rows,
            style_diagnostics: styles.diagnostics,
        }
    }

    /// Project XY marks onto a terminal raster without changing their common numeric scale.
    fn render_xychart(
        &self,
        ir: &MermaidDiagramIr,
        meta: &fm_core::IrXyChartMeta,
        layout: &DiagramLayout,
        dimensions: (usize, usize, f32, f32),
    ) -> TermRenderResult {
        let (width, height, scale_x, scale_y) = dimensions;
        let width = width.min(self.config.cols);
        let height = height.min(self.config.rows);
        let mode = if self.config.tier == MermaidTier::Compact {
            MermaidRenderMode::CellOnly
        } else {
            self.config.render_mode
        };
        let (mult_x, mult_y) = crate::canvas::subcell_multiplier(mode);
        let mut canvas = Canvas::new(width, height, mode);
        let project = |x: f32, y: f32| {
            (
                (x * scale_x * mult_x as f32) as isize + (self.config.padding * mult_x) as isize,
                (y * scale_y * mult_y as f32) as isize + (self.config.padding * mult_y) as isize,
            )
        };
        let plot = fm_layout::xychart_plot_bounds(meta, layout.bounds);
        let (min, max) = fm_layout::resolve_xychart_y_domain(meta);
        let baseline = min.min(0.0).max(max.min(0.0));
        let baseline_x = fm_layout::xychart_value_to_x(baseline, min, max, plot);
        let baseline_y = fm_layout::xychart_value_to_y(baseline, min, max, plot);
        let (left, top) = project(plot.x, plot.y);
        let (right, bottom) = project(plot.x + plot.width, plot.y + plot.height);
        let (zero_x, zero_y) = project(baseline_x, baseline_y);
        let value_axis = if meta.horizontal {
            ((left, top), (right, top))
        } else {
            ((left, bottom), (right, bottom))
        };
        let zero_axis = if meta.horizontal {
            ((zero_x, top), (zero_x, bottom))
        } else {
            ((left, zero_y), (right, zero_y))
        };
        let axes = [((left, top), (left, bottom)), value_axis, zero_axis];
        for &((x0, y0), (x1, y1)) in &axes {
            canvas.draw_line(x0, y0, x1, y1);
        }
        for value in fm_layout::xychart_y_ticks(min, max) {
            if meta.horizontal {
                let (x, _) = project(fm_layout::xychart_value_to_x(value, min, max, plot), plot.y);
                canvas.draw_line(x, top - 1, x, top);
            } else {
                let (_, y) = project(plot.x, fm_layout::xychart_value_to_y(value, min, max, plot));
                canvas.draw_line(left - 1, y, left, y);
            }
        }

        let by_index: std::collections::BTreeMap<_, _> = layout
            .nodes
            .iter()
            .map(|node| (node.node_index, node))
            .collect();
        let points = |series: &fm_core::IrXySeries| {
            series
                .nodes
                .iter()
                .filter_map(|id| by_index.get(&id.0))
                .map(|node| {
                    let center = node.bounds.center();
                    project(center.x, center.y)
                })
                .collect::<Vec<_>>()
        };

        // Hatching separates an area from its line boundary without introducing ANSI color.
        // Filling along the category axis also preserves both lobes at a zero crossing.
        for series in &meta.series {
            if series.kind == fm_core::IrXySeriesKind::Area {
                fill_xychart_area(
                    &mut canvas,
                    &points(series),
                    if meta.horizontal { zero_x } else { zero_y },
                    meta.horizontal,
                );
            }
        }
        // Outlined bars leave overlapping line series readable on a monochrome surface.
        // Use the layout's exact grouped slots and value endpoints, including negative bars.
        for series in &meta.series {
            if series.kind != fm_core::IrXySeriesKind::Bar {
                continue;
            }
            for id in &series.nodes {
                let Some(node) = by_index.get(&id.0) else {
                    continue;
                };
                let bounds = node.bounds;
                let (x0, y0) = project(bounds.x, bounds.y);
                let (x1, y1) = project(bounds.x + bounds.width, bounds.y + bounds.height);
                let (x0, x1) = (x0.clamp(left, right), x1.clamp(left, right));
                let (y0, y1) = (y0.clamp(top, bottom), y1.clamp(top, bottom));
                canvas.draw_line(x0, y0, x1, y0);
                canvas.draw_line(x0, y1, x1, y1);
                canvas.draw_line(x0, y0, x0, y1);
                canvas.draw_line(x1, y0, x1, y1);
            }
        }
        for series in &meta.series {
            if series.kind == fm_core::IrXySeriesKind::Bar {
                continue;
            }
            let points = points(series);
            for pair in points.windows(2) {
                canvas.draw_line(pair[0].0, pair[0].1, pair[1].0, pair[1].1);
            }
            for (x, y) in points {
                canvas.fill_circle(
                    x,
                    y,
                    if mode == MermaidRenderMode::CellOnly {
                        0
                    } else {
                        1
                    },
                );
            }
        }

        let xy_cells: Vec<char> = canvas
            .render_char_grid()
            .into_iter()
            .flatten()
            .map(|ch| {
                if ch == '\u{2800}' {
                    ' '
                } else if mode == MermaidRenderMode::CellOnly && ch == '█' {
                    self.box_glyphs.block_full
                } else {
                    ch
                }
            })
            .collect();
        let mut buffer = CellBuffer {
            styles: vec![TermCellStyle::default(); xy_cells.len()],
            current_style: TermCellStyle::default(),
            labels: Vec::new(),
            cells: xy_cells,
            width,
            height,
        };
        if mode == MermaidRenderMode::CellOnly {
            for &((x0, y0), (x1, y1)) in &axes {
                self.draw_line_cell(
                    &mut buffer,
                    x0.max(0) as usize,
                    y0.max(0) as usize,
                    x1.max(0) as usize,
                    y1.max(0) as usize,
                    EdgeStroke::Solid,
                );
            }
            for series in &meta.series {
                if series.kind != fm_core::IrXySeriesKind::Bar {
                    for (x, y) in points(series) {
                        buffer.set(x.max(0) as usize, y.max(0) as usize, self.box_glyphs.circle);
                    }
                }
            }
        }
        if self.config.show_labels {
            self.overlay_xychart_labels(&mut buffer, ir, meta, layout, (scale_x, scale_y));
        }
        if let Some(node) = self.config.selected_node.and_then(|id| by_index.get(&id))
            && self.config.show_selection
        {
            let center = node.bounds.center();
            let (x, y) = project(center.x, center.y);
            buffer.set(
                x.max(0) as usize / mult_x,
                y.max(0) as usize / mult_y,
                self.box_glyphs.diamond,
            );
        }

        let mut output = buffer.to_output_string();
        let debug_metrics = self
            .config
            .debug_overlay
            .then(|| TermDebugMetrics::from_layout(ir, layout));
        if let Some(metrics) = debug_metrics {
            overlay_debug_panel(&mut output, width, height, metrics);
        }
        let (links_rows, links_width) =
            append_footnote_links(&mut output, ir, self.config.link_mode);
        let styles = ResolvedDiagramStyles::from_ir(ir, self.config.color_mode);
        let result_width = width.max(links_width);
        let result_height = height + links_rows;
        let cells = plain_cell_grid_from_string(&output, result_width, result_height);
        let styled_rows = cells.styled_rows();
        TermRenderResult {
            output,
            width: result_width,
            height: result_height,
            tier: self.config.tier,
            render_mode: mode,
            node_count: layout.nodes.len(),
            edge_count: layout.edges.len(),
            occluded_node_count: count_occluded_nodes(
                &layout.nodes,
                scale_x,
                scale_y,
                width,
                height,
            ),
            occluded_edge_label_count: 0,
            debug_metrics,
            cells,
            styled_rows,
            style_diagnostics: styles.diagnostics,
        }
    }

    fn overlay_xychart_labels(
        &self,
        buffer: &mut CellBuffer,
        ir: &MermaidDiagramIr,
        meta: &fm_core::IrXyChartMeta,
        layout: &DiagramLayout,
        (scale_x, scale_y): (f32, f32),
    ) {
        use fm_layout::TextAlign;
        let plot = fm_layout::xychart_plot_bounds(meta, layout.bounds);
        let to_cell = |x: f32, y: f32| {
            (
                (x * scale_x) as usize + self.config.padding,
                (y * scale_y) as usize + self.config.padding,
            )
        };
        let (left, top) = to_cell(plot.x, plot.y);
        let (right, bottom) = to_cell(plot.x + plot.width, plot.y + plot.height);
        let (min, max) = fm_layout::resolve_xychart_y_domain(meta);
        let ticks = fm_layout::xychart_y_ticks(min, max);
        let mut occupied = Vec::<(usize, usize)>::new();
        // Retain zero and the extreme ticks first when terminal resolution merges nearby ticks.
        for &value in ticks
            .iter()
            .filter(|&&value| value == 0.0)
            .chain(ticks.first())
            .chain(ticks.last())
            .chain(ticks.iter())
        {
            let label = fm_layout::format_xychart_tick_value(value);
            let length = label.chars().count();
            if meta.horizontal {
                let (column, _) =
                    to_cell(fm_layout::xychart_value_to_x(value, min, max, plot), plot.y);
                if top == 0 || length > buffer.width {
                    continue;
                }
                let column = column
                    .saturating_sub(length / 2)
                    .min(buffer.width.saturating_sub(length));
                let end = column + length;
                if occupied
                    .iter()
                    .any(|&(start, stop)| column <= stop + 1 && end + 1 >= start)
                {
                    continue;
                }
                buffer.set_string(column, top - 1, &label);
                occupied.push((column, end));
            } else {
                let (_, row) =
                    to_cell(plot.x, fm_layout::xychart_value_to_y(value, min, max, plot));
                if row >= buffer.height
                    || length + 1 > left
                    || occupied.iter().any(|&(other, _)| row.abs_diff(other) < 2)
                {
                    continue;
                }
                buffer.set_string(left - length - 1, row, &label);
                occupied.push((row, row));
            }
        }

        let categories = fm_layout::xychart_categories(meta);
        let count = categories.len().max(1) as f32;
        let band = if meta.horizontal {
            plot.height
        } else {
            plot.width
        } / count;
        let mut previous_row = None;
        for (index, category) in categories.iter().enumerate() {
            let position = (index as f32 + 0.5) * band;
            if meta.horizontal {
                let (_, row) = to_cell(plot.x, plot.y + position);
                if previous_row == Some(row) {
                    continue;
                }
                self.write_xychart_text(
                    buffer,
                    category,
                    row,
                    (0, left.saturating_sub(1)),
                    TextAlign::End,
                );
                previous_row = Some(row);
            } else {
                let (start, _) = to_cell(plot.x + index as f32 * band, plot.y);
                let (end, _) = to_cell(plot.x + (index + 1) as f32 * band, plot.y);
                self.write_xychart_text(
                    buffer,
                    category,
                    bottom + 1,
                    (start, end.saturating_sub(1)),
                    TextAlign::Middle,
                );
            }
        }
        if let Some(label) = &meta.y_axis.label {
            self.write_xychart_text(
                buffer,
                label,
                top.saturating_sub(if meta.horizontal { 3 } else { 2 }),
                if meta.horizontal {
                    (left, right)
                } else {
                    (0, right)
                },
                if meta.horizontal {
                    TextAlign::Middle
                } else {
                    TextAlign::Start
                },
            );
        }
        if let Some(label) = &meta.x_axis.label {
            self.write_xychart_text(
                buffer,
                label,
                if meta.horizontal {
                    top.saturating_sub(3)
                } else {
                    bottom + 3
                },
                if meta.horizontal {
                    (0, left.saturating_sub(1))
                } else {
                    (left, right)
                },
                if meta.horizontal {
                    TextAlign::End
                } else {
                    TextAlign::Middle
                },
            );
        }
        if let Some(title) = ir.declared_title_if_drawn() {
            self.write_xychart_text(buffer, title, 0, (0, buffer.width), TextAlign::Middle);
        }
        for label in fm_layout::xychart_bar_value_rows(
            ir,
            meta,
            layout,
            &fm_core::FontMetrics::default_metrics(),
        ) {
            let (column, row) = to_cell(label.anchor.0, label.anchor.1 - label.font_size * 0.35);
            // Numeric labels are ASCII. Omit a value that cannot fit the viewport rather
            // than clipping digits and reporting a different number.
            let width = label.text.len();
            let start = match label.align {
                TextAlign::Start => Some(column),
                TextAlign::Middle => column.checked_sub(width / 2),
                TextAlign::End => column.checked_sub(width),
            };
            if let Some(start) = start
                && row < buffer.height
                && start
                    .checked_add(width)
                    .is_some_and(|end| end <= buffer.width)
            {
                let row_start = row * buffer.width;
                let left = start.saturating_sub(1);
                let right = (start + width + 1).min(buffer.width);
                if !buffer.cells[row_start + left..row_start + right]
                    .iter()
                    .any(|ch| ch.is_alphanumeric())
                    && !buffer.labels.iter().any(|label| {
                        row >= label.y
                            && row < label.y + label.lines.len()
                            && left < label.x + label.width
                            && right > label.x
                    })
                {
                    buffer.set_string(start, row, &label.text);
                }
            }
        }
    }

    fn write_xychart_text(
        &self,
        buffer: &mut CellBuffer,
        text: &str,
        row: usize,
        (left, right): (usize, usize),
        align: fm_layout::TextAlign,
    ) {
        let right = right.min(buffer.width);
        let budget = right.saturating_sub(left);
        if budget == 0 || row >= buffer.height {
            return;
        }
        let text = self
            .truncate_label(text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let text = fit_cell_text(&text, budget);
        let text = if self.config.glyph_mode == fm_core::MermaidGlyphMode::Ascii {
            text.replace('…', "~")
        } else {
            text
        };
        let column = match align {
            fm_layout::TextAlign::Start => left,
            fm_layout::TextAlign::Middle => left + budget.saturating_sub(text.width()) / 2,
            fm_layout::TextAlign::End => right.saturating_sub(text.width()),
        };
        buffer.set_label(column, row, &text, budget);
    }
}

/// Walk the outlined portions of a shape. A move starts a fresh contour and dash
/// pattern. Close returns to the current contour's starting point.
fn visit_node_strokes(
    bounds: fm_layout::LayoutRect,
    shape: NodeShape,
    mut draw: impl FnMut(fm_layout::LayoutPoint, fm_layout::LayoutPoint, &mut EdgeDashPhase),
) {
    use fm_layout::PathCmd;
    for path in fm_layout::node_paint_paths(bounds, shape)
        .iter()
        .filter(|path| path.stroke)
    {
        let mut phase = EdgeDashPhase::default();
        let mut current = None;
        let mut first = None;
        for &command in &path.commands {
            let command = match command {
                PathCmd::MoveTo { x, y } => {
                    first = Some((x, y));
                    phase = EdgeDashPhase::default();
                    command
                }
                PathCmd::Close => {
                    let Some((x, y)) = first else { continue };
                    PathCmd::LineTo { x, y }
                }
                command => command,
            };
            fm_layout::edge_paths::flatten_connector_command(
                command,
                &mut current,
                &mut |from, to| draw(from, to, &mut phase),
            );
        }
    }
}

/// Draw shared participant outlines at subcell resolution. The clipped stroke helpers also
/// bound work for external layouts whose symbols lie partly or entirely outside the viewport.
fn raster_sequence_participant(
    canvas: &mut Canvas,
    paths: &[fm_layout::NodePaintPath],
    scale: (f32, f32),
    offset: (f32, f32),
) {
    use fm_layout::PathCmd;

    if !scale.0.is_finite() || !scale.1.is_finite() || scale.0 <= 0.0 || scale.1 <= 0.0 {
        return;
    }
    let project = |x: f32, y: f32| {
        (
            f64::from(x) * f64::from(scale.0) + f64::from(offset.0),
            f64::from(y) * f64::from(scale.1) + f64::from(offset.1),
        )
    };
    let radius = (0.75, 0.75);
    for path in paths.iter().filter(|path| path.stroke) {
        let mut current = None;
        let mut first = None;
        for command in &path.commands {
            match *command {
                PathCmd::MoveTo { x, y } => {
                    let point = project(x, y);
                    current = Some(point);
                    first = Some(point);
                }
                PathCmd::LineTo { x, y } => {
                    let next = project(x, y);
                    if let Some(previous) = current {
                        raster_sankey_segment(canvas, previous, next, radius);
                    }
                    current = Some(next);
                }
                PathCmd::CubicTo {
                    c1x,
                    c1y,
                    c2x,
                    c2y,
                    x,
                    y,
                } => {
                    let next = project(x, y);
                    if let Some(previous) = current {
                        raster_sankey_curve(
                            canvas,
                            [previous, project(c1x, c1y), project(c2x, c2y), next],
                            radius,
                        );
                    }
                    current = Some(next);
                }
                PathCmd::QuadTo { cx, cy, x, y } => {
                    let next = project(x, y);
                    let control = project(cx, cy);
                    if let Some(previous) = current {
                        let c1 = (
                            previous.0 + (control.0 - previous.0) * (2.0 / 3.0),
                            previous.1 + (control.1 - previous.1) * (2.0 / 3.0),
                        );
                        let c2 = (
                            next.0 + (control.0 - next.0) * (2.0 / 3.0),
                            next.1 + (control.1 - next.1) * (2.0 / 3.0),
                        );
                        raster_sankey_curve(canvas, [previous, c1, c2, next], radius);
                    }
                    current = Some(next);
                }
                PathCmd::Close => {
                    if let (Some(previous), Some(next)) = (current, first) {
                        raster_sankey_segment(canvas, previous, next, radius);
                    }
                    current = first;
                }
            }
        }
    }
}

/// Rasterize the same connector commands used by SVG and Canvas. Sampling is bounded by the
/// displayed curve length; offscreen or malformed coordinates cannot trigger an unbounded walk.
fn raster_sankey_edge(
    canvas: &mut Canvas,
    ir: &MermaidDiagramIr,
    edge: &LayoutEdgePath,
    stroke_width: f32,
    scale: (f32, f32),
    offset: (f32, f32),
) {
    use fm_layout::PathCmd;

    if !scale.0.is_finite() || !scale.1.is_finite() || scale.0 <= 0.0 || scale.1 <= 0.0 {
        return;
    }
    let project = |x: f32, y: f32| {
        (
            f64::from(x) * f64::from(scale.0) + f64::from(offset.0),
            f64::from(y) * f64::from(scale.1) + f64::from(offset.1),
        )
    };
    // A subpixel ribbon remains visible, but larger flows keep their proportional width in
    // BOTH axes. Terminal cells are anisotropic, so one pixel-space radius is insufficient.
    let radius = (
        (f64::from(stroke_width) * f64::from(scale.0) * 0.5).max(0.75),
        (f64::from(stroke_width) * f64::from(scale.1) * 0.5).max(0.75),
    );
    let mut current = None;
    let mut first = None;
    let _ =
        fm_layout::edge_paths::emit_diagram_edge_path(ir, edge.edge_index, &edge.points, |cmd| {
            match cmd {
                PathCmd::MoveTo { x, y } => {
                    let point = project(x, y);
                    current = Some(point);
                    first = Some(point);
                }
                PathCmd::LineTo { x, y } => {
                    let next = project(x, y);
                    if let Some(previous) = current {
                        raster_sankey_segment(canvas, previous, next, radius);
                    }
                    current = Some(next);
                }
                PathCmd::CubicTo {
                    c1x,
                    c1y,
                    c2x,
                    c2y,
                    x,
                    y,
                } => {
                    let next = project(x, y);
                    if let Some(previous) = current {
                        raster_sankey_curve(
                            canvas,
                            [previous, project(c1x, c1y), project(c2x, c2y), next],
                            radius,
                        );
                    }
                    current = Some(next);
                }
                PathCmd::QuadTo { cx, cy, x, y } => {
                    let next = project(x, y);
                    let control = project(cx, cy);
                    if let Some(previous) = current {
                        let c1 = (
                            previous.0 + (control.0 - previous.0) * (2.0 / 3.0),
                            previous.1 + (control.1 - previous.1) * (2.0 / 3.0),
                        );
                        let c2 = (
                            next.0 + (control.0 - next.0) * (2.0 / 3.0),
                            next.1 + (control.1 - next.1) * (2.0 / 3.0),
                        );
                        raster_sankey_curve(canvas, [previous, c1, c2, next], radius);
                    }
                    current = Some(next);
                }
                PathCmd::Close => {
                    if let (Some(previous), Some(next)) = (current, first) {
                        raster_sankey_segment(canvas, previous, next, radius);
                    }
                    current = first;
                }
            }
        });
}

fn raster_sankey_curve(canvas: &mut Canvas, control: [(f64, f64); 4], radius: (f64, f64)) {
    if !control.iter().all(|(x, y)| x.is_finite() && y.is_finite()) {
        return;
    }
    let length: f64 = control
        .windows(2)
        .map(|pair| (pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1))
        .sum();
    let steps = (length.ceil() as usize).clamp(8, 2048).next_multiple_of(4);
    let mut previous = control[0];
    for step in 1..=steps {
        let t = step as f64 / steps as f64;
        let s = 1.0 - t;
        let weights = [s * s * s, 3.0 * s * s * t, 3.0 * s * t * t, t * t * t];
        let next = control
            .iter()
            .zip(weights)
            .fold((0.0, 0.0), |(x, y), (point, weight)| {
                (x + point.0 * weight, y + point.1 * weight)
            });
        raster_sankey_segment(canvas, previous, next, radius);
        previous = next;
    }
}

/// A round stroke becomes an elliptical capsule after projection onto terminal pixels.
/// Test only pixels inside its clipped bounds, never iterate toward an offscreen endpoint.
fn raster_sankey_segment(
    canvas: &mut Canvas,
    from: (f64, f64),
    to: (f64, f64),
    radius: (f64, f64),
) {
    if ![from.0, from.1, to.0, to.1, radius.0, radius.1]
        .into_iter()
        .all(f64::is_finite)
        || radius.0 <= 0.0
        || radius.1 <= 0.0
    {
        return;
    }
    let (width, height) = canvas.pixel_dimensions();
    let left = (from.0.min(to.0) - radius.0).floor().max(0.0) as usize;
    let top = (from.1.min(to.1) - radius.1).floor().max(0.0) as usize;
    let right = ((from.0.max(to.0) + radius.0).ceil().max(0.0) as usize).min(width);
    let bottom = ((from.1.max(to.1) + radius.1).ceil().max(0.0) as usize).min(height);
    let dx = (to.0 - from.0) / radius.0;
    let dy = (to.1 - from.1) / radius.1;
    let length_squared = dx * dx + dy * dy;
    for y in top.min(height)..bottom {
        for x in left.min(width)..right {
            let px = (x as f64 + 0.5 - from.0) / radius.0;
            let py = (y as f64 + 0.5 - from.1) / radius.1;
            let t = if length_squared > f64::EPSILON {
                ((px * dx + py * dy) / length_squared).clamp(0.0, 1.0)
            } else {
                0.0
            };
            if (px - t * dx).hypot(py - t * dy) <= 1.0 {
                canvas.set_pixel(x, y);
            }
        }
    }
}

/// Hatch each strip between an area series and its zero baseline. Working along the category
/// axis avoids self-intersecting fill polygons when successive values cross zero.
fn fill_xychart_area(
    canvas: &mut Canvas,
    points: &[(isize, isize)],
    baseline: isize,
    horizontal: bool,
) {
    let (width, height) = canvas.pixel_dimensions();
    let (category_extent, value_extent) = if horizontal {
        (height, width)
    } else {
        (width, height)
    };
    if category_extent == 0 || value_extent == 0 {
        return;
    }
    for pair in points.windows(2) {
        let (a, b) = if horizontal {
            ((pair[0].1, pair[0].0), (pair[1].1, pair[1].0))
        } else {
            (pair[0], pair[1])
        };
        let start = a.0.min(b.0).max(0);
        let end = a.0.max(b.0).min(category_extent as isize - 1);
        for category in start..=end {
            let ratio = if a.0 == b.0 {
                0.5
            } else {
                (category - a.0) as f64 / (b.0 - a.0) as f64
            };
            let value = ((b.1 - a.1) as f64).mul_add(ratio, a.1 as f64).round() as isize;
            let low = value.min(baseline).max(0);
            let high = value.max(baseline).min(value_extent as isize - 1);
            for value in low..=high {
                if (category + value) % 4 == 0 {
                    let (x, y) = if horizontal {
                        (value, category)
                    } else {
                        (category, value)
                    };
                    canvas.set_pixel(x as usize, y as usize);
                }
            }
        }
    }
}

/// Render a quadrant chart with ASCII axes, quadrant labels, and data points.
fn render_quadrant_cell(
    buffer: &mut CellBuffer,
    ir: &MermaidDiagramIr,
    layout: &fm_layout::DiagramLayout,
    (cell_width, cell_height): (usize, usize),
    scale_x: f32,
    scale_y: f32,
    show_labels: bool,
) {
    let Some(quad_meta) = &ir.quadrant_meta else {
        return;
    };

    let margin_left = 2_usize;
    let margin_top = 2_usize;
    let chart_w = cell_width.saturating_sub(margin_left + 2);
    let chart_h = cell_height.saturating_sub(margin_top + 3);

    if chart_w < 6 || chart_h < 6 {
        return;
    }

    let mid_x = margin_left + chart_w / 2;
    let mid_y = margin_top + chart_h / 2;

    // Title.
    if show_labels && let Some(title) = &quad_meta.title {
        let title = fit_cell_text(title, cell_width);
        let tx = cell_width.saturating_sub(title.width()) / 2;
        buffer.set_label(tx, 0, &title, cell_width);
    }

    // Vertical center axis.
    for row in margin_top..margin_top + chart_h {
        buffer.set(mid_x, row, '\u{2502}'); // │
    }

    // Horizontal center axis.
    for col in margin_left..margin_left + chart_w {
        buffer.set(col, mid_y, '\u{2500}'); // ─
    }

    // Center cross.
    buffer.set(mid_x, mid_y, '\u{253c}'); // ┼

    // Quadrant labels in the four corners.
    let labels = &quad_meta.quadrant_labels;
    if show_labels {
        if let Some(q1) = labels.first() {
            // Q1: top-right
            let x = mid_x + 2;
            let y = margin_top + 1;
            let budget = chart_w / 2 - 3;
            let label = fit_cell_text(q1, budget);
            buffer.set_label(x.min(cell_width.saturating_sub(1)), y, &label, budget);
        }
        if let Some(q2) = labels.get(1) {
            // Q2: top-left
            let budget = chart_w / 2 - 3;
            let label = fit_cell_text(q2, budget);
            let x = mid_x.saturating_sub(2 + label.width());
            buffer.set_label(x, margin_top + 1, &label, budget);
        }
        if let Some(q3) = labels.get(2) {
            // Q3: bottom-left
            let budget = chart_w / 2 - 3;
            let label = fit_cell_text(q3, budget);
            let x = mid_x.saturating_sub(2 + label.width());
            buffer.set_label(x, mid_y + 2, &label, budget);
        }
        if let Some(q4) = labels.get(3) {
            // Q4: bottom-right
            let x = mid_x + 2;
            let budget = chart_w / 2 - 3;
            let label = fit_cell_text(q4, budget);
            buffer.set_label(
                x.min(cell_width.saturating_sub(1)),
                mid_y + 2,
                &label,
                budget,
            );
        }

        // X-axis labels.
        if let Some(left) = &quad_meta.x_axis_left {
            let budget = chart_w / 3;
            let label = fit_cell_text(left, budget);
            buffer.set_label(margin_left, margin_top + chart_h + 1, &label, budget);
        }
        if let Some(right) = &quad_meta.x_axis_right {
            let budget = chart_w / 3;
            let label = fit_cell_text(right, budget);
            let x = (margin_left + chart_w).saturating_sub(label.width());
            buffer.set_label(x, margin_top + chart_h + 1, &label, budget);
        }

        // The vertical scale describes the chart just as much as its horizontal scale.
        // Keep it on separate rows from the title, quadrant names and horizontal captions.
        if let Some(top) = &quad_meta.y_axis_top {
            buffer.set_label(margin_left, margin_top - 1, top, chart_w);
        }
        if let Some(bottom) = &quad_meta.y_axis_bottom {
            buffer.set_label(margin_left, margin_top + chart_h, bottom, chart_w);
        }
    }
    // Data points: render from layout node positions.
    let point_chars: &[char] = &['\u{25cf}', '\u{25cb}', '\u{25c6}', '\u{25a0}']; // ● ○ ◆ ■
    for (i, node_box) in layout.nodes.iter().enumerate() {
        let center = node_box.bounds.center();
        let x = (center.x * scale_x) as usize;
        let y = (center.y * scale_y) as usize;
        if x < cell_width && y < cell_height {
            buffer.set(x, y, point_chars[i % point_chars.len()]);
        }
    }
}

#[cfg(test)]
mod er_character_column_tests {
    use super::TermRenderer;

    /// `pk` selects the two-character `PK` cell; anything else leaves the key column empty, which
    /// is what `key_cell` returns for `IrAttributeKey::None`.
    fn attr(
        data_type: &str,
        name: &str,
        pk: bool,
        comment: Option<&str>,
    ) -> fm_core::IrEntityAttribute {
        fm_core::IrEntityAttribute {
            data_type: data_type.to_string(),
            name: name.to_string(),
            keys: if pk {
                vec![fm_core::IrAttributeKey::Pk]
            } else {
                Vec::new()
            },
            comment: comment.map(str::to_string),
        }
    }

    /// The widths come from the WIDEST cell in each column across every attribute, which is the
    /// whole reason a skewed entity lays out wider than any single row measures.
    #[test]
    fn columns_take_the_widest_cell_in_each_column() {
        let members = [
            attr("verylongtypename", "a", false, None),
            attr("t", "verylongattributename", true, None),
        ];
        let (offsets, width) = TermRenderer::er_character_columns(&members);
        // type 16, gutter 1, name 21, gutter 1, key 2 = 41 columns.
        assert_eq!(offsets, [0, 17, 39, 42]);
        assert_eq!(width, 41);
    }

    /// An empty column takes no space and no gutter — otherwise every entity without comments
    /// would reserve a comment column and the fits-or-fuse decision would be made on phantom width.
    #[test]
    fn an_empty_column_costs_nothing() {
        let members = [attr("string", "name", false, None)];
        let (offsets, width) = TermRenderer::er_character_columns(&members);
        assert_eq!(offsets[0], 0);
        assert_eq!(
            offsets[1], 7,
            "the name column should follow `string` plus one gutter"
        );
        // No key and no comment, so both later columns sit at the end and add nothing.
        assert_eq!(width, 6 + 1 + 4, "an absent key or comment widened the row");
    }

    /// THE FALLBACK'S ARITHMETIC, which no rendered fixture reaches.
    ///
    /// Narrow glyphs, wide glyphs, long comments and six attributes all FIT the box on this
    /// surface, so the fused branch cannot be exercised through a render — and an untested branch
    /// is exactly what this bead warns against shipping. What the branch keys on is this width
    /// against the box's interior, so the width is what gets tested directly.
    #[test]
    fn a_wide_entity_reports_a_width_that_can_exceed_a_box() {
        let members = [attr(
            &"t".repeat(40),
            &"n".repeat(40),
            true,
            Some(&"c".repeat(40)),
        )];
        let (_offsets, width) = TermRenderer::er_character_columns(&members);
        assert_eq!(width, 40 + 1 + 40 + 1 + 2 + 1 + 40);
        assert!(
            width > 80,
            "a 123-column entity must report more than any ordinary terminal interior"
        );
    }

    /// An entity with no attributes reports no width, so the decision is not made on a stray gutter.
    #[test]
    fn an_entity_with_no_attributes_has_no_width() {
        let (offsets, width) = TermRenderer::er_character_columns(&[]);
        assert_eq!(offsets, [0, 0, 0, 0]);
        assert_eq!(width, 0);
    }

    #[test]
    fn unicode_columns_measure_wide_and_combining_graphemes() {
        let members = [
            attr("界面", "e\u{301}", true, Some("👩🏽‍💻")),
            attr("t", "用户", false, None),
        ];
        let (offsets, width) = TermRenderer::er_character_columns(&members);
        assert_eq!(offsets, [0, 5, 10, 13]);
        assert_eq!(width, 15);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fm_core::{
        DiagramType, GanttDate, IrEdge, IrEndpoint, IrGanttMeta, IrGanttSection, IrGanttTask,
        IrLabel, IrLabelId, IrNode, IrNodeId,
    };
    use fm_layout::{
        LayoutActivationBar, LayoutClusterBox, LayoutExtensions, LayoutNodeBox, LayoutRect,
        LayoutStats,
    };

    #[test]
    fn terminal_xy_bar_values_require_show_data_label_and_label_fidelity() {
        let config = TermRenderConfig {
            fidelity_override: Some(fm_core::MermaidFidelity::Rich),
            max_width: 180,
            max_height: 60,
            ..Default::default()
        };
        for orientation in ["", " horizontal"] {
            let body = format!(
                "xychart-beta{orientation}\nx-axis [A, B]\ny-axis -100 --> 100\n\
                 bar [-73, 37]\nline [-13, 59]\n",
            );
            for (settings, visible) in [
                ("{}", false),
                (r#"{"showDataLabelOutsideBar":true}"#, false),
                (r#"{"showDataLabel":true}"#, true),
                (
                    r#"{"showDataLabel":true,"showDataLabelOutsideBar":true}"#,
                    true,
                ),
            ] {
                let source = format!("%%{{init: {{\"xyChart\":{settings}}}}}%%\n{body}");
                let parsed = fm_parser::parse(&source);
                assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
                let output = render_diagram_with_config(&parsed.ir, &config, 180, 60).output;
                assert_eq!(output.contains("-73"), visible, "{source}\n{output}");
                assert_eq!(output.contains("37"), visible, "{source}\n{output}");
                assert!(!output.contains("-13"));
                let outline = TermRenderConfig {
                    fidelity_override: Some(fm_core::MermaidFidelity::Outline),
                    ..config.clone()
                };
                let output = render_diagram_with_config(&parsed.ir, &outline, 180, 60).output;
                assert!(!output.contains("-73"));
            }
        }
    }

    #[test]
    fn terminal_origin_keeps_left_state_and_class_notes_in_every_mode() {
        for source in [
            "stateDiagram-v2\nFirst --> Last\nnote left of First: LEFTNOTE\n",
            "classDiagram\ndirection LR\nFirst --> Last\nnote for First \"LEFTNOTE\"\n",
        ] {
            let parsed = fm_parser::parse(source);
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
            let ir = parsed.ir;
            let layout = layout_diagram(&ir);
            let original = layout.clone();
            let note = &layout.extensions.state_notes[0];
            assert!(
                note.bounds.x < 0.0,
                "fixture must put its note left of zero"
            );
            assert!(layout.bounds.x < 0.0);
            let target = &layout.nodes[note.node_index];
            assert!(note.bounds.x + note.bounds.width < target.bounds.x);
            let mut without_note = layout.clone();
            without_note.extensions.state_notes.clear();

            for fidelity in [
                fm_core::MermaidFidelity::Outline,
                fm_core::MermaidFidelity::Compact,
                fm_core::MermaidFidelity::Normal,
                fm_core::MermaidFidelity::Rich,
            ] {
                for mode in [
                    MermaidRenderMode::CellOnly,
                    MermaidRenderMode::Block,
                    MermaidRenderMode::HalfBlock,
                    MermaidRenderMode::Braille,
                ] {
                    let config = TermRenderConfig {
                        tier: match fidelity {
                            fm_core::MermaidFidelity::Outline
                            | fm_core::MermaidFidelity::Compact => MermaidTier::Compact,
                            fm_core::MermaidFidelity::Normal => MermaidTier::Normal,
                            fm_core::MermaidFidelity::Rich => MermaidTier::Rich,
                        },
                        fidelity_override: Some(fidelity),
                        render_mode: mode,
                        max_width: 240,
                        max_height: 120,
                        ..Default::default()
                    };
                    let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 240, 120));
                    let result = renderer.render_layout(&ir, &layout);
                    let control = renderer.render_layout(&ir, &without_note);
                    assert_ne!(
                        result.output, control.output,
                        "{fidelity:?}/{mode:?} lost the note's geometry: {}",
                        result.output
                    );
                    assert_eq!(result.occluded_node_count, 0, "{}", result.output);
                    assert_eq!(
                        renderer.map_layout_point_to_cells(
                            &layout,
                            ir.direction,
                            fm_layout::LayoutPoint {
                                x: layout.bounds.x,
                                y: layout.bounds.y,
                            },
                        ),
                        (config.padding, config.padding)
                    );
                    if fidelity == fm_core::MermaidFidelity::Outline {
                        assert!(!result.output.contains("LEFTNOTE"));
                        continue;
                    }
                    assert_eq!(
                        result.output.matches("LEFTNOTE").count(),
                        1,
                        "{fidelity:?}/{mode:?} lost or duplicated a note: {}",
                        result.output
                    );
                    assert!(result.output.contains("First"), "{}", result.output);
                    assert!(result.output.contains("Last"), "{}", result.output);
                    let (note_x, note_y) = renderer.map_layout_point_to_cells(
                        &layout,
                        ir.direction,
                        fm_layout::LayoutPoint {
                            x: note.bounds.x,
                            y: note.bounds.y,
                        },
                    );
                    let row = result.output.lines().nth(note_y).unwrap();
                    let label = row.find("LEFTNOTE").unwrap_or_else(|| {
                        panic!("{fidelity:?}/{mode:?} moved the note off its own box: {row}")
                    });
                    assert_eq!(row[..label].width(), note_x + 1);
                    let (target_x, _) = renderer.map_layout_point_to_cells(
                        &layout,
                        ir.direction,
                        fm_layout::LayoutPoint {
                            x: target.bounds.x,
                            y: target.bounds.y,
                        },
                    );
                    assert!(note_x + 1 + "LEFTNOTE".len() <= target_x);
                    assert!(result.output.lines().all(|row| row.width() <= result.width));
                }
            }
            assert_eq!(
                layout, original,
                "rendering must not move the caller's layout"
            );
        }
    }

    #[test]
    fn terminal_origin_preserves_graph_geometry_and_offscreen_clipping_after_translation() {
        let mut ir = sample_ir();
        ir.edges[0].arrow = ArrowType::Line;
        let base = DiagramLayout {
            nodes: Vec::new(),
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: vec![terminal_edge_test_path(&[(-24.0, 16.0), (88.0, 48.0)])],
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 64.0,
                height: 64.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions::default(),
            dirty_regions: Vec::new(),
        };
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Braille,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                show_labels: false,
                padding: 0,
                ..TermRenderConfig::rich()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 40));
            let expected = renderer.render_layout(&ir, &base);
            assert!(
                expected
                    .output
                    .lines()
                    .flat_map(str::chars)
                    .any(|cell| !blank_terminal_cell(cell))
            );
            for (dx, dy) in [(128.0, 64.0), (-128.0, -64.0), (-32.0, 96.0)] {
                let mut translated = base.clone();
                translated.bounds.x += dx;
                translated.bounds.y += dy;
                for point in &mut translated.edges[0].points {
                    point.x += dx;
                    point.y += dy;
                }
                let original = translated.clone();
                let rendered = renderer.render_layout(&ir, &translated);
                assert_eq!(
                    rendered.output, expected.output,
                    "{mode:?} moved/clamped a connector at origin ({dx}, {dy})"
                );
                assert_eq!(
                    (rendered.width, rendered.height),
                    (expected.width, expected.height)
                );
                assert_eq!(translated, original);

                // This segment never enters the view rectangle: clamping its two endpoints
                // before rasterization would invent a diagonal inside the terminal instead.
                translated.edges[0] =
                    terminal_edge_test_path(&[(dx - 24.0, dy + 8.0), (dx + 8.0, dy - 24.0)]);
                let outside = renderer.render_layout(&ir, &translated);
                assert!(
                    outside
                        .output
                        .lines()
                        .flat_map(str::chars)
                        .all(blank_terminal_cell),
                    "{mode:?} fabricated an offscreen connector: {}",
                    outside.output
                );
            }
        }
    }

    /// A class declaring a stereotype and NO members must still show it here (bd-d48wi).
    ///
    /// The terminal shared the defect with the SVG and canvas backends: all three gated the whole
    /// compartment stack on having at least one member, so a marker interface — idiomatic mermaid,
    /// and gated in the pinned incumbent on `annotations.length > 0` with no member requirement —
    /// printed as a bare box with its annotation silently dropped.
    ///
    /// Asserted on this backend separately because agreement between SVG and canvas cannot speak
    /// for it: the terminal draws into a character grid and clips on its own rules, so a fix that
    /// works in two vector backends can still be invisible in the third.
    #[test]
    fn a_class_with_only_a_stereotype_still_shows_it_in_the_terminal() {
        let source = format!(
            "classDiagram\n  class Shape {{\n    {}interface{}\n  }}\n",
            "<<", ">>"
        );
        let ir = fm_parser::parse(&source).ir;

        // CONTROL ON THE PARSE, or a dropped stereotype and an unparsed one look identical below.
        let meta = ir
            .nodes
            .iter()
            .find_map(|node| node.class_meta.as_deref())
            .expect("CONTROL FAILED: no class metadata parsed");
        assert!(
            meta.stereotype.is_some() && meta.attributes.is_empty() && meta.methods.is_empty(),
            "CONTROL FAILED: fixture is not a memberless class carrying a stereotype"
        );

        let out = crate::render_term(&ir);
        // ⚠️ THE EXPECTED SPELLING MOVED, ON THE INCUMBENT'S AUTHORITY. This asserted the ASCII
        // `<<interface>>` the author types. mermaid 11.15.0 draws the UML guillemets it stands for
        // — `«interface»` — measured in Chromium 151 against the pinned bundle. The assertion's
        // INTENT is unchanged and is the reason it exists: the terminal must not DROP the
        // stereotype. Only the string it is drawn as is corrected, and it is still a literal so
        // this backend keeps pinning the spelling rather than deferring to the mapping under test.
        //
        // Note this is class-diagram-specific: C4 (`<<person>>`) and requirement (`<<Element>>`)
        // keep the ASCII angles upstream, and they build those strings on their own paths.
        assert!(
            out.contains("«interface»"),
            "the terminal dropped the stereotype for a memberless class:\n{out}"
        );
        // The name must survive alongside it, not be replaced by it.
        assert!(
            out.contains("Shape"),
            "the class name was lost when the stereotype was drawn:\n{out}"
        );
    }

    #[test]
    fn generic_class_headers_reach_the_terminal_with_and_without_members() {
        for members in ["", "  A : +go()\n"] {
            let source = format!("classDiagram\n  class A~T~[\"Repository\"]\n{members}");
            let ir = fm_parser::parse(&source).ir;
            let meta = ir.nodes[0]
                .class_meta
                .as_deref()
                .expect("generic class metadata");
            assert_eq!(meta.generics, ["T"]);
            assert_eq!(meta.methods.len(), usize::from(!members.is_empty()));

            let out = crate::render_term(&ir);
            assert!(
                out.contains("Repository<T>"),
                "the terminal lost the declared generic heading:\n{out}"
            );
            if !members.is_empty() {
                assert!(
                    out.contains("+go()"),
                    "the class member was lost when its generic heading was drawn:\n{out}"
                );
            }
        }
    }

    #[test]
    fn sankey_all_terminal_modes_keep_names_and_full_throughput() {
        let ir =
            fm_parser::parse("sankey-beta\nSource,Hub,1200.5\nHub,Left,400.25\nHub,Right,34.75\n")
                .ir;
        assert_eq!(ir.nodes.len(), 4);
        assert_eq!(ir.edges.len(), 3);
        let layout = layout_diagram(&ir);
        for tier in [MermaidTier::Compact, MermaidTier::Normal, MermaidTier::Rich] {
            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::Braille,
                MermaidRenderMode::Block,
                MermaidRenderMode::HalfBlock,
            ] {
                let config = TermRenderConfig {
                    tier,
                    render_mode: mode,
                    max_width: 220,
                    max_height: 80,
                    ..TermRenderConfig::rich()
                };
                let result =
                    crate::render_term_with_layout_and_config(&ir, &layout, &config, 220, 80);
                for name in ["Source", "Hub", "Left", "Right"] {
                    assert_eq!(
                        result.output.matches(name).count(),
                        1,
                        "{tier:?}/{mode:?} lost or duplicated {name}:\n{}",
                        result.output
                    );
                }
                // Hub's throughput is max(in, out), not 1635.5 (their sum) or 435 (out).
                // Values occur on cards only, never again as generic edge captions.
                assert_eq!(
                    result.output.matches("1200.5").count(),
                    2,
                    "{}",
                    result.output
                );
                assert_eq!(
                    result.output.matches("400.25").count(),
                    1,
                    "{}",
                    result.output
                );
                assert_eq!(
                    result.output.matches("34.75").count(),
                    1,
                    "{}",
                    result.output
                );
                assert!(!result.output.contains("1635.5"));
                assert_eq!(
                    result.output,
                    crate::render_term_with_layout_and_config(&ir, &layout, &config, 220, 80,)
                        .output
                );
                assert_eq!(
                    result.render_mode,
                    if tier == MermaidTier::Compact {
                        MermaidRenderMode::CellOnly
                    } else {
                        mode
                    }
                );
                assert_eq!((result.node_count, result.edge_count), (4, 3));
                assert_eq!(result.occluded_node_count, 0);
            }
        }

        let config = TermRenderConfig {
            max_label_chars: 3,
            max_label_lines: 1,
            max_width: 220,
            max_height: 80,
            ..TermRenderConfig::compact()
        };
        let result = crate::render_term_with_layout_and_config(&ir, &layout, &config, 220, 80);
        assert_eq!(
            result.output.matches("1200.5").count(),
            2,
            "{}",
            result.output
        );
        assert_eq!(
            result.output.matches("400.25").count(),
            1,
            "{}",
            result.output
        );
        assert_eq!(
            result.output.matches("34.75").count(),
            1,
            "{}",
            result.output
        );
    }

    #[test]
    fn sankey_raster_preserves_quantity_ratios_and_anisotropic_widths() {
        let ir = fm_parser::parse("sankey-beta\nA,B,100\nA,C,25\n").ir;
        let layout = layout_diagram(&ir);
        let widest = fm_layout::sankey_widest_flow(&ir);
        let mut path = layout.edges[0].clone();
        path.points = vec![
            fm_layout::LayoutPoint { x: 20.0, y: 30.0 },
            fm_layout::LayoutPoint { x: 140.0, y: 30.0 },
        ]
        .into();
        let widths: Vec<_> = ir
            .edges
            .iter()
            .map(|edge| fm_layout::sankey_flow_stroke_width(&ir, Some(edge), widest).unwrap())
            .collect();
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let mut thickness = Vec::new();
            for width in &widths {
                let mut canvas = Canvas::new(160, 80, mode);
                raster_sankey_edge(&mut canvas, &ir, &path, *width, (1.0, 1.0), (0.0, 0.0));
                thickness.push(
                    (0..canvas.pixel_dimensions().1)
                        .filter(|&y| canvas.get_pixel(80, y))
                        .count(),
                );
            }
            assert_eq!(thickness, [24, 6], "{mode:?} changed a 4:1 flow ratio");
        }

        let mut canvas = Canvas::new(100, 100, MermaidRenderMode::CellOnly);
        raster_sankey_edge(&mut canvas, &ir, &path, 24.0, (0.5, 2.0), (0.0, 0.0));
        assert_eq!((0..100).filter(|&y| canvas.get_pixel(40, y)).count(), 48);
        path.points = vec![
            fm_layout::LayoutPoint { x: 80.0, y: 10.0 },
            fm_layout::LayoutPoint { x: 80.0, y: 40.0 },
        ]
        .into();
        let mut vertical = Canvas::new(100, 100, MermaidRenderMode::CellOnly);
        raster_sankey_edge(&mut vertical, &ir, &path, 24.0, (0.5, 2.0), (0.0, 0.0));
        assert_eq!((0..100).filter(|&x| vertical.get_pixel(x, 50)).count(), 12);
    }

    #[test]
    fn sankey_public_render_keeps_wide_and_narrow_flows_distinct() {
        let ir = fm_parser::parse("sankey-beta\nA,B,100\nA,C,25\n").ir;
        let mut layout = layout_diagram(&ir);
        layout.bounds = fm_layout::LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 640.0,
            height: 400.0,
        };
        layout.nodes.clear();
        for (edge, y) in layout.edges.iter_mut().zip([80.0, 240.0]) {
            edge.points = vec![
                fm_layout::LayoutPoint { x: 40.0, y },
                fm_layout::LayoutPoint { x: 600.0, y },
            ]
            .into();
        }
        let config = TermRenderConfig {
            render_mode: MermaidRenderMode::CellOnly,
            max_width: 160,
            max_height: 100,
            padding: 0,
            show_labels: false,
            ..TermRenderConfig::rich()
        };
        let result = crate::render_term_with_layout_and_config(&ir, &layout, &config, 160, 100);
        let middle_column: Vec<_> = result
            .output
            .lines()
            .map(|line| line.chars().nth(80))
            .collect();
        let ink = |rows: &[Option<char>]| rows.iter().filter(|cell| **cell == Some('█')).count();
        assert_eq!(ink(&middle_column[..40]), 6);
        assert_eq!(ink(&middle_column[40..]), 2);
    }

    #[test]
    fn sankey_raster_uses_shared_cubic_controls_and_respects_linear_override() {
        let mut ir = fm_parser::parse("sankey-beta\nA,B,1\n").ir;
        let mut path = layout_diagram(&ir).edges[0].clone();
        path.points = vec![
            fm_layout::LayoutPoint { x: 10.0, y: 10.0 },
            fm_layout::LayoutPoint {
                x: 120.0_f32.mul_add(0.45, 10.0),
                y: 10.0,
            },
            fm_layout::LayoutPoint {
                x: 120.0_f32.mul_add(0.55, 10.0),
                y: 70.0,
            },
            fm_layout::LayoutPoint { x: 130.0, y: 70.0 },
        ]
        .into();
        let mut curve = Canvas::new(150, 90, MermaidRenderMode::CellOnly);
        raster_sankey_edge(&mut curve, &ir, &path, 1.5, (1.0, 1.0), (0.0, 0.0));
        // Independent cubic evaluation at t=1/4 gives (43.9375, 19.375). The control
        // polygon instead runs horizontally through (44, 10); only the curve belongs here.
        assert!(curve.get_pixel(43, 19));
        assert!(!curve.get_pixel(43, 10));
        assert!(!curve.get_pixel(63, 10));

        ir.meta.edge_routing = Some(fm_core::MermaidEdgeRoutingHint::Orthogonal);
        let mut linear = Canvas::new(150, 90, MermaidRenderMode::CellOnly);
        raster_sankey_edge(&mut linear, &ir, &path, 1.5, (1.0, 1.0), (0.0, 0.0));
        assert!(linear.get_pixel(43, 10));
        assert!(!linear.get_pixel(43, 19));
    }

    #[test]
    fn sankey_raster_clips_extreme_routes_and_rejects_nonfinite_geometry() {
        let ir = fm_parser::parse("sankey-beta\nA,B,1\n").ir;
        let mut path = layout_diagram(&ir).edges[0].clone();
        path.points = vec![
            fm_layout::LayoutPoint {
                x: -f32::MAX,
                y: 5.0,
            },
            fm_layout::LayoutPoint {
                x: f32::MAX,
                y: 5.0,
            },
        ]
        .into();
        let mut canvas = Canvas::new(12, 10, MermaidRenderMode::CellOnly);
        raster_sankey_edge(&mut canvas, &ir, &path, 2.0, (1.0, 1.0), (0.0, 0.0));
        assert!((0..12).all(|x| canvas.get_pixel(x, 5)));
        assert!((0..12).all(|x| !canvas.get_pixel(x, 0)));

        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            path.points[0].x = value;
            let mut canvas = Canvas::new(12, 10, MermaidRenderMode::CellOnly);
            raster_sankey_edge(&mut canvas, &ir, &path, 2.0, (1.0, 1.0), (0.0, 0.0));
            assert!((0..10).all(|y| (0..12).all(|x| !canvas.get_pixel(x, y))));
        }

        let mut layout = layout_diagram(&ir);
        layout.nodes.clear();
        layout.bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 160.0,
            height: 80.0,
        };
        // A marker outside the frame must neither saturate onto its nearest border nor
        // overflow when padding is added to an enormous finite projected coordinate.
        for (from, to) in [(-f32::MAX, -f32::MAX / 2.0), (f32::MAX / 2.0, f32::MAX)] {
            layout.edges[0].points = vec![
                fm_layout::LayoutPoint { x: from, y: 5.0 },
                fm_layout::LayoutPoint { x: to, y: 5.0 },
            ]
            .into();
            let result = crate::render_term_with_layout_and_config(
                &ir,
                &layout,
                &TermRenderConfig::rich(),
                100,
                50,
            );
            assert!(result.output.chars().all(char::is_whitespace));
        }
    }

    #[test]
    fn sankey_outline_tiny_viewports_and_invalid_values_remain_bounded() {
        let ir = fm_parser::parse("sankey-beta\nAlpha,Beta,3\nBeta,Gamma,2\nGamma,Alpha,1\n").ir;
        let layout = layout_diagram(&ir);
        let config = TermRenderConfig {
            max_width: 160,
            max_height: 60,
            ..TermRenderConfig::outline()
        };
        let result = crate::render_term_with_layout_and_config(&ir, &layout, &config, 160, 60);
        assert!(!result.output.chars().any(char::is_alphanumeric));
        assert!(
            result
                .output
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .count()
                > 20
        );
        for (cols, rows) in [(0, 0), (0, 4), (4, 0), (1, 1), (8, 4), (20, 8)] {
            for mode in [MermaidRenderMode::CellOnly, MermaidRenderMode::Braille] {
                let config = TermRenderConfig {
                    render_mode: mode,
                    ..TermRenderConfig::rich()
                };
                let result =
                    crate::render_term_with_layout_and_config(&ir, &layout, &config, cols, rows);
                assert!(result.width <= cols && result.height <= rows);
                assert!(result.output.lines().count() <= rows);
                assert!(result.output.lines().all(|line| line.width() <= cols));
            }
        }

        for value in ["0", "-3", "NaN", "inf", "1e400"] {
            let mut invalid = ir.clone();
            for edge in &invalid.edges {
                invalid.labels[edge.label.unwrap().0].text = value.to_owned();
            }
            let result = crate::render_term_with_layout_and_config(
                &invalid,
                &layout,
                &TermRenderConfig::rich(),
                160,
                60,
            );
            for name in ["Alpha", "Beta", "Gamma"] {
                assert!(result.output.contains(name), "{value}:\n{}", result.output);
            }
            assert!(!result.output.chars().any(|ch| ch.is_ascii_digit()));
            assert!(!result.output.contains("NaN") && !result.output.contains("inf"));
        }
    }

    #[test]
    fn sankey_unicode_captions_use_display_columns() {
        let ir = fm_parser::parse("sankey-beta\n東京,é,12345\n").ir;
        let config = TermRenderConfig {
            max_width: 100,
            max_height: 50,
            ..TermRenderConfig::rich()
        };
        let result = crate::render_term_with_config(&ir, &config, 100, 50);
        assert!(result.output.contains("東京"));
        assert!(result.output.contains("é"));
        assert_eq!(result.output.matches("12345").count(), 2);
        assert!(
            result
                .output
                .lines()
                .all(|line| line.width() <= result.width)
        );
    }

    #[test]
    fn sankey_throughput_survives_a_sum_larger_than_f32() {
        // Each branch is 2^127 (finite f32/f64); the hub's total is 2^128 (overflows f32).
        // Extreme magnitudes (>= 1e15) format in bounded scientific notation, and sums
        // exceeding f64::MAX (1e308 + 1e308 = 2e308) stay finite rather than displaying `inf`.
        let branch = "170141183460469231731687303715884105728";
        let ir = fm_parser::parse(&format!(
            "sankey-beta\nHub,Left,{branch}\nHub,Right,{branch}\n"
        ))
        .ir;
        for mode in [MermaidRenderMode::CellOnly, MermaidRenderMode::Braille] {
            let config = TermRenderConfig {
                render_mode: mode,
                max_width: 240,
                max_height: 80,
                ..TermRenderConfig::rich()
            };
            let result = crate::render_term_with_config(&ir, &config, 240, 80);
            assert_eq!(
                result.output.matches("3.402824e38").count(),
                1,
                "{}",
                result.output
            );
            assert_eq!(
                result.output.matches("1.701412e38").count(),
                2,
                "{}",
                result.output
            );
            assert!(!result.output.contains("inf") && !result.output.contains("NaN"));
        }

        let ir_f64_overflow = fm_parser::parse("sankey-beta\nHub,Left,1e308\nHub,Right,1e308\n").ir;
        let result = crate::render_term_with_config(
            &ir_f64_overflow,
            &TermRenderConfig {
                render_mode: MermaidRenderMode::CellOnly,
                max_width: 240,
                max_height: 80,
                ..TermRenderConfig::rich()
            },
            240,
            80,
        );
        assert_eq!(
            result.output.matches("2e308").count(),
            1,
            "{}",
            result.output
        );
        assert!(!result.output.contains("inf") && !result.output.contains("NaN"));
    }

    #[test]
    fn pie_cell_raster_preserves_clockwise_quadrants_and_proportions() {
        let config = TermRenderConfig {
            tier: MermaidTier::Compact,
            render_mode: MermaidRenderMode::CellOnly,
            show_labels: false,
            padding: 0,
            max_width: 160,
            max_height: 80,
            ..TermRenderConfig::default()
        };
        let ir = fm_parser::parse("pie\n\"A\":1\n\"B\":1\n\"C\":1\n\"D\":1").ir;
        let result = crate::render_term_with_config(&ir, &config, 160, 80);
        let mut counts = [0_usize; 4];
        let mut centers = [(0_usize, 0_usize); 4];
        for (row, line) in result.output.lines().enumerate() {
            for (column, ch) in line.chars().enumerate() {
                if let Some(index) = ['#', '*', '@', '+'].iter().position(|&mark| mark == ch) {
                    counts[index] += 1;
                    centers[index].0 += column;
                    centers[index].1 += row;
                }
            }
        }
        assert!(counts.iter().all(|&count| count > 100), "{counts:?}");
        assert!(
            counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 2,
            "{counts:?}"
        );
        for (index, &(x, y)) in centers.iter().enumerate() {
            let right = x / counts[index] >= result.width / 2;
            let bottom = y / counts[index] >= result.height / 2;
            assert_eq!(
                (right, bottom),
                [(true, false), (true, true), (false, true), (false, false)][index]
            );
        }

        let ir = fm_parser::parse("pie\n\"A\":1\n\"B\":2\n\"C\":3").ir;
        let result = crate::render_term_with_config(&ir, &config, 160, 80);
        let counts = ['#', '*', '@'].map(|mark| result.output.matches(mark).count());
        let total = counts.iter().sum::<usize>() as f64;
        for (count, fraction) in counts.into_iter().zip([1.0 / 6.0, 2.0 / 6.0, 3.0 / 6.0]) {
            assert!(
                (count as f64 / total - fraction).abs() < 0.02,
                "pie lost its authored ratios"
            );
        }
    }

    #[test]
    fn pie_all_modes_draw_sectors_legend_values_and_one_title() {
        let ir = fm_parser::parse(
            "pie showData title Allocation\n\"Alpha\":2\n\"Beta\":2\n\"Gamma\":2\n\"Delta\":2",
        )
        .ir;
        for tier in [MermaidTier::Compact, MermaidTier::Normal, MermaidTier::Rich] {
            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::Braille,
                MermaidRenderMode::Block,
                MermaidRenderMode::HalfBlock,
            ] {
                let config = TermRenderConfig {
                    tier,
                    render_mode: mode,
                    max_width: 160,
                    max_height: 60,
                    ..TermRenderConfig::rich()
                };
                let result = crate::render_term_with_config(&ir, &config, 160, 60);
                assert_eq!(
                    result.output.matches("Allocation").count(),
                    1,
                    "{tier:?}/{mode:?}"
                );
                for label in ["Alpha", "Beta", "Gamma", "Delta"] {
                    assert!(
                        result.output.contains(label),
                        "{tier:?}/{mode:?}: {label}\n{}",
                        result.output
                    );
                }
                assert_eq!(result.output.matches("25% [2]").count(), 4);
                for mark in ['#', '*', '@', '+'] {
                    assert!(
                        result.output.matches(mark).count() >= 2,
                        "slice {mark} has a legend but no sector: {tier:?}/{mode:?}\n{}",
                        result.output
                    );
                }
                let effective = if tier == MermaidTier::Compact {
                    MermaidRenderMode::CellOnly
                } else {
                    mode
                };
                assert_eq!(result.render_mode, effective);
                if effective == MermaidRenderMode::Braille {
                    assert!(
                        result
                            .output
                            .chars()
                            .any(|ch| ('\u{2801}'..='\u{28ff}').contains(&ch))
                    );
                }
                assert_eq!(result.occluded_node_count, 0);
                assert_eq!(
                    result.output,
                    crate::render_term_with_config(&ir, &config, 160, 60).output
                );
            }
        }
    }

    #[test]
    fn pie_precise_values_and_percentage_rounding_match_graphical_output() {
        for (source, expected) in [
            (
                "pie showData\n\"A\": 16777217\n\"B\": 16777217\n",
                vec!["50% [16777217] A", "50% [16777217] B"],
            ),
            (
                "pie showData\n\"A\": 1e308\n\"B\": 1e308\n",
                vec!["50% [1e308] A", "50% [1e308] B"],
            ),
            (
                "pie showData\n\"A\": 5e-324\n\"B\": 5e-324\n",
                vec!["50% [5e-324] A", "50% [5e-324] B"],
            ),
            (
                "pie showData\n\"A\": 18\n\"B\": 1\n\"C\": 21\n",
                vec!["45% [18] A", "3% [1] B", "53% [21] C"],
            ),
            (
                "pie showData\n\"A\": 0.49999999999999994\n\"B\": 99.5\n",
                vec!["0% [0.49999999999999994] A", "100% [99.5] B"],
            ),
        ] {
            let parsed = fm_parser::parse(source);
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
            for render_mode in [MermaidRenderMode::CellOnly, MermaidRenderMode::Braille] {
                let config = TermRenderConfig {
                    render_mode,
                    max_width: 200,
                    max_height: 60,
                    ..TermRenderConfig::rich()
                };
                let result = crate::render_term_with_config(&parsed.ir, &config, 200, 60);
                for label in &expected {
                    assert!(
                        result.output.contains(label),
                        "{render_mode:?}: {label}\n{}",
                        result.output
                    );
                }
                assert_eq!(result.occluded_node_count, 0);
            }
        }
    }

    #[test]
    fn pie_zero_invalid_and_extreme_values_do_not_invent_or_lose_area() {
        let mut ir = fm_parser::parse("pie\n\"A\":1\n\"B\":1\n\"C\":1\n\"D\":1").ir;
        let layout = layout_diagram(&ir);
        let config = TermRenderConfig {
            show_labels: false,
            padding: 0,
            ..TermRenderConfig::compact()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        for values in [
            [0.0, 1.0, 0.0, 0.0],
            [f64::NAN, f64::INFINITY, -2.0, 0.0],
            [f64::MAX, f64::MAX, f64::MAX, f64::MAX],
            [1.0e-30, 1.0e-30, 1.0e-30, 1.0e-30],
            [1.0e-300, 1.0e-300, 1.0e-300, 1.0e-300],
            [f64::from_bits(1); 4],
        ] {
            let meta = ir.pie_meta.as_mut().unwrap();
            for (slice, value) in meta.slices.iter_mut().zip(values) {
                slice.value = value;
            }
            let result = renderer.render_pie(&ir, ir.pie_meta.as_ref().unwrap(), &layout, (80, 24));
            let counts = ['#', '*', '@', '+'].map(|mark| result.output.matches(mark).count());
            if values[0] == 0.0 {
                assert_eq!((counts[0], counts[2], counts[3]), (0, 0, 0));
                assert!(counts[1] > 0);
            } else if values[0].is_nan() {
                assert!(
                    result.output.trim().is_empty(),
                    "invalid values created a positive wedge"
                );
            } else {
                assert!(counts.iter().all(|&count| count > 0));
                assert!(
                    counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 2,
                    "{counts:?}"
                );
            }
        }
    }

    #[test]
    fn pie_caps_unicode_captions_and_empty_charts_to_the_viewport() {
        let ir =
            fm_parser::parse("pie showData title 販売\u{1b}[31m\n\"国内🚀\":20\n\"国外\":30").ir;
        let layout = layout_diagram(&ir);
        for (width, height) in [(0, 0), (1, 1), (8, 4), (19, 10), (40, 12), (100, 40)] {
            let result = crate::render_term_with_layout_and_config(
                &ir,
                &layout,
                &TermRenderConfig::rich(),
                width,
                height,
            );
            assert!(result.width <= width && result.height <= height);
            assert!(result.output.lines().count() <= height);
            assert!(
                result.output.lines().all(|line| line.width() <= width),
                "{width}x{height}: {}",
                result.output
            );
            assert!(!result.output.contains('\u{1b}'));
        }
        let empty = fm_parser::parse("pie title Empty").ir;
        let result = crate::render_term_with_config(&empty, &TermRenderConfig::rich(), 80, 24);
        assert_eq!(result.output.matches("Empty").count(), 1);
        assert_eq!(result.occluded_node_count, 0);

        let mut config = TermRenderConfig::rich();
        config.glyph_mode = fm_core::MermaidGlyphMode::Ascii;
        config.max_label_chars = 8;
        let ir = fm_parser::parse("pie title LongTitleForClipping\n\"LongSliceLabel\":1").ir;
        let result = crate::render_term_with_config(&ir, &config, 40, 12);
        assert!(result.output.is_ascii(), "{}", result.output);
        assert_eq!(result.render_mode, MermaidRenderMode::CellOnly);
    }

    #[test]
    fn pie_selection_remains_visible_in_chart_and_legend() {
        let ir = fm_parser::parse("pie\n\"Alpha\":1\n\"Beta\":1").ir;
        for mode in [MermaidRenderMode::CellOnly, MermaidRenderMode::Braille] {
            for show_labels in [false, true] {
                let config = TermRenderConfig {
                    render_mode: mode,
                    show_labels,
                    ..TermRenderConfig::rich()
                };
                let plain = crate::render_term_with_config(&ir, &config, 100, 40);
                let selected = crate::render_term_with_config(
                    &ir,
                    &TermRenderConfig {
                        selected_node: Some(1),
                        ..config
                    },
                    100,
                    40,
                );
                assert_ne!(plain.output, selected.output);
                assert_eq!(
                    selected.output.matches('>').count(),
                    if show_labels { 2 } else { 1 }
                );
                if show_labels {
                    assert!(selected.output.contains(">* 50% Beta"));
                }
                assert_eq!(
                    (plain.width, plain.height),
                    (selected.width, selected.height)
                );
            }
        }
    }

    fn sample_ir() -> MermaidDiagramIr {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.direction = GraphDirection::LR;
        ir.labels.push(IrLabel {
            text: "Start".to_string(),
            ..Default::default()
        });
        ir.labels.push(IrLabel {
            text: "End".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            label: Some(IrLabelId(0)),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            label: Some(IrLabelId(1)),
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            ..Default::default()
        });
        ir
    }

    fn packet_numeric_tokens(output: &str) -> Vec<&str> {
        output
            .split(|ch: char| !ch.is_ascii_digit())
            .filter(|text| !text.is_empty())
            .collect()
    }

    #[test]
    fn packet_bit_offsets_reach_every_terminal_mode() {
        for (source, label, expected_rows) in [
            (
                "packet-beta\n28-70: \"Payload\"\n",
                "Payload",
                vec![vec!["28", "31"], vec!["32", "63"], vec!["64", "70"]],
            ),
            (
                "packet-beta\n31-32: \"F\"\n",
                "F",
                vec![vec!["31"], vec!["32"]],
            ),
        ] {
            let ir = fm_parser::parse(source).ir;
            let layout = layout_diagram(&ir);
            assert_eq!(ir.nodes.len(), 1);
            assert_eq!(
                layout.extensions.packet_field_continuations.len() + 1,
                expected_rows.len()
            );
            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::Braille,
                MermaidRenderMode::Block,
                MermaidRenderMode::HalfBlock,
            ] {
                let config = TermRenderConfig {
                    render_mode: mode,
                    fidelity_override: Some(fm_core::MermaidFidelity::Rich),
                    max_width: 180,
                    max_height: 80,
                    ..TermRenderConfig::rich()
                };
                let result =
                    crate::render_term_with_layout_and_config(&ir, &layout, &config, 180, 80);
                let number_rows: Vec<_> = result
                    .output
                    .lines()
                    .map(packet_numeric_tokens)
                    .filter(|numbers| !numbers.is_empty())
                    .collect();
                assert_eq!(number_rows, expected_rows, "{mode:?}:\n{}", result.output);
                assert_eq!(
                    result.output.matches(label).count(),
                    expected_rows.len(),
                    "{mode:?} lost a field caption:\n{}",
                    result.output
                );
                let scale_rows: Vec<_> = result
                    .output
                    .lines()
                    .enumerate()
                    .filter_map(|(row, text)| {
                        text.chars().any(|ch| ch.is_ascii_digit()).then_some(row)
                    })
                    .collect();
                let caption_rows: Vec<_> = result
                    .output
                    .lines()
                    .enumerate()
                    .filter_map(|(row, text)| text.contains(label).then_some(row))
                    .collect();
                for (scale_row, caption_row) in scale_rows.iter().zip(&caption_rows) {
                    assert!(scale_row < caption_row, "{mode:?}:\n{}", result.output);
                }
                assert_eq!(
                    result.output,
                    crate::render_term_with_layout_and_config(&ir, &layout, &config, 180, 80)
                        .output,
                    "{mode:?} changed the scale across identical renders"
                );
            }
        }
    }

    #[test]
    fn packet_bit_offsets_preserve_dense_numeric_lanes_above_the_first_row() {
        let ir = fm_parser::parse(
            "packet-beta\n4294967290: \"a\"\n4294967291: \"b\"\n4294967292: \"c\"\n",
        )
        .ir;
        let layout = layout_diagram(&ir);
        assert_eq!(ir.nodes.len(), 3);
        let original_bounds = layout.bounds;
        let original_node_bounds: Vec<_> = layout.nodes.iter().map(|node| node.bounds).collect();
        let shared =
            fm_layout::packet_bit_labels(&ir, &layout, &fm_core::FontMetrics::default_metrics());
        assert_eq!(shared.len(), 3);
        assert!(shared.iter().all(|label| label.bounds.y < 0.0));
        assert!(shared.windows(2).any(|pair| pair[0].y != pair[1].y));

        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                fidelity_override: Some(fm_core::MermaidFidelity::Rich),
                max_width: 220,
                max_height: 80,
                ..TermRenderConfig::rich()
            };
            let result = crate::render_term_with_layout_and_config(&ir, &layout, &config, 220, 80);
            let mut numbers = packet_numeric_tokens(&result.output);
            numbers.sort_unstable();
            assert_eq!(
                numbers,
                ["4294967290", "4294967291", "4294967292"],
                "{mode:?} lost a full numeric lane:\n{}",
                result.output
            );
            for label in ["a", "b", "c"] {
                assert_eq!(result.output.matches(label).count(), 1, "{}", result.output);
            }
            let last_scale_row = result
                .output
                .lines()
                .enumerate()
                .filter_map(|(row, text)| text.chars().any(|ch| ch.is_ascii_digit()).then_some(row))
                .last()
                .expect("numeric scale");
            let field_row = result
                .output
                .lines()
                .position(|text| text.contains('a'))
                .expect("field caption");
            assert!(last_scale_row < field_row, "{mode:?}:\n{}", result.output);
        }
        assert_eq!(layout.bounds, original_bounds);
        assert_eq!(
            layout
                .nodes
                .iter()
                .map(|node| node.bounds)
                .collect::<Vec<_>>(),
            original_node_bounds,
            "rendering must not move the caller's layout"
        );
    }

    #[test]
    fn packet_bit_offsets_ignore_caption_limits_and_honor_hidden_labels() {
        let ir = fm_parser::parse("packet-beta\n28-70: \"P\"\n").ir;
        let layout = layout_diagram(&ir);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                fidelity_override: Some(fm_core::MermaidFidelity::Rich),
                max_width: 180,
                max_height: 80,
                max_label_chars: 1,
                max_label_lines: 1,
                ..TermRenderConfig::rich()
            };
            let result = crate::render_term_with_layout_and_config(&ir, &layout, &config, 180, 80);
            assert_eq!(
                packet_numeric_tokens(&result.output),
                ["28", "31", "32", "63", "64", "70"],
                "{mode:?}:\n{}",
                result.output
            );
            assert_eq!(result.output.matches('P').count(), 3);

            for hidden in [
                TermRenderConfig {
                    show_labels: false,
                    ..config.clone()
                },
                TermRenderConfig {
                    fidelity_override: Some(fm_core::MermaidFidelity::Outline),
                    ..config.clone()
                },
            ] {
                let result =
                    crate::render_term_with_layout_and_config(&ir, &layout, &hidden, 180, 80);
                assert!(
                    packet_numeric_tokens(&result.output).is_empty(),
                    "{mode:?} exposed bit offsets with labels hidden:\n{}",
                    result.output
                );
                assert!(!result.output.contains('P'), "{}", result.output);
            }
        }
    }

    #[test]
    fn packet_bit_offsets_remain_whole_and_separate_in_tiny_viewports() {
        let ir = fm_parser::parse(
            "packet-beta\n10: \"A\"\n11: \"B\"\n12: \"C\"\n13: \"D\"\n14: \"E\"\n15: \"F\"\n",
        )
        .ir;
        assert_eq!(ir.nodes.len(), 6);
        let layout = layout_diagram(&ir);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            for (cols, rows) in [(8, 5), (12, 6), (16, 8)] {
                let config = TermRenderConfig {
                    render_mode: mode,
                    fidelity_override: Some(fm_core::MermaidFidelity::Rich),
                    max_width: cols,
                    max_height: rows,
                    ..TermRenderConfig::rich()
                };
                let result =
                    crate::render_term_with_layout_and_config(&ir, &layout, &config, cols, rows);
                assert!(result.width <= cols && result.height <= rows);
                let numbers = packet_numeric_tokens(&result.output);
                assert!(
                    numbers
                        .iter()
                        .all(|number| ["10", "11", "12", "13", "14", "15"].contains(number)),
                    "{mode:?} clipped or joined a bit offset at {cols}x{rows}:\n{}",
                    result.output
                );
                let distinct: std::collections::BTreeSet<_> = numbers.iter().collect();
                assert_eq!(distinct.len(), numbers.len(), "{}", result.output);
            }
        }
    }

    #[test]
    fn packet_bit_offsets_never_clip_long_values_into_different_numbers() {
        let ir = fm_parser::parse("packet-beta\n4294967290: \"P\"\n").ir;
        let layout = layout_diagram(&ir);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                fidelity_override: Some(fm_core::MermaidFidelity::Rich),
                max_width: 8,
                max_height: 5,
                ..TermRenderConfig::rich()
            };
            let result = crate::render_term_with_layout_and_config(&ir, &layout, &config, 8, 5);
            assert!(
                packet_numeric_tokens(&result.output).is_empty(),
                "{mode:?} truncated a ten-digit bit offset to fit eight columns:\n{}",
                result.output
            );
            assert!(result.width <= 8 && result.height <= 5);
        }
    }

    #[test]
    fn renders_simple_diagram() {
        let ir = sample_ir();
        let result = render_diagram(&ir);
        assert_eq!(result.node_count, 2);
        assert_eq!(result.edge_count, 1);
        assert!(!result.output.is_empty());
    }

    #[test]
    fn cell_geometry_uses_the_cga_transform_without_moving_cells() {
        let config = TermRenderConfig {
            padding: 2,
            ..Default::default()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        let point = fm_layout::LayoutPoint { x: 2.5, y: 1.5 };
        let bounds = LayoutRect {
            x: point.x,
            y: point.y,
            width: 3.0,
            height: 2.0,
        };

        // Baseline contract: the cell renderer has always mapped points with x * scale_x and
        // y * scale_y, then added its padding. The CGA rotor plus explicit aspect must preserve
        // that exact cell placement for the anisotropic terminal grid.
        assert_eq!(renderer.point_to_cells(&point, 2.0, 4.0), (7, 8));
        assert_eq!(renderer.bounds_to_cells(&bounds, 2.0, 4.0), (7, 8, 6, 8));
    }

    #[test]
    fn cell_mode_places_uml_markers_on_the_semantic_endpoint() {
        let config = TermRenderConfig {
            tier: MermaidTier::Compact,
            render_mode: MermaidRenderMode::CellOnly,
            padding: 0,
            ..Default::default()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 8, 1));
        let edge_path = LayoutEdgePath {
            edge_index: 0,
            span: Default::default(),
            points: [
                fm_layout::LayoutPoint { x: 1.0, y: 0.0 },
                fm_layout::LayoutPoint { x: 6.0, y: 0.0 },
            ]
            .into_iter()
            .collect(),
            reversed: false,
            is_self_loop: false,
            parallel_offset: 0.0,
            bundle_count: 1,
            bundled: false,
        };

        for (arrow, marker) in [
            (ArrowType::Aggregation, '◇'),
            (ArrowType::Composition, '◆'),
            (ArrowType::Inheritance, '◁'),
            (ArrowType::Lollipop, '○'),
        ] {
            let mut ir = sample_ir();
            ir.edges[0].arrow = arrow;
            let mut buffer = CellBuffer::new(8, 1);
            renderer.render_edge_cell(
                &mut buffer,
                &ir,
                &edge_path,
                1.0,
                1.0,
                &ResolvedDiagramStyles::default(),
            );
            assert_eq!(buffer.cells[1], marker, "{arrow:?} must mark the source");
            assert_eq!(
                buffer.cells[6], renderer.edge_glyphs.line_h,
                "{arrow:?} must not mark the target"
            );
        }

        for (arrow, marker) in [
            (ArrowType::AggregationReverse, '◇'),
            (ArrowType::CompositionReverse, '◆'),
            (ArrowType::InheritanceReverse, '▷'),
            (ArrowType::LollipopReverse, '○'),
        ] {
            let mut ir = sample_ir();
            ir.edges[0].arrow = arrow;
            let mut buffer = CellBuffer::new(8, 1);
            renderer.render_edge_cell(
                &mut buffer,
                &ir,
                &edge_path,
                1.0,
                1.0,
                &ResolvedDiagramStyles::default(),
            );
            assert_eq!(
                buffer.cells[1], renderer.edge_glyphs.line_h,
                "{arrow:?} must not mark the source"
            );
            assert_eq!(buffer.cells[6], marker, "{arrow:?} must mark the target");
        }
    }

    #[test]
    fn terminal_renders_open_and_compound_flowchart_shapes_in_every_mode() {
        let fixture =
            |name| fm_parser::parse(&format!("flowchart TD\nX@{{ shape: {name}, label: X }}")).ir;
        let rect = fixture("rect");
        let store = fixture("datastore");
        let pane = fixture("win-pane");
        assert_eq!(store.nodes[0].shape, NodeShape::DataStore);
        assert_eq!(pane.nodes[0].shape, NodeShape::WindowPane);
        let mut layout = layout_diagram(&rect);
        layout.nodes[0].bounds = fm_layout::LayoutRect {
            x: 12.0,
            y: 12.0,
            width: 112.0,
            height: 64.0,
        };
        layout.bounds = fm_layout::LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 140.0,
            height: 88.0,
        };
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                fidelity_override: Some(fm_core::MermaidFidelity::Rich),
                ..TermRenderConfig::rich()
            };
            let row_widths = |ir| {
                let output =
                    crate::render_term_with_layout_and_config(ir, &layout, &config, 120, 60).output;
                assert!(output.contains('X'), "{mode:?}: {output}");
                output
                    .lines()
                    .map(|line| {
                        line.chars()
                            .filter(|&cell| !blank_terminal_cell(cell) && cell != 'X')
                            .count()
                    })
                    .collect::<Vec<_>>()
            };
            let ordinary = row_widths(&rect);
            let open = row_widths(&store);
            let divided = row_widths(&pane);
            assert_eq!(
                open.iter().filter(|&&width| width > 0).count(),
                2,
                "{mode:?} closed the sides of the data store: {open:?}"
            );
            assert!(ordinary.iter().filter(|&&width| width == 2).count() > 4);
            assert!(
                divided.iter().filter(|&&width| width == 3).count() > 4,
                "{mode:?} lost the interior vertical rule: {divided:?}"
            );
            assert_eq!(
                divided.iter().filter(|&&width| width > 6).count(),
                3,
                "{mode:?} lost the interior horizontal rule: {divided:?}"
            );
        }
    }

    #[test]
    fn compact_paint_paths_keep_node_stroke_weight_and_collapsed_symbols() {
        let config = TermRenderConfig {
            render_mode: MermaidRenderMode::CellOnly,
            glyph_mode: fm_core::MermaidGlyphMode::Ascii,
            show_labels: false,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 40));
        let mut ir = fm_parser::parse("flowchart TD\nX@{ shape: win-pane, label: X }").ir;
        let mut layout = layout_diagram(&ir);
        let node = &mut layout.nodes[0];
        node.bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 100.0,
        };
        let render = |ir: &MermaidDiagramIr, scale: f32| {
            let mut buffer = CellBuffer::new(40, 40);
            renderer.render_node_cell(
                &mut buffer,
                ir,
                node,
                scale,
                scale,
                false,
                &ResolvedDiagramStyles::default(),
            );
            buffer.to_output_string()
        };
        for (width, glyph) in [(1, '.'), (3, ':')] {
            ir.nodes[0].inline_style = Some(Box::new(fm_core::parse_style_string(&format!(
                "stroke-width:{width}px;stroke-dasharray:5"
            ))));
            let output = render(&ir, 0.25);
            let painted: Vec<_> = output.chars().filter(|c| !c.is_whitespace()).collect();
            assert!(painted.len() > 100);
            assert!(painted.iter().all(|&c| c == glyph), "{output}");
        }

        ir.nodes[0].shape = NodeShape::SmallCircle;
        ir.nodes[0].inline_style = None;
        let tiny = render(&ir, 0.035);
        assert_eq!(tiny.trim(), "o");
    }

    #[test]
    fn terminal_edges_keep_direction_in_every_raster_mode_and_graph_direction() {
        for (direction, arrow) in [("LR", '▶'), ("RL", '◀'), ("TD", '▼'), ("BT", '▲')] {
            let mut ir = fm_parser::parse(&format!("flowchart {direction}\nAlpha --> Bravo\n")).ir;
            let layout = layout_diagram(&ir);
            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::Braille,
                MermaidRenderMode::Block,
                MermaidRenderMode::HalfBlock,
            ] {
                let config = TermRenderConfig {
                    render_mode: mode,
                    padding: 2,
                    ..TermRenderConfig::rich()
                };
                ir.edges[0].arrow = ArrowType::Arrow;
                let directed =
                    render_diagram_with_layout_and_config(&ir, &layout, &config, 160, 60);
                assert!(directed.output.contains("Alpha") && directed.output.contains("Bravo"));
                assert!(
                    directed.output.contains(arrow),
                    "{mode:?}/{direction}: {}",
                    directed.output
                );
                ir.edges[0].arrow = ArrowType::Line;
                let plain = render_diagram_with_layout_and_config(&ir, &layout, &config, 160, 60);
                assert!(
                    !plain
                        .output
                        .chars()
                        .any(|ch| matches!(ch, '▶' | '◀' | '▼' | '▲'))
                );
                assert_ne!(directed.output, plain.output);
                let mut feedback = layout.clone();
                feedback.edges[0].reversed = true;
                assert_eq!(
                    plain.output,
                    render_diagram_with_layout_and_config(&ir, &feedback, &config, 160, 60).output,
                    "cycle removal must not restyle an undirected relation"
                );
            }
        }
        let ir = fm_parser::parse("flowchart LR\nAlpha --> Bravo\n").ir;
        let outline = render_diagram_with_config(&ir, &TermRenderConfig::outline(), 120, 40);
        assert!(outline.output.contains('▶'));
        assert!(!outline.output.contains("Alpha") && !outline.output.contains("Bravo"));
    }

    #[test]
    fn terminal_edges_preserve_mixed_uml_and_double_ended_markers() {
        let ir = fm_parser::parse("classDiagram\ndirection LR\nWhole o--* Part\n").ir;
        assert_eq!(ir.edges[0].co_arrow(), Some(ArrowType::CompositionReverse));
        let layout = layout_diagram(&ir);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                ..TermRenderConfig::rich()
            };
            let out = render_diagram_with_layout_and_config(&ir, &layout, &config, 160, 60).output;
            assert!(out.contains("Whole") && out.contains("Part"));
            assert_eq!(out.matches('◇').count(), 1, "{mode:?}: {out}");
            assert_eq!(out.matches('◆').count(), 1, "{mode:?}: {out}");
            let mut flow = fm_parser::parse("flowchart LR\nAlpha --> Bravo\n").ir;
            let mut path = layout_diagram(&flow);
            path.edges[0].reversed = true;
            for (arrow, glyph) in [
                (ArrowType::CircleBoth, '●'),
                (ArrowType::ThickCircleBoth, '●'),
                (ArrowType::CrossBoth, '✕'),
                (ArrowType::DottedCrossBoth, '✕'),
            ] {
                flow.edges[0].arrow = arrow;
                let out =
                    render_diagram_with_layout_and_config(&flow, &path, &config, 160, 60).output;
                assert_eq!(out.matches(glyph).count(), 2, "{mode:?}/{arrow:?}: {out}");
            }
            flow.edges[0].arrow = ArrowType::DoubleArrow;
            let out = render_diagram_with_layout_and_config(&flow, &path, &config, 160, 60).output;
            assert!(out.contains('◀') && out.contains('▶'), "{mode:?}: {out}");
        }
        let ascii = TermRenderConfig {
            glyph_mode: fm_core::MermaidGlyphMode::Ascii,
            show_labels: false,
            ..TermRenderConfig::compact()
        };
        let out = render_diagram_with_layout_and_config(&ir, &layout, &ascii, 160, 60).output;
        assert!(
            out.is_ascii() && out.contains('o') && out.contains('*'),
            "{out}"
        );
    }

    fn terminal_edge_test_path(points: &[(f32, f32)]) -> LayoutEdgePath {
        LayoutEdgePath {
            edge_index: 0,
            span: Default::default(),
            points: points
                .iter()
                .map(|&(x, y)| fm_layout::LayoutPoint { x, y })
                .collect(),
            reversed: false,
            is_self_loop: false,
            parallel_offset: 0.0,
            bundle_count: 1,
            bundled: false,
        }
    }

    #[test]
    fn terminal_connectors_follow_rounded_geometry_and_authored_curve_overrides() {
        let mut ir = fm_parser::parse("flowchart LR\nA e@--- B\ne@{ curve: basis }").ir;
        assert_eq!(ir.edges.len(), 1);
        assert_eq!(
            ir.edges[0].routing(),
            Some(fm_core::MermaidEdgeRoutingHint::Curved)
        );
        // An edge-local curve must take precedence over the diagram's sharp-corner default.
        ir.meta.edge_routing = Some(fm_core::MermaidEdgeRoutingHint::Orthogonal);
        let path = terminal_edge_test_path(&[(4.0, 12.0), (40.0, 12.0), (40.0, 52.0)]);
        let renderer = TermRenderer::new(ResolvedConfig::resolve(
            &TermRenderConfig {
                padding: 0,
                ..TermRenderConfig::rich()
            },
            60,
            60,
        ));
        let mut rounded_cells = CellBuffer::new(60, 60);
        renderer.render_edge_cell(
            &mut rounded_cells,
            &ir,
            &path,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        // The shared elbow trims six units: independently evaluating its quadratic at t=1/2
        // gives (38.5, 13.5), whereas the routing polygon passes through (40, 12).
        assert_ne!(rounded_cells.cells[13 * 60 + 38], ' ');
        assert_eq!(rounded_cells.cells[12 * 60 + 40], ' ');
        assert_ne!(rounded_cells.cells[12 * 60 + 20], ' ');
        assert_ne!(rounded_cells.cells[30 * 60 + 40], ' ');

        let linear = fm_parser::parse("flowchart LR\nA e@--- B\ne@{ curve: step }").ir;
        let mut sharp_cells = CellBuffer::new(60, 60);
        renderer.render_edge_cell(
            &mut sharp_cells,
            &linear,
            &path,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        assert_ne!(sharp_cells.cells[12 * 60 + 40], ' ');
        assert_eq!(sharp_cells.cells[13 * 60 + 38], ' ');

        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let mut rounded = Canvas::new(60, 60, mode);
            renderer.render_edge_canvas(&mut rounded, &ir, &path, 1.0, 1.0, 0, 0);
            assert!(rounded.get_pixel(38, 13), "{mode:?}");
            assert!(!rounded.get_pixel(40, 12), "{mode:?}");
            let mut sharp = Canvas::new(60, 60, mode);
            renderer.render_edge_canvas(&mut sharp, &linear, &path, 1.0, 1.0, 0, 0);
            assert!(sharp.get_pixel(40, 12), "{mode:?}");
            assert!(!sharp.get_pixel(38, 13), "{mode:?}");
        }

        // Specialized sequence messages keep their rectangular self-message route.
        ir.diagram_type = DiagramType::Sequence;
        let mut sequence = CellBuffer::new(60, 60);
        renderer.render_edge_cell(
            &mut sequence,
            &ir,
            &path,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        assert_eq!(sequence.cells, sharp_cells.cells);
    }

    #[test]
    fn terminal_dashes_survive_finely_segmented_routes_and_clipping() {
        let mut ir = sample_ir();
        // Orthogonal/linear overrides retain supplied waypoints, including many one-pixel legs.
        ir.meta.edge_routing = Some(fm_core::MermaidEdgeRoutingHint::Orthogonal);
        let renderer = TermRenderer::new(ResolvedConfig::resolve(
            &TermRenderConfig {
                padding: 0,
                ..TermRenderConfig::rich()
            },
            48,
            48,
        ));
        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            for direction in [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (-1, -1)] {
                let points: Vec<_> = (-32..=112)
                    .map(|step| {
                        (
                            (12 + step * direction.0) as f32,
                            (12 + step * direction.1) as f32,
                        )
                    })
                    .collect();
                let split = terminal_edge_test_path(&points);
                let whole = terminal_edge_test_path(&[points[0], *points.last().unwrap()]);
                for arrow in [ArrowType::DottedLine, ArrowType::ThickLine] {
                    ir.edges[0].arrow = arrow;
                    ir.edges[0].inline_style =
                        Some(Box::new(fm_core::parse_style_string("stroke-dasharray:5")));
                    for scale in [1.0, 0.5] {
                        // Compression creates repeated projected pixels; they must not
                        // restart a vertical dash with the horizontal pixel cadence.
                        let mut segmented = Canvas::new(48, 48, mode);
                        renderer.render_edge_canvas(
                            &mut segmented,
                            &ir,
                            &split,
                            scale,
                            scale,
                            0,
                            0,
                        );
                        let mut uninterrupted = Canvas::new(48, 48, mode);
                        renderer.render_edge_canvas(
                            &mut uninterrupted,
                            &ir,
                            &whole,
                            scale,
                            scale,
                            0,
                            0,
                        );
                        assert_eq!(
                            segmented.render(),
                            uninterrupted.render(),
                            "{mode:?}/{direction:?}/{arrow:?}/{scale}: subdivision changed dashes"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn terminal_curved_routes_reject_nonfinite_points_and_clip_extreme_coordinates() {
        let mut ir = sample_ir();
        let renderer = TermRenderer::new(ResolvedConfig::resolve(
            &TermRenderConfig {
                padding: 0,
                ..TermRenderConfig::rich()
            },
            24,
            24,
        ));
        for routing in [None, Some(fm_core::MermaidEdgeRoutingHint::Orthogonal)] {
            ir.meta.edge_routing = routing;
            for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let path =
                    terminal_edge_test_path(&[(2.0, 4.0), (8.0, 4.0), (invalid, 4.0), (8.0, 12.0)]);
                let mut cells = CellBuffer::new(24, 24);
                renderer.render_edge_cell(
                    &mut cells,
                    &ir,
                    &path,
                    1.0,
                    1.0,
                    &ResolvedDiagramStyles::default(),
                );
                assert!(cells.cells.iter().all(|&cell| cell == ' '));
                assert_eq!(renderer.edge_marker_cells(&ir, &path, 1.0, 1.0), [None; 2]);
                for mode in [
                    MermaidRenderMode::Braille,
                    MermaidRenderMode::Block,
                    MermaidRenderMode::HalfBlock,
                ] {
                    let mut canvas = Canvas::new(24, 24, mode);
                    renderer.render_edge_canvas(&mut canvas, &ir, &path, 1.0, 1.0, 0, 0);
                    assert!(
                        canvas
                            .render()
                            .chars()
                            .all(|ch| ch == '\n' || blank_terminal_cell(ch))
                    );
                }
            }
        }

        ir.meta.edge_routing = None;
        ir.edges[0].arrow = ArrowType::Line;
        let extreme = terminal_edge_test_path(&[(-f32::MAX, 8.0), (16.0, 8.0), (16.0, f32::MAX)]);
        let mut cells = CellBuffer::new(24, 24);
        renderer.render_edge_cell(
            &mut cells,
            &ir,
            &extreme,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        assert_ne!(cells.cells[8 * 24 + 4], ' ');
        assert_ne!(cells.cells[20 * 24 + 16], ' ');
        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let mut canvas = Canvas::new(24, 24, mode);
            renderer.render_edge_canvas(&mut canvas, &ir, &extreme, 1.0, 1.0, 0, 0);
            assert!(canvas.get_pixel(4, 8), "{mode:?}");
            assert!(canvas.get_pixel(16, 20), "{mode:?}");
        }
    }

    #[test]
    fn terminal_uml_realization_and_dotted_relations_keep_their_line_type_in_every_mode() {
        for (dotted, solid, marker) in [
            ("..|>", "--|>", '▷'),
            ("<|..", "<|--", '◁'),
            ("o..", "o--", '◇'),
            ("*..", "*--", '◆'),
            ("()..", "()--", '○'),
            ("o..*", "o--*", '◇'),
        ] {
            let parse = |operator| {
                fm_parser::parse(&format!(
                    "classDiagram\ndirection LR\nAlpha {operator} Bravo\n"
                ))
                .ir
            };
            let dotted_ir = parse(dotted);
            let solid_ir = parse(solid);
            assert_eq!(dotted_ir.edges.len(), 1, "{dotted}");
            assert_eq!(solid_ir.edges.len(), 1, "{solid}");
            assert_eq!(dotted_ir.edges[0].arrow, solid_ir.edges[0].arrow);
            assert_eq!(dotted_ir.edges[0].co_arrow(), solid_ir.edges[0].co_arrow());
            let layout = layout_diagram(&solid_ir);
            for (mode, compact) in [
                (MermaidRenderMode::CellOnly, true),
                (MermaidRenderMode::CellOnly, false),
                (MermaidRenderMode::Braille, false),
                (MermaidRenderMode::Block, false),
                (MermaidRenderMode::HalfBlock, false),
            ] {
                let config = if compact {
                    TermRenderConfig::compact()
                } else {
                    TermRenderConfig {
                        render_mode: mode,
                        fidelity_override: Some(fm_core::MermaidFidelity::Rich),
                        ..TermRenderConfig::rich()
                    }
                };
                let render = |ir| {
                    render_diagram_with_layout_and_config(ir, &layout, &config, 160, 60).output
                };
                let plain = render(&solid_ir);
                let dashed = render(&dotted_ir);
                assert!(plain.contains("Alpha") && plain.contains("Bravo"));
                assert!(dashed.contains("Alpha") && dashed.contains("Bravo"));
                assert!(
                    plain.contains(marker) && dashed.contains(marker),
                    "{dotted}/{mode:?}"
                );
                assert_ne!(
                    dashed, plain,
                    "{dotted} lost its dashed line in {mode:?}/{compact}"
                );
                assert_eq!(
                    dashed,
                    render(&dotted_ir),
                    "terminal output must be deterministic"
                );
            }
        }
    }

    #[test]
    fn terminal_edge_dash_styles_follow_the_shared_cascade_and_validate_intervals() {
        let path = terminal_edge_test_path(&[(4.0, 12.0), (40.0, 12.0)]);
        for (source, expected) in [
            (
                "flowchart LR\nA --> B\nlinkStyle default stroke-dasharray:5",
                EdgeStroke::Dotted,
            ),
            (
                "flowchart LR\nA --> B\nlinkStyle default stroke-dasharray:5\nlinkStyle 0 stroke-dasharray:none",
                EdgeStroke::Solid,
            ),
            (
                "flowchart LR\nA -.-> B\nlinkStyle 0 stroke-dasharray:0 0",
                EdgeStroke::Solid,
            ),
            (
                "flowchart LR\nA e@--> B\nclassDef dashed stroke-dasharray:5\nclass e dashed",
                EdgeStroke::Dotted,
            ),
            (
                "flowchart LR\nA ==> B\nlinkStyle 0 stroke-dasharray:5px 3px",
                EdgeStroke::ThickDotted,
            ),
            (
                "classDiagram\nAlpha ..|> Bravo\nlinkStyle default stroke-dasharray:none",
                EdgeStroke::Dotted,
            ),
        ] {
            let ir = fm_parser::parse(source).ir;
            assert_eq!(ir.edges.len(), 1, "{source}");
            assert_eq!(edge_stroke(&ir, &path), expected, "{source}");
        }

        let mut ir = sample_ir();
        ir.edges[0].arrow = ArrowType::DottedLine;
        for raw in ["none", "NONE", "0", "0px, 0", "5 0"] {
            ir.edges[0].inline_style = Some(Box::new(fm_core::parse_style_string(&format!(
                "stroke-dasharray:{raw}"
            ))));
            assert_eq!(edge_stroke(&ir, &path), EdgeStroke::Solid, "{raw}");
        }
        ir.edges[0].arrow = ArrowType::Line;
        for raw in ["5", "5px 3px", "5px,0,0", "0 5"] {
            ir.edges[0].inline_style = Some(Box::new(fm_core::parse_style_string(&format!(
                "stroke-dasharray:{raw}"
            ))));
            assert_eq!(edge_stroke(&ir, &path), EdgeStroke::Dotted, "{raw}");
        }
        for raw in [
            "", "-1 5", "NaN", "inf", "5 nope", "5pxpx", "5%", ",4", "4,,4", "4,", "4, ,4",
        ] {
            for (arrow, expected) in [
                (ArrowType::Line, EdgeStroke::Solid),
                (ArrowType::DottedLine, EdgeStroke::Dotted),
                (ArrowType::ThickLine, EdgeStroke::Thick),
            ] {
                ir.edges[0].arrow = arrow;
                ir.edges[0].inline_style = Some(Box::new(fm_core::parse_style_string(&format!(
                    "stroke-dasharray:{raw}"
                ))));
                assert_eq!(edge_stroke(&ir, &path), expected, "{raw}/{arrow:?}");
            }
        }
    }

    #[test]
    fn authored_dashes_preserve_thick_shafts_in_cell_and_subcell_output() {
        let mut ir = sample_ir();
        ir.edges[0].inline_style =
            Some(Box::new(fm_core::parse_style_string("stroke-dasharray:5")));
        let path = terminal_edge_test_path(&[(4.0, 12.0), (40.0, 12.0)]);
        let renderer = TermRenderer::new(ResolvedConfig::resolve(
            &TermRenderConfig {
                padding: 0,
                ..TermRenderConfig::rich()
            },
            80,
            24,
        ));
        ir.edges[0].arrow = ArrowType::ThickLine;
        let mut cells = CellBuffer::new(60, 16);
        renderer.render_edge_cell(
            &mut cells,
            &ir,
            &path,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        assert_eq!(cells.cells[12 * 60 + 20], '┉');

        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let mut counts = Vec::new();
            for arrow in [ArrowType::Line, ArrowType::ThickLine] {
                ir.edges[0].arrow = arrow;
                let mut canvas = Canvas::new(60, 16, mode);
                renderer.render_edge_canvas(&mut canvas, &ir, &path, 1.0, 1.0, 0, 0);
                let (width, height) = canvas.pixel_dimensions();
                counts.push(
                    (0..height)
                        .map(|y| (0..width).filter(|&x| canvas.get_pixel(x, y)).count())
                        .sum::<usize>(),
                );
            }
            assert!(counts[0] > 0);
            assert_eq!(counts[1], 3 * counts[0], "{mode:?}: {counts:?}");
        }
    }

    #[test]
    fn terminal_edge_strokes_and_hidden_edges_remain_distinct() {
        let mut ir = sample_ir();
        let path = terminal_edge_test_path(&[(4.0, 12.0), (40.0, 12.0)]);
        let config = TermRenderConfig {
            padding: 0,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        for (arrow, glyph) in [
            (ArrowType::Line, '─'),
            (ArrowType::DottedLine, '┄'),
            (ArrowType::ThickLine, '━'),
        ] {
            ir.edges[0].arrow = arrow;
            let mut buffer = CellBuffer::new(60, 16);
            renderer.render_edge_cell(
                &mut buffer,
                &ir,
                &path,
                1.0,
                1.0,
                &ResolvedDiagramStyles::default(),
            );
            assert_eq!(buffer.cells[12 * 60 + 20], glyph);
        }
        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let mut counts = Vec::new();
            for arrow in [
                ArrowType::DottedLine,
                ArrowType::Line,
                ArrowType::ThickLine,
                ArrowType::Invisible,
            ] {
                ir.edges[0].arrow = arrow;
                let mut canvas = Canvas::new(60, 16, mode);
                renderer.render_edge_canvas(&mut canvas, &ir, &path, 1.0, 1.0, 0, 0);
                let (width, height) = canvas.pixel_dimensions();
                counts.push(
                    (0..height)
                        .map(|y| (0..width).filter(|&x| canvas.get_pixel(x, y)).count())
                        .sum::<usize>(),
                );
            }
            assert!(
                counts[0] > 0 && counts[0] < counts[1] && counts[1] < counts[2],
                "{mode:?}: {counts:?}"
            );
            assert_eq!(counts[3], 0);
        }
        ir.edges[0].arrow = ArrowType::Invisible;
        let mut buffer = CellBuffer::new(60, 16);
        renderer.render_edge_cell(
            &mut buffer,
            &ir,
            &path,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        assert!(buffer.cells.iter().all(|ch| *ch == ' '));
        ir.edges[0].arrow = ArrowType::Arrow;
        let mut bundled = path;
        bundled.bundled = true;
        renderer.render_edge_cell(
            &mut buffer,
            &ir,
            &bundled,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        assert!(buffer.cells.iter().all(|ch| *ch == ' '));
    }

    #[test]
    fn authored_width_and_dash_overrides_match_semantic_weights_in_public_output() {
        let render_source = |source: &str| fm_parser::parse(&format!("flowchart LR\n{source}")).ir;
        for (source, equivalent) in [
            ("A --> B\nlinkStyle default stroke-width:4px", "A ==> B"),
            ("A ==> B\nlinkStyle 0 stroke-width:0.5", "A --> B"),
            (
                "A -.-> B\nlinkStyle 0 stroke-width:3",
                "A ==> B\nlinkStyle 0 stroke-dasharray:4",
            ),
            ("A ==> B\nlinkStyle 0 stroke-width:-1", "A ==> B"),
        ] {
            let styled = render_source(source);
            let expected = render_source(equivalent);
            let layout = layout_diagram(&styled);
            for config in [
                TermRenderConfig::compact(),
                TermRenderConfig {
                    render_mode: MermaidRenderMode::CellOnly,
                    ..TermRenderConfig::rich()
                },
                TermRenderConfig {
                    render_mode: MermaidRenderMode::Block,
                    ..TermRenderConfig::rich()
                },
                TermRenderConfig {
                    render_mode: MermaidRenderMode::HalfBlock,
                    ..TermRenderConfig::rich()
                },
                TermRenderConfig::rich(),
            ] {
                let render = |ir| {
                    render_diagram_with_layout_and_config(ir, &layout, &config, 120, 40).output
                };
                assert_eq!(render(&styled), render(&expected), "{source}/{config:?}");
            }
        }
    }

    #[test]
    fn hidden_stroke_removes_shaft_arrow_and_central_dots_in_every_mode() {
        let (mut ir, layout) = sequence_central_marker_fixture(&[(10.0, 8.0), (50.0, 8.0)]);
        ir.edges[0].extras_mut().sequence_central_connection =
            Some(fm_core::SequenceCentralConnection::Both);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Braille,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                show_labels: false,
                padding: 0,
                ..TermRenderConfig::rich()
            };
            let render = |ir: &MermaidDiagramIr| {
                render_diagram_with_layout_and_config(ir, &layout, &config, 80, 24).output
            };
            ir.edges[0].inline_style = None;
            let has_ink = |output: &str| {
                output
                    .chars()
                    .any(|ch| ch != '\n' && !blank_terminal_cell(ch))
            };
            assert!(has_ink(&render(&ir)), "{mode:?}");
            for style in [
                "stroke:none",
                "stroke:transparent",
                "stroke-width:0px",
                "stroke-opacity:0%",
            ] {
                ir.edges[0].inline_style = Some(Box::new(fm_core::parse_style_string(style)));
                assert!(!has_ink(&render(&ir)), "{style}/{mode:?}");
            }
        }

        let ir =
            fm_parser::parse("flowchart LR\nA -->|message| B\nlinkStyle default stroke:none").ir;
        let config = TermRenderConfig::rich();
        let output =
            render_diagram_with_layout_and_config(&ir, &layout_diagram(&ir), &config, 140, 45)
                .output;
        assert!(
            output.contains("message") && !output.contains('▶'),
            "{output}"
        );
    }

    #[test]
    fn clipped_dashes_keep_the_original_phase_and_diagonal_interpolation() {
        fn reference(canvas: &mut Canvas, from: (isize, isize), to: (isize, isize)) {
            let (dx, dy) = (to.0 - from.0, to.1 - from.1);
            let steps = dx.abs().max(dy.abs());
            let (pw, ph) = canvas.pixel_dimensions();
            let (cw, ch) = canvas.cell_dimensions();
            let pixels_per_cell = if dx.abs() >= dy.abs() {
                pw / cw
            } else {
                ph / ch
            };
            let dash = (pixels_per_cell * 2 - 1).max(3) as isize;
            if steps == 0 {
                canvas.draw_line(from.0, from.1, to.0, to.1);
                return;
            }
            let mut step = 0;
            while step <= steps {
                let end = (step + dash - 1).min(steps);
                canvas.draw_line(
                    from.0 + dx * step / steps,
                    from.1 + dy * step / steps,
                    from.0 + dx * end / steps,
                    from.1 + dy * end / steps,
                );
                step += dash * 2;
            }
        }

        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            for (from, to) in [
                ((-51, 7), (82, 7)),
                ((82, 7), (-51, 7)),
                ((7, -51), (7, 82)),
                ((7, 82), (7, -51)),
                ((-43, -7), (75, 28)),
                ((75, 28), (-43, -7)),
                ((-7, -43), (28, 75)),
                ((28, 75), (-7, -43)),
                ((-43, 28), (75, -7)),
                ((75, -7), (-43, 28)),
                ((-20, -40), (-2, -3)),
                ((3, 3), (3, 3)),
            ] {
                let mut actual = Canvas::new(24, 18, mode);
                let mut expected = actual.clone();
                TermRenderer::draw_dashed_segment(&mut actual, from.0, from.1, to.0, to.1);
                reference(&mut expected, from, to);
                assert_eq!(
                    actual.render(),
                    expected.render(),
                    "{mode:?}: {from:?}->{to:?}"
                );
            }
        }
    }

    #[test]
    fn extreme_dashes_preserve_phase_without_walking_offscreen_distance() {
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            for reverse in [false, true] {
                let mut canvas = Canvas::new(24, 18, mode);
                let (width, height) = canvas.pixel_dimensions();
                let dash = ((width / 24) * 2 - 1).max(3) as u128;
                let (x0, x1) = if reverse {
                    (isize::MAX, isize::MIN)
                } else {
                    (isize::MIN, isize::MAX)
                };
                TermRenderer::draw_dashed_segment(&mut canvas, x0, 2, x1, 2);
                for y in 0..height {
                    for x in 0..width {
                        let step = (x as i128 - x0 as i128).unsigned_abs();
                        assert_eq!(canvas.get_pixel(x, y), y == 2 && step % (dash * 2) < dash);
                    }
                }
            }
        }
    }

    #[test]
    fn cell_connectors_keep_signed_geometry_and_route_masks_agree() {
        let mut ir = sample_ir();
        ir.edges[0].arrow = ArrowType::Line;
        let mut layout = layout_diagram(&ir);
        let config = TermRenderConfig {
            padding: 0,
            ..TermRenderConfig::compact()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 24, 18));
        // Clamping each endpoint separately would fabricate a visible diagonal in the first
        // quadrant, although every point on the original line has x + y = -10.
        let outside = terminal_edge_test_path(&[(-20.0, 10.0), (10.0, -20.0)]);
        let mut cells = CellBuffer::new(24, 18);
        renderer.render_edge_cell(
            &mut cells,
            &ir,
            &outside,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        assert!(cells.cells.iter().all(|&cell| cell == ' '));

        let crossing = terminal_edge_test_path(&[(-20.0, 4.0), (40.0, 16.0)]);
        renderer.render_edge_cell(
            &mut cells,
            &ir,
            &crossing,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );
        let mut expected = Canvas::new(24, 18, MermaidRenderMode::CellOnly);
        expected.draw_line(-20, 4, 40, 16);
        for y in 0..18 {
            for x in 0..24 {
                assert_eq!(cells.cells[y * 24 + x] != ' ', expected.get_pixel(x, y));
            }
        }
        layout.edges[0] = crossing;
        let mask =
            renderer.edge_label_route_grid(&ir, &layout, &layout.edges[0], false, 24, 18, 1.0, 1.0);
        assert_eq!(mask.into_iter().flatten().collect::<Vec<_>>(), cells.cells);

        cells.cells.fill(' ');
        renderer.draw_line_cell(&mut cells, 0, 0, usize::MAX, usize::MAX, EdgeStroke::Thick);
        for y in 0..18 {
            for x in 0..24 {
                assert_eq!(cells.cells[y * 24 + x] != ' ', x == y);
            }
        }
    }

    #[test]
    fn public_terminal_renderer_accepts_extreme_supplied_connectors_in_every_mode() {
        let mut ir = sample_ir();
        let mut layout = layout_diagram(&ir);
        layout.edges[0] = terminal_edge_test_path(&[(-f32::MAX, -f32::MAX), (f32::MAX, f32::MAX)]);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                show_labels: false,
                padding: 2,
                ..TermRenderConfig::rich()
            };
            for (arrow, dashed) in [
                (ArrowType::Line, false),
                (ArrowType::DottedLine, false),
                (ArrowType::ThickLine, false),
                (ArrowType::ThickLine, true),
            ] {
                ir.edges[0].arrow = arrow;
                ir.edges[0].inline_style =
                    dashed.then(|| Box::new(fm_core::parse_style_string("stroke-dasharray:5")));
                let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 24);
                assert!(!result.output.is_empty(), "{mode:?}/{arrow:?}");
                assert!(result.width <= 80 && result.height <= 24);
            }
        }
        for stroke in [
            EdgeStroke::Solid,
            EdgeStroke::Dotted,
            EdgeStroke::Thick,
            EdgeStroke::ThickDotted,
        ] {
            let mut canvas = Canvas::new(8, 8, MermaidRenderMode::Braille);
            TermRenderer::draw_canvas_shaft(
                &mut canvas,
                stroke,
                fm_layout::LayoutPoint {
                    x: f32::NAN,
                    y: 0.0,
                },
                fm_layout::LayoutPoint { x: 10.0, y: 10.0 },
                (1.0, 1.0),
                (2, 2),
                &mut EdgeDashPhase::default(),
            );
            assert!(
                canvas
                    .render()
                    .chars()
                    .all(|ch| ch == '\n' || blank_terminal_cell(ch))
            );
        }
    }

    #[test]
    fn caption_route_masks_match_painted_shafts_in_all_raster_modes() {
        let mut ir = sample_ir();
        let mut layout = layout_diagram(&ir);
        layout.edges[0] = terminal_edge_test_path(&[(3.0, 8.0), (40.0, 8.0), (40.0, 14.0)]);
        layout.edges[0].reversed = true;
        let mut other = terminal_edge_test_path(&[(1.0, 1.0), (1.0, 2.0)]);
        other.edge_index = 1;
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                padding: 0,
                ..TermRenderConfig::rich()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 60, 20));
            let (mx, my) = renderer.config.subcell_multiplier();
            for arrow in [ArrowType::Line, ArrowType::DottedLine, ArrowType::ThickLine] {
                ir.edges[0].arrow = arrow;
                let path = &layout.edges[0];
                let expected: Vec<Vec<char>> = if mode == MermaidRenderMode::CellOnly {
                    let mut cells = CellBuffer::new(60, 20);
                    renderer.render_edge_cell(
                        &mut cells,
                        &ir,
                        path,
                        1.0,
                        1.0,
                        &ResolvedDiagramStyles::default(),
                    );
                    cells.cells.chunks(60).map(<[char]>::to_vec).collect()
                } else {
                    let mut canvas = Canvas::new(60, 20, mode);
                    renderer.render_edge_canvas(&mut canvas, &ir, path, mx as f32, my as f32, 0, 0);
                    canvas.render_char_grid()
                };
                assert!(
                    expected
                        .iter()
                        .flatten()
                        .any(|&ch| !blank_terminal_cell(ch))
                );
                let own =
                    renderer.edge_label_route_grid(&ir, &layout, path, false, 60, 20, 1.0, 1.0);
                assert_eq!(own, expected, "{mode:?}/{arrow:?}");
                if arrow == ArrowType::ThickLine {
                    let foreign = renderer
                        .edge_label_route_grid(&ir, &layout, &other, true, 60, 20, 1.0, 1.0);
                    assert_eq!(foreign, expected, "{mode:?}: protect the full crossing");
                }
            }
            layout.edges[0].bundled = true;
            let mask = renderer.edge_label_route_grid(&ir, &layout, &other, true, 60, 20, 1.0, 1.0);
            assert!(mask.into_iter().flatten().all(blank_terminal_cell));
            layout.edges[0].bundled = false;
        }
    }

    #[test]
    fn terminal_shafts_and_caption_masks_follow_the_selected_curve() {
        let mut ir = sample_ir();
        ir.edges[0].arrow = ArrowType::Line;
        let mut layout = layout_diagram(&ir);
        let straight = terminal_edge_test_path(&[(2.0, 10.0), (38.0, 10.0)]);
        // The shared curve emitter straightens this shallow jog. An explicit
        // orthogonal override must preserve it, even with the very same layout.
        layout.edges[0] = terminal_edge_test_path(&[(2.0, 10.0), (18.0, 11.5), (38.0, 10.0)]);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                padding: 0,
                ..TermRenderConfig::rich()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 60, 20));
            let (mx, my) = renderer.config.subcell_multiplier();
            let draw = |ir: &MermaidDiagramIr, path: &LayoutEdgePath| -> Vec<Vec<char>> {
                if mode == MermaidRenderMode::CellOnly {
                    let mut cells = CellBuffer::new(60, 20);
                    renderer.render_edge_cell(
                        &mut cells,
                        ir,
                        path,
                        1.0,
                        1.0,
                        &ResolvedDiagramStyles::default(),
                    );
                    cells.cells.chunks(60).map(<[char]>::to_vec).collect()
                } else {
                    let mut canvas = Canvas::new(60, 20, mode);
                    renderer.render_edge_canvas(&mut canvas, ir, path, mx as f32, my as f32, 0, 0);
                    canvas.render_char_grid()
                }
            };
            ir.meta.edge_routing = None;
            let baseline = draw(&ir, &straight);
            assert!(
                baseline
                    .iter()
                    .flatten()
                    .any(|&ch| !blank_terminal_cell(ch))
            );
            for orthogonal in [false, true] {
                ir.meta.edge_routing =
                    orthogonal.then_some(fm_core::MermaidEdgeRoutingHint::Orthogonal);
                let path = &layout.edges[0];
                let painted = draw(&ir, path);
                assert_eq!(painted == baseline, !orthogonal, "{mode:?}");
                assert_eq!(
                    renderer.edge_label_route_grid(&ir, &layout, path, false, 60, 20, 1.0, 1.0),
                    painted
                );
            }
        }
    }

    #[test]
    fn edge_dash_phase_starts_at_zero_and_rescales_across_period_changes() {
        // A fresh phase (period 0) contributes no offset, whatever the first leg's cadence.
        let mut phase = EdgeDashPhase::default();
        assert_eq!(phase.advance(5, 4), 0);
        assert_eq!((phase.offset, phase.period), (1, 4));
        // A bend into a cadence twice as long keeps the same relative position: 1/4 -> 2/8.
        assert_eq!(phase.advance(3, 8), 2);
        assert_eq!((phase.offset, phase.period), (5, 8));
        // Rescaling floors: 5/8 of a 6-step cycle is 3.75 -> 3.
        assert_eq!(phase.advance(7, 6), 3);
        assert_eq!((phase.offset, phase.period), (4, 6));
    }

    #[test]
    fn subdividing_a_dashed_shaft_preserves_its_visible_gaps() {
        let mut ir = sample_ir();
        ir.meta.edge_routing = Some(fm_core::MermaidEdgeRoutingHint::Orthogonal);
        let coords: Vec<_> = (-5..40).map(|x| (x as f32, 3.0)).collect();
        let split = terminal_edge_test_path(&coords);
        let straight = terminal_edge_test_path(&[(-5.0, 3.0), (39.0, 3.0)]);
        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let renderer = TermRenderer::new(ResolvedConfig::resolve(
                &TermRenderConfig {
                    render_mode: mode,
                    padding: 0,
                    ..TermRenderConfig::rich()
                },
                32,
                8,
            ));
            for dashed_thick in [false, true] {
                ir.edges[0].arrow = if dashed_thick {
                    ArrowType::ThickLine
                } else {
                    ArrowType::DottedLine
                };
                ir.edges[0].inline_style = dashed_thick
                    .then(|| Box::new(fm_core::parse_style_string("stroke-dasharray:3")));
                let draw = |path| {
                    let mut canvas = Canvas::new(32, 8, mode);
                    renderer.render_edge_canvas(&mut canvas, &ir, path, 1.0, 1.0, 0, 0);
                    canvas
                };
                let actual = draw(&split);
                let expected = draw(&straight);
                assert_eq!(actual.render(), expected.render(), "{mode:?}");
                assert!((0..24).any(|x| actual.get_pixel(x, 3)));
                assert!((0..24).any(|x| !actual.get_pixel(x, 3)));
            }
        }
    }

    #[test]
    fn terminal_dashes_keep_their_cycle_through_bends_and_route_masks() {
        let mut ir = sample_ir();
        ir.meta.edge_routing = Some(fm_core::MermaidEdgeRoutingHint::Orthogonal);
        ir.edges[0].arrow = ArrowType::DottedLine;
        let mut layout = layout_diagram(&ir);
        // Four horizontal pixels end in an off-run. The vertical leg has a different
        // cadence in Braille, but the shared bend must remain in that same off-run.
        layout.edges[0] = terminal_edge_test_path(&[(4.0, 8.0), (8.0, 8.0), (8.0, 30.0)]);
        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                padding: 0,
                ..TermRenderConfig::rich()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 60, 40));
            let mut canvas = Canvas::new(60, 40, mode);
            renderer.render_edge_canvas(&mut canvas, &ir, &layout.edges[0], 1.0, 1.0, 0, 0);
            assert!(
                !canvas.get_pixel(8, 8),
                "the bend is inside a dash gap: {mode:?}"
            );
            assert!(canvas.get_pixel(4, 8));
            assert!((9..=30).any(|y| canvas.get_pixel(8, y)));

            let (mx, my) = renderer.config.subcell_multiplier();
            let mut projected = Canvas::new(60, 40, mode);
            renderer.render_edge_canvas(
                &mut projected,
                &ir,
                &layout.edges[0],
                mx as f32,
                my as f32,
                0,
                0,
            );
            assert_eq!(
                renderer.edge_label_route_grid(
                    &ir,
                    &layout,
                    &layout.edges[0],
                    false,
                    60,
                    40,
                    1.0,
                    1.0,
                ),
                projected.render_char_grid(),
                "captions must see the same dash cycle: {mode:?}"
            );
        }
    }

    #[test]
    fn terminal_marker_tangents_survive_quantization_and_repeated_points() {
        let ir = sample_ir();
        let config = TermRenderConfig {
            padding: 0,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        let path = terminal_edge_test_path(&[(1.01, 1.0), (1.01, 1.0), (1.02, 1.0), (1.02, 1.0)]);
        assert_eq!(
            renderer.edge_marker_cells(&ir, &path, 0.1, 0.1),
            [None, Some((0, 0, '▶'))]
        );
        let degenerate = terminal_edge_test_path(&[(2.0, 2.0), (2.0, 2.0)]);
        assert_eq!(
            renderer.edge_marker_cells(&ir, &degenerate, 1.0, 1.0),
            [None, None]
        );
        let padded = TermRenderer::new(ResolvedConfig::resolve(&TermRenderConfig::rich(), 80, 24));
        for value in [f32::MAX, -f32::MAX, f32::NAN, f32::INFINITY] {
            assert_eq!(
                padded.marker_point_to_cells(
                    &fm_layout::LayoutPoint { x: value, y: 1.0 },
                    2.0,
                    1.0
                ),
                None
            );
        }
    }

    #[test]
    fn terminal_edge_overlays_preserve_lifecycle_and_state_markers() {
        let ir = fm_parser::parse("sequenceDiagram\nparticipant Alice\nparticipant Bob\ndestroy Bob\nAlice->>Bob: Finish\n").ir;
        let layout = layout_diagram(&ir);
        assert_eq!(
            layout.edges[0].points.last(),
            Some(&layout.extensions.sequence_lifecycle_markers[0].center)
        );
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                ..TermRenderConfig::rich()
            };
            let out = render_diagram_with_layout_and_config(&ir, &layout, &config, 160, 60).output;
            assert!(out.contains("Alice") && out.contains("Bob") && out.contains("Finish"));
            assert!(
                !out.contains('▶'),
                "destruction must not become a message arrow: {out}"
            );
            if mode == MermaidRenderMode::CellOnly {
                assert!(out.contains('X'));
            }
        }
        let ir = fm_parser::parse("stateDiagram-v2\n[*] --> Idle\nIdle --> [*]\n").ir;
        let mut layout = layout_diagram(&ir);
        for path in &mut layout.edges {
            let edge = &ir.edges[path.edge_index];
            for (endpoint, first) in [(edge.from, true), (edge.to, false)] {
                let id = ir.resolve_endpoint_node(endpoint).unwrap();
                if ir.is_textless_ornament_node(&ir.nodes[id.0]) {
                    let center = layout
                        .nodes
                        .iter()
                        .find(|node| node.node_index == id.0)
                        .unwrap()
                        .bounds
                        .center();
                    let point = if first {
                        path.points.first_mut()
                    } else {
                        path.points.last_mut()
                    };
                    *point.unwrap() = center;
                }
            }
        }
        for (glyph_mode, start, end) in [
            (fm_core::MermaidGlyphMode::Unicode, '●', '◉'),
            (fm_core::MermaidGlyphMode::Ascii, '*', '@'),
        ] {
            let config = TermRenderConfig {
                glyph_mode,
                ..TermRenderConfig::compact()
            };
            let out = render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 24).output;
            assert!(out.contains("Idle"));
            assert_eq!(out.matches(start).count(), 1, "{out}");
            assert_eq!(out.matches(end).count(), 1, "{out}");
        }
    }

    #[test]
    fn cell_renderers_keep_class_and_er_cardinalities() {
        for config in [
            TermRenderConfig::compact(),
            TermRenderConfig {
                render_mode: MermaidRenderMode::CellOnly,
                ..TermRenderConfig::rich()
            },
        ] {
            for (source, first, second) in [
                (
                    "classDiagram\nclass A\nclass B\nA \"one\" --> \"many\" B\n",
                    "one",
                    "many",
                ),
                (
                    "erDiagram\nCUSTOMER }o--o| ORDER : places\n",
                    "0..*",
                    "0..1",
                ),
            ] {
                let ir = fm_parser::parse(source).ir;
                let out = render_diagram_with_config(&ir, &config, 160, 60).output;
                assert_eq!(out.matches(first).count(), 1, "{out}");
                assert_eq!(out.matches(second).count(), 1, "{out}");

                let hidden = TermRenderConfig {
                    show_labels: false,
                    ..config.clone()
                };
                let out = render_diagram_with_config(&ir, &hidden, 160, 60).output;
                assert!(!out.contains(first) && !out.contains(second), "{out}");
            }
        }
    }

    #[test]
    fn terminal_er_cardinality_keeps_hollow_zero_markers_and_never_becomes_arrows() {
        let ir = fm_parser::parse("erDiagram\nCUSTOMER ||--o{ ORDER : places\n").ir;
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                ..TermRenderConfig::rich()
            };
            let out = render_diagram_with_config(&ir, &config, 160, 60).output;
            assert!(
                out.contains("CUSTOMER") && out.contains("ORDER") && out.contains("0..*"),
                "{mode:?}: {out}"
            );
            assert!(
                !out.chars().any(|ch| matches!(ch, '▶' | '◀' | '▲' | '▼')),
                "{out}"
            );
        }
        for (kind, endpoint_x, bar_x, bubble_x) in [
            (MarkerKind::ErZeroOrOneStart, 5.0, 14, 26),
            (MarkerKind::ErZeroOrOneEnd, 90.0, 81, 69),
        ] {
            let mut canvas = Canvas::new(60, 12, MermaidRenderMode::Braille);
            canvas.draw_line(5, 20, 90, 20);
            TermRenderer::draw_er_marker_canvas(
                &mut canvas,
                kind,
                fm_layout::edge_paths::PathEndpoint {
                    point: fm_layout::LayoutPoint {
                        x: endpoint_x,
                        y: 20.0,
                    },
                    tangent: fm_layout::LayoutPoint { x: 1.0, y: 0.0 },
                },
                1.0,
                1.0,
                0,
                0,
            );
            assert!(canvas.get_pixel(bar_x, 11), "{kind:?}");
            assert!(
                !canvas.get_pixel(bubble_x, 20),
                "{kind:?} filled its zero marker"
            );
            assert!(canvas.get_pixel(bubble_x + 6, 20), "{kind:?} lost its ring");
        }
    }

    #[test]
    fn cell_only_er_endpoints_keep_four_cardinalities_with_labels_disabled() {
        for (operator, source, target) in [
            ("||--||", ['|', '|'], ['|', '|']),
            ("|o--o|", ['|', 'o'], ['|', 'o']),
            ("}|--|{", ['}', '|'], ['{', '|']),
            ("}o..o{", ['}', 'o'], ['{', 'o']),
        ] {
            let ir = fm_parser::parse(&format!("erDiagram\nA {operator} B : relates")).ir;
            let mut layout = layout_diagram(&ir);
            layout.nodes.clear();
            for (from, to) in [
                ((3_i32, 8_i32), (25, 8)),
                ((25, 8), (3, 8)),
                ((8, 3), (8, 19)),
                ((8, 19), (8, 3)),
            ] {
                let (dx, dy) = ((to.0 - from.0).signum(), (to.1 - from.1).signum());
                layout.edges[0] = terminal_edge_test_path(&[
                    (from.0 as f32, from.1 as f32),
                    ((from.0 + dx) as f32, (from.1 + dy) as f32),
                    (to.0 as f32, to.1 as f32),
                ]);
                for config in [TermRenderConfig::compact(), TermRenderConfig::rich()] {
                    let config = TermRenderConfig {
                        render_mode: MermaidRenderMode::CellOnly,
                        glyph_mode: fm_core::MermaidGlyphMode::Ascii,
                        show_labels: false,
                        padding: 0,
                        ..config
                    };
                    let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 32, 24));
                    let output = renderer
                        .render_cell_mode(&ir, &layout, 32, 24, 1.0, 1.0)
                        .output;
                    for ((x, y), step, pair) in [(from, 1, source), (to, -1, target)] {
                        for (i, glyph) in pair.into_iter().enumerate() {
                            let inward = step * (i as i32 + 1);
                            let glyph = match glyph {
                                '|' if dx == 0 => '-',
                                '}' | '{' if dx == 0 => {
                                    if dy * step > 0 {
                                        'v'
                                    } else {
                                        '^'
                                    }
                                }
                                '}' | '{' => {
                                    if dx * step > 0 {
                                        '}'
                                    } else {
                                        '{'
                                    }
                                }
                                other => other,
                            };
                            assert_eq!(
                                output
                                    .lines()
                                    .nth((y + dy * inward) as usize)
                                    .unwrap()
                                    .chars()
                                    .nth((x + dx * inward) as usize),
                                Some(glyph),
                                "{operator}: {output}"
                            );
                        }
                    }
                    assert!(!output.contains("relates"));
                }
            }
        }
    }

    #[test]
    fn compact_mode_produces_smaller_output() {
        let ir = sample_ir();
        let config = TermRenderConfig::compact();
        let compact = render_diagram_with_config(&ir, &config, 80, 24);
        let normal = render_diagram(&ir);
        assert!(compact.width <= normal.width);
    }

    #[test]
    fn output_contains_node_labels() {
        let ir = sample_ir();
        let result = render_diagram(&ir);
        // Should contain the labels or node IDs.
        assert!(result.output.contains("Start") || result.output.contains('A'));
    }

    #[test]
    fn tiny_terminal_dimensions_do_not_underflow() {
        let ir = sample_ir();
        let config = TermRenderConfig::default();
        let result = render_diagram_with_config(&ir, &config, 1, 1);
        assert!(result.width >= 1);
        assert!(result.height >= 1);
    }

    #[test]
    fn zero_max_label_chars_is_clamped_and_safe() {
        let mut ir = sample_ir();
        if let Some(label) = ir.labels.get_mut(0) {
            label.text = "VeryLongLabel".to_string();
        }
        let config = TermRenderConfig {
            max_label_chars: 0,
            max_label_lines: 1,
            ..Default::default()
        };
        let result = render_diagram_with_config(&ir, &config, 80, 24);
        assert!(!result.output.is_empty());
    }

    #[test]
    fn strips_terminal_control_characters_from_labels() {
        let mut ir = sample_ir();
        if let Some(label) = ir.labels.get_mut(0) {
            label.text = "Safe\u{1b}[31mText".to_string();
        }
        let result = render_diagram(&ir);
        assert!(!result.output.contains('\u{1b}'));
    }

    #[test]
    fn short_ascii_label_fast_path_preserves_wrapping_contract() {
        let renderer = TermRenderer::new(ResolvedConfig::resolve(
            &TermRenderConfig::default(),
            120,
            40,
        ));
        assert_eq!(renderer.truncate_label("Node 42"), "Node 42");
        assert_eq!(renderer.truncate_label(""), "");
        assert_eq!(renderer.truncate_label(" leading"), "leading");
        assert_eq!(renderer.truncate_label("trailing "), "trailing");
        assert_eq!(renderer.truncate_label("two  spaces"), "two spaces");
        assert_eq!(renderer.truncate_label("tab\there"), "tab here");
        assert_eq!(renderer.truncate_label("界面 42"), "界面 42");
    }

    #[test]
    fn edge_labels_search_the_whole_frame_and_leave_a_text_gutter() {
        assert_eq!(
            place_edge_label(&[(0, 0, 10, 8)], 5, 0, 4, 1, 10, 12),
            (3, 8),
            "free rows beyond half of the viewport must be considered"
        );
        assert_eq!(
            place_edge_label(&[(3, 0, 7, 12)], 5, 4, 4, 1, 14, 12),
            (8, 4),
            "a full-height obstruction requires a horizontal slide"
        );
        assert_eq!(
            place_edge_label(&[], 79, 23, 22, 2, 80, 24),
            (58, 22),
            "the whole measured plate must remain inside the frame"
        );
        let (x, y) = place_edge_label(&[(0, 0, 4, 1)], 4, 0, 4, 1, 12, 1);
        assert_eq!((x, y), (5, 0));
        assert!(x > 4, "adjacent labels need a separating blank cell");
    }

    fn cyclic_state_ir() -> MermaidDiagramIr {
        fm_parser::parse(concat!(
            "stateDiagram-v2\n",
            "[*] --> Idle\n",
            "Idle --> Starting: Space down / tap\n",
            "Starting --> Idle: closed\n",
            "Starting --> Recording: opened\n",
            "Starting --> Releasing: Space up, focus lost\n",
            "Recording --> Idle: closed\n",
            "Recording --> Stopping: Space up, focus lost / tap\n",
            "Releasing --> Idle: closed\n",
            "Releasing --> Stopping: opened / tap\n",
            "Stopping --> Settling: closed\n",
            "Settling --> Idle: quiet 1 s\n",
            "Settling --> Stopping: opened / tap\n",
        ))
        .ir
    }

    #[test]
    fn state_markers_keep_their_fill_rings_and_scaled_connection_ports() {
        let ir = fm_parser::parse(
            "stateDiagram-v2\nstate Fork <<fork>>\n[*] --> Fork\nFork --> Active\nActive --> [*]\n",
        )
        .ir;
        let layout = layout_diagram(&ir);
        let renderer =
            TermRenderer::new(ResolvedConfig::resolve(&TermRenderConfig::rich(), 100, 40));
        for shape in [
            NodeShape::FilledCircle,
            NodeShape::DoubleCircle,
            NodeShape::HorizontalBar,
        ] {
            let mut node = layout
                .nodes
                .iter()
                .find(|node| ir.nodes[node.node_index].shape == shape)
                .expect("parsed state marker")
                .clone();
            node.bounds.x = 16.0;
            node.bounds.y = 16.0;
            for (scale_x, scale_y) in [(2.0, 0.5), (0.5, 2.0), (1.0, 1.0)] {
                let mut canvas = Canvas::new(100, 40, MermaidRenderMode::Braille);
                renderer.render_node_canvas(&mut canvas, &ir, &node, scale_x, scale_y, 0, 0, 0);
                let center = node.bounds.center();
                let cx = (center.x * scale_x) as usize;
                let cy = (center.y * scale_y) as usize;
                assert!(
                    canvas.get_pixel(cx, cy),
                    "{shape:?} must have a filled centre"
                );
                if shape == NodeShape::HorizontalBar {
                    continue;
                }
                let radius = node.bounds.width.min(node.bounds.height) * 0.5;
                let rx = (radius * scale_x) as usize;
                let ry = (radius * scale_y) as usize;
                for (x, y) in [(cx - rx, cy), (cx + rx, cy), (cx, cy - ry), (cx, cy + ry)] {
                    assert!(
                        canvas.get_pixel(x, y),
                        "{shape:?} lost a connection port under scale ({scale_x}, {scale_y})"
                    );
                }
                assert!(
                    !canvas.get_pixel(cx + rx, cy + ry),
                    "a circular mark must not become a rectangle"
                );
                if shape == NodeShape::DoubleCircle {
                    let inner_x = ((radius - 4.0).max(radius * 0.5) * scale_x) as usize;
                    if rx > inner_x + 1 {
                        assert!(
                            !canvas.get_pixel(cx + inner_x + 1, cy),
                            "the final marker needs a clear annulus"
                        );
                    }
                    let mut flowchart = ir.clone();
                    flowchart.diagram_type = DiagramType::Flowchart;
                    canvas.clear();
                    renderer.render_node_canvas(
                        &mut canvas,
                        &flowchart,
                        &node,
                        scale_x,
                        scale_y,
                        0,
                        0,
                        0,
                    );
                    assert!(
                        !canvas.get_pixel(cx, cy),
                        "a flowchart double circle stays hollow"
                    );
                    assert!(
                        canvas.get_pixel(cx + inner_x, cy),
                        "a flowchart double circle needs its second ring"
                    );
                }
            }
        }
    }

    #[test]
    fn compact_state_markers_are_distinct_and_connected_in_both_glyph_modes() {
        let ir = fm_parser::parse("stateDiagram-v2\n[*] --> Idle\nIdle --> [*]\n").ir;
        let layout = layout_diagram(&ir);
        for (mode, start, end) in [
            (fm_core::MermaidGlyphMode::Unicode, '●', '◉'),
            (fm_core::MermaidGlyphMode::Ascii, '*', '@'),
        ] {
            let config = TermRenderConfig {
                glyph_mode: mode,
                ..TermRenderConfig::compact()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
            let result = renderer.render_layout(&ir, &layout);
            assert!(result.output.contains("Idle"));
            assert!(!result.output.contains("__state"));
            let grid: Vec<Vec<char>> = result
                .output
                .lines()
                .map(|line| line.chars().collect())
                .collect();
            for glyph in [start, end] {
                assert_eq!(result.output.matches(glyph).count(), 1, "{}", result.output);
                let (y, x) = grid
                    .iter()
                    .enumerate()
                    .find_map(|(y, row)| row.iter().position(|ch| *ch == glyph).map(|x| (y, x)))
                    .unwrap();
                let connected = (y.saturating_sub(1)..=(y + 1).min(grid.len() - 1)).any(|ny| {
                    (x.saturating_sub(1)..=(x + 1).min(grid[ny].len().saturating_sub(1))).any(
                        |nx| (nx, ny) != (x, y) && grid[ny].get(nx).is_some_and(|ch| *ch != ' '),
                    )
                });
                assert!(
                    connected,
                    "state marker {glyph} is detached:\n{}",
                    result.output
                );
            }
            if mode == fm_core::MermaidGlyphMode::Ascii {
                assert!(result.output.is_ascii());
            }
        }
    }

    #[test]
    fn the_reported_cyclic_state_keeps_a_visible_start_transition() {
        let ir = cyclic_state_ir();
        let layout = layout_diagram(&ir);
        let start = layout
            .nodes
            .iter()
            .find(|node| ir.nodes[node.node_index].shape == NodeShape::FilledCircle)
            .unwrap();
        let path = layout
            .edges
            .iter()
            .find(|path| {
                ir.resolve_endpoint_node(ir.edges[path.edge_index].from)
                    == Some(IrNodeId(start.node_index))
            })
            .expect("start transition reaches layout");
        let mut without_entry = layout.clone();
        without_entry
            .edges
            .retain(|edge| edge.edge_index != path.edge_index);
        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Block,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                ..TermRenderConfig::default()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
            let (cols, rows, sx, sy) =
                renderer.fit_cell_dimensions(&layout.bounds, ir.direction, &layout.nodes);
            let (mx, my) = renderer.config.subcell_multiplier();
            let mut marker = Canvas::new(cols, rows, mode);
            renderer.render_node_canvas(
                &mut marker,
                &ir,
                start,
                sx * mx as f32,
                sy * my as f32,
                renderer.config.padding * mx,
                renderer.config.padding * my,
                0,
            );
            let port = path.points[0];
            let px = (port.x * sx * mx as f32) as usize + renderer.config.padding * mx;
            let py = (port.y * sy * my as f32) as usize + renderer.config.padding * my;
            assert!(
                (py.saturating_sub(1)..=py + 1)
                    .any(|y| (px.saturating_sub(1)..=px + 1).any(|x| marker.get_pixel(x, y))),
                "the start transition's port is detached from its {mode:?} marker"
            );
            let result = renderer.render_layout(&ir, &layout);
            let control = renderer.render_layout(&ir, &without_entry);
            let control_grid: Vec<Vec<char>> = control
                .output
                .lines()
                .map(|line| line.chars().collect())
                .collect();
            let (x, y, w, h) = renderer.bounds_to_cells(&start.bounds, sx, sy);
            let visible_route_cells = result
                .output
                .lines()
                .enumerate()
                .map(|(row, drawn)| {
                    drawn
                        .chars()
                        .enumerate()
                        .filter(|(col, ch)| {
                            *ch != control_grid
                                .get(row)
                                .and_then(|line| line.get(*col))
                                .copied()
                                .unwrap_or(' ')
                                && !(row >= y && row <= y + h && *col >= x && *col <= x + w)
                        })
                        .count()
                })
                .sum::<usize>();
            assert!(
                visible_route_cells >= 2,
                "start transition vanished beneath the overlays in {mode:?}:\n{}",
                result.output
            );
            assert!(result.width <= 80 && result.height <= 24);
        }
    }

    #[test]
    fn cyclic_state_labels_remain_separate_and_complete_in_terminal_cells() {
        // GitHub #16/#17: duplicate transition text and shared return corridors used to fuse
        // labels, and a long transition's second row was painted through other routes.
        let ir = cyclic_state_ir();
        assert_eq!(ir.edges.len(), 12);
        let cases = [
            (TermRenderConfig::default(), 80, 24),
            (
                TermRenderConfig {
                    render_mode: MermaidRenderMode::HalfBlock,
                    ..TermRenderConfig::rich()
                },
                110,
                40,
            ),
            (
                TermRenderConfig {
                    glyph_mode: fm_core::MermaidGlyphMode::Ascii,
                    ..TermRenderConfig::rich()
                },
                110,
                40,
            ),
        ];
        for (config, cols, rows) in cases {
            let result = render_diagram_with_config(&ir, &config, cols, rows);
            assert!(result.width <= cols && result.height <= rows);
            assert_eq!(
                result.output,
                render_diagram_with_config(&ir, &config, cols, rows).output,
                "placement must be deterministic"
            );
            for name in [
                "Idle",
                "Starting",
                "Recording",
                "Releasing",
                "Stopping",
                "Settling",
            ] {
                assert!(
                    result.output.contains(name),
                    "lost state {name}:\n{}",
                    result.output
                );
            }
            assert_eq!(
                result.output.matches("closed").count(),
                4,
                "{}",
                result.output
            );
            assert_eq!(
                result.output.matches("opened / tap").count(),
                2,
                "{}",
                result.output
            );
            for text in ["Space down / tap", "Space up, focus lost", "quiet 1 s"] {
                assert!(
                    result.output.contains(text),
                    "lost transition {text}:\n{}",
                    result.output
                );
            }
            let grid: Vec<Vec<char>> = result
                .output
                .lines()
                .map(|row| row.chars().collect())
                .collect();
            for text in ["closed", "opened / tap", "Space down / tap", "quiet 1 s"] {
                let chars: Vec<char> = text.chars().collect();
                for row in &grid {
                    for (x, segment) in row.windows(chars.len()).enumerate() {
                        if segment == chars.as_slice() {
                            assert!(
                                x == 0 || row[x - 1] == ' ',
                                "no left gutter for {text}:\n{}",
                                result.output
                            );
                            assert!(
                                x + chars.len() == row.len() || row[x + chars.len()] == ' ',
                                "no right gutter for {text}:\n{}",
                                result.output
                            );
                        }
                    }
                }
            }
            assert_eq!(result.occluded_edge_label_count, 0, "{}", result.output);
            assert_eq!(
                result.output.matches("Space up, focus lost / tap").count(),
                1,
                "a complete 25-column caption fits on one row at these widths:\n{}",
                result.output,
            );
            assert!(result.output.lines().all(|line| line.width() <= cols));
        }
    }

    #[test]
    fn terminal_label_blocks_are_bounded_and_separated_after_quantization() {
        let ir = cyclic_state_ir();
        let layout = layout_diagram(&ir);
        for cols in [40, 60, 80, 110] {
            for mode in [
                MermaidRenderMode::Braille,
                MermaidRenderMode::HalfBlock,
                MermaidRenderMode::CellOnly,
            ] {
                let config = TermRenderConfig {
                    render_mode: mode,
                    ..Default::default()
                };
                let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, cols, 24));
                let (width, height, sx, sy) =
                    renderer.fit_cell_dimensions(&layout.bounds, ir.direction, &layout.nodes);
                let mut grid = vec![vec![' '; width]; height];
                let (labels, occluded) =
                    renderer.overlay_graph_edge_labels(&mut grid, &ir, &layout, sx, sy, &[]);
                assert_eq!(
                    labels.iter().filter(|label| !label.is_callout).count() + occluded,
                    11
                );
                for (index, label) in labels.iter().enumerate() {
                    assert!(label.x + label.width < width && label.y + label.lines.len() <= height);
                    for other in &labels[..index] {
                        let horizontal =
                            label.x <= other.x + other.width && other.x <= label.x + label.width;
                        let vertical = label.y < other.y + other.lines.len()
                            && other.y < label.y + label.lines.len();
                        assert!(
                            !(horizontal && vertical),
                            "labels merge at {cols} columns in {mode:?}"
                        );
                    }
                    if label.is_callout {
                        let caption = labels
                            .iter()
                            .find(|caption| {
                                !caption.is_callout && caption.edge_index == label.edge_index
                            })
                            .expect("every badge has a visible caption");
                        assert!(caption.lines[0].starts_with(&label.lines[0]));
                        let path = layout
                            .edges
                            .iter()
                            .find(|path| path.edge_index == label.edge_index)
                            .unwrap();
                        let route = renderer.edge_label_route_grid(
                            &ir, &layout, path, false, width, height, sx, sy,
                        );
                        let adjacent = route
                            .iter()
                            .take((label.y + 2).min(height))
                            .skip(label.y.saturating_sub(1))
                            .any(|row| {
                                row.iter()
                                    .take((label.x + label.width + 2).min(width))
                                    .skip(label.x.saturating_sub(2))
                                    .any(|&cell| !blank_terminal_cell(cell))
                            });
                        assert!(
                            adjacent,
                            "badge must touch or sit beside its own rasterized route"
                        );
                    }
                }
                let result = renderer.render_layout(&ir, &layout);
                assert!(
                    result.output.lines().all(|line| line.width() <= cols),
                    "{}",
                    result.output
                );
                assert_eq!(result.output, renderer.render_layout(&ir, &layout).output);
            }
        }
    }

    #[test]
    fn detached_caption_has_a_matching_local_callout_and_never_an_orphan() {
        let text = "the complete transition caption remains readable";
        let ir = fm_parser::parse(&format!("flowchart LR\nA -->|{text}| B")).ir;
        let mut layout = layout_diagram(&ir);
        layout.nodes[0].bounds = fm_layout::LayoutRect {
            x: 0.0,
            y: 3.0,
            width: 20.0,
            height: 4.0,
        };
        layout.nodes[1].bounds = fm_layout::LayoutRect {
            x: 40.0,
            y: 3.0,
            width: 20.0,
            height: 4.0,
        };
        layout.edges[0].points = [
            fm_layout::LayoutPoint { x: 20.0, y: 5.0 },
            fm_layout::LayoutPoint { x: 40.0, y: 5.0 },
        ]
        .into_iter()
        .collect();
        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            ..Default::default()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 60, 12));
        let mut grid = vec![vec![' '; 60]; 12];
        let (labels, occluded) =
            renderer.overlay_graph_edge_labels(&mut grid, &ir, &layout, 1.0, 1.0, &[]);
        assert_eq!(occluded, 0);
        let caption = labels
            .iter()
            .find(|label| !label.is_callout)
            .expect("complete caption");
        let badge = labels
            .iter()
            .find(|label| label.is_callout)
            .expect("local route badge");
        assert_eq!(labels.len(), 2);
        assert_eq!(caption.lines, [format!("[1] {text}")]);
        assert_eq!(badge.lines, ["[1]"]);
        assert!(badge.x >= 21 && badge.x + badge.width < 40);
        assert!(
            (4..=6).contains(&badge.y),
            "badge must stay beside the horizontal route"
        );
        let output = serialize_cell_labels(&grid, &labels, false);
        assert_eq!(output.matches("[1]").count(), 2);
        assert_eq!(output.matches(text).count(), 1);

        let mut impossible = vec![vec![' '; 6]; 1];
        let (labels, occluded) =
            renderer.overlay_graph_edge_labels(&mut impossible, &ir, &layout, 1.0, 1.0, &[]);
        assert_eq!(occluded, 1);
        assert!(
            labels.is_empty(),
            "a badge without its caption would misidentify the route"
        );
        let mut too_narrow = vec![vec![' '; 2]; 1];
        let (labels, occluded) =
            renderer.overlay_graph_edge_labels(&mut too_narrow, &ir, &layout, 1.0, 1.0, &[]);
        assert!(labels.is_empty());
        assert_eq!(
            occluded, 1,
            "an impossible grid must report the missing caption"
        );
    }

    #[test]
    fn technology_only_caption_reports_occlusion_but_hidden_edges_do_not() {
        let mut ir = fm_parser::parse(
            "C4Context\nSystem(a, \"Producer\")\nSystem(b, \"Consumer\")\nRel(a, b, \"\", \"AMQP\")",
        ).ir;
        let mut layout = layout_diagram(&ir);
        let renderer =
            TermRenderer::new(ResolvedConfig::resolve(&TermRenderConfig::rich(), 80, 24));
        let mut grid = vec![vec![' '; 2]; 1];
        let (labels, occluded) =
            renderer.overlay_graph_edge_labels(&mut grid, &ir, &layout, 1.0, 1.0, &[]);
        assert!(labels.is_empty());
        assert_eq!(occluded, 1);
        layout.edges[0].bundled = true;
        let (_, occluded) =
            renderer.overlay_graph_edge_labels(&mut grid, &ir, &layout, 1.0, 1.0, &[]);
        assert_eq!(occluded, 0);
        layout.edges[0].bundled = false;
        ir.edges[0].arrow = ArrowType::Invisible;
        let (_, occluded) =
            renderer.overlay_graph_edge_labels(&mut grid, &ir, &layout, 1.0, 1.0, &[]);
        assert_eq!(occluded, 0);
    }

    #[test]
    fn cell_only_uses_shared_placement_and_keeps_both_cycle_captions() {
        let ir = fm_parser::parse("flowchart LR\nA -->|sent| B\nB -->|acknowledged| A").ir;
        let config = TermRenderConfig {
            render_mode: MermaidRenderMode::CellOnly,
            ..Default::default()
        };
        let result = render_diagram_with_config(&ir, &config, 80, 24);
        assert_eq!(result.occluded_edge_label_count, 0, "{}", result.output);
        for text in ["sent", "acknowledged"] {
            assert_eq!(result.output.matches(text).count(), 1, "{}", result.output);
        }
    }

    #[test]
    fn unicode_edge_labels_use_display_columns_and_keep_fitting_long_words() {
        let text = "界面 e\u{301} ready";
        let mut label = CellLabel::new(0, false, vec![text.to_owned()]);
        label.x = 2;
        assert_eq!(label.width, 12);
        let output = serialize_cell_labels(&[vec![' '; 30]], &[label], false);
        assert_eq!(output.width(), 30);
        assert!(output.contains(text));
        let long = "aLongTransitionIdentifier";
        assert!(long.width() > 24);
        assert_eq!(wrap_cell_label(&edge_caption_text(long, 48), 78, 2), [long]);
        let ir = fm_parser::parse(&format!("flowchart LR\nA -->|{text}| B\nB -->|{long}| A")).ir;
        let rendered = render_diagram(&ir);
        assert_eq!(rendered.occluded_edge_label_count, 0, "{}", rendered.output);
        assert!(rendered.output.contains(text), "{}", rendered.output);
        assert!(rendered.output.contains(long), "{}", rendered.output);
        assert!(rendered.output.lines().all(|line| line.width() <= 80));
        let wrapped = wrap_cell_label("界面 文本 界面 文本", 8, 2);
        assert!(wrapped.iter().all(|line| line.width() <= 8));
    }

    #[test]
    fn chart_caption_clipping_keeps_complete_graphemes_at_every_width() {
        let text = "👩‍💻e\u{301}界";
        let config = TermRenderConfig::rich();
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 40, 16));
        for width in 0..=text.width() + 1 {
            let clipped = renderer.pie_text_to_width(text, width);
            assert!(clipped.width() <= width);
            let prefix = clipped.strip_suffix('…').unwrap_or(&clipped);
            assert!(text.starts_with(prefix));
            assert!(
                prefix.is_empty()
                    || text
                        .grapheme_indices(true)
                        .any(|(offset, _)| offset == prefix.len())
                    || prefix.len() == text.len(),
                "width {width} cut a chart caption inside a grapheme: {clipped:?}",
            );
            for align in [
                fm_layout::TextAlign::Start,
                fm_layout::TextAlign::Middle,
                fm_layout::TextAlign::End,
            ] {
                let mut buffer = CellBuffer::new(width + 4, 1);
                buffer.set(0, 0, '|');
                buffer.set(width + 3, 0, '|');
                renderer.write_xychart_text(&mut buffer, text, 0, (2, 2 + width), align);
                let output = buffer.to_output_string();
                assert_eq!(output.width(), width + 4, "{align:?}: {output:?}");
                assert!(output.starts_with('|') && output.ends_with('|'));
                for run in &buffer.labels {
                    let prefix = run.lines[0].strip_suffix('…').unwrap_or(&run.lines[0]);
                    assert!(
                        prefix.is_empty()
                            || text
                                .grapheme_indices(true)
                                .any(|(offset, _)| offset == prefix.len())
                            || prefix.len() == text.len(),
                        "{align:?} cut a chart caption inside a grapheme: {:?}",
                        run.lines,
                    );
                }
            }
        }
    }

    #[test]
    fn graph_node_name_uses_the_interior_row_at_fractional_cell_height() {
        let ir = fm_parser::parse("flowchart TB\nA[Alpha]").ir;
        let mut layout = layout_diagram(&ir);
        layout.nodes[0].bounds = fm_layout::LayoutRect {
            x: 10.0,
            y: 0.0,
            width: 100.0,
            height: 28.0,
        };
        layout.bounds = fm_layout::LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 200.0,
            height: 220.0,
        };
        let result = render_diagram_with_layout_and_config(
            &ir,
            &layout,
            &TermRenderConfig::default(),
            80,
            24,
        );
        let rows: Vec<_> = result.output.lines().collect();
        assert!(rows[2].contains("Alpha"), "{}", result.output);
        assert!(!rows[1].contains("Alpha"), "name erased the top border");
        assert!(!rows[3].contains("Alpha"), "name erased the bottom border");
    }

    #[inline]
    fn owned_compact_label_width_reference(line: &str) -> usize {
        let graphemes: Vec<&str> = line.graphemes(true).collect();
        graphemes.iter().map(|grapheme| grapheme.width()).sum()
    }

    #[test]
    fn compact_label_width_measures_display_columns() {
        for (line, width) in [
            ("", 0),
            ("Node 42", 7),
            ("界面 → 缓存", 11),
            ("e\u{301}quipe", 6),
            ("🦀 worker", 9),
            ("مرحبا", 5),
            ("🏳️‍🌈", 2),
        ] {
            assert_eq!(
                compact_label_width(line),
                width,
                "incorrect terminal display width for {line:?}"
            );
        }
    }

    const TYPED_NODE_SOURCES: [&str; 4] = [
        "classDiagram\nclass Header {\n+String field\n+run() String\n}\n",
        "erDiagram\nHeader {\nstring field PK\nint count FK\n}\n",
        "C4Context\nPerson(actor, \"Header\", \"description\")\n",
        "requirementDiagram\nrequirement Header {\nid: 1\ntext: description\nrisk: high\n}\n",
    ];

    fn roomy_typed_node_layout(ir: &MermaidDiagramIr) -> DiagramLayout {
        assert_eq!(ir.nodes.len(), 1);
        let mut layout = layout_diagram(ir);
        layout.nodes[0].bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 600.0,
            height: 480.0,
        };
        layout.bounds = layout.nodes[0].bounds;
        layout
    }

    fn replace_typed_node_fixture_text(ir: &mut MermaidDiagramIr, text: &str) {
        let node = &mut ir.nodes[0];
        let label = node.label.unwrap_or_else(|| {
            let id = IrLabelId(ir.labels.len());
            ir.labels.push(IrLabel::default());
            node.label = Some(id);
            id
        });
        ir.labels[label.0].text = text.to_owned();
        node.interaction_mut().href = Some("https://example.com/details".to_owned());
        if let Some(meta) = node.class_meta.as_deref_mut() {
            meta.stereotype = Some(fm_core::ClassStereotype::Custom(text.to_owned()));
            meta.generics = vec![text.to_owned()];
            meta.attributes[0].name = format!("String {text}");
            meta.methods[0].name = format!("{text}()");
            meta.methods[0].return_type = Some("List~T~".to_owned());
            meta.methods[0].is_static = true;
            let mut abstract_method = meta.methods[0].clone();
            abstract_method.is_static = false;
            abstract_method.is_abstract = true;
            meta.methods.push(abstract_method);
        }
        if !node.members.is_empty() {
            node.members[0].data_type = text.to_owned();
            node.members[0].comment = Some(text.to_owned());
            node.members[1].name = text.to_owned();
        }
        if let Some(meta) = node.c4_meta.as_deref_mut() {
            meta.technology = Some(text.to_owned());
            meta.description = Some(text.to_owned());
        }
        if let Some(meta) = node.requirement_meta.as_deref_mut() {
            meta.text = Some(text.to_owned());
            meta.doc_ref = Some(text.to_owned());
        }
    }

    #[test]
    fn typed_unicode_compartments_keep_contents_and_border_columns_in_all_modes() {
        for (family, source) in TYPED_NODE_SOURCES.iter().enumerate() {
            let original = fm_parser::parse(source).ir;
            let layout = roomy_typed_node_layout(&original);
            for text in ["界面缓存", "e\u{301}quipe", "👩🏽‍💻 🏳️‍🌈"] {
                let mut ir = original.clone();
                replace_typed_node_fixture_text(&mut ir, text);
                let same_columns = "X".repeat(text.width());
                let mut narrow_ir = original.clone();
                replace_typed_node_fixture_text(&mut narrow_ir, &same_columns);
                for (tier, mode) in [
                    (MermaidTier::Normal, MermaidRenderMode::CellOnly),
                    (MermaidTier::Rich, MermaidRenderMode::CellOnly),
                    (MermaidTier::Rich, MermaidRenderMode::HalfBlock),
                    (MermaidTier::Rich, MermaidRenderMode::Block),
                    (MermaidTier::Rich, MermaidRenderMode::Braille),
                ] {
                    let config = TermRenderConfig {
                        tier,
                        render_mode: mode,
                        max_label_chars: 80,
                        selected_node: Some(0),
                        link_mode: fm_core::MermaidLinkMode::Footnote,
                        ..TermRenderConfig::rich()
                    };
                    let rendered =
                        render_diagram_with_layout_and_config(&ir, &layout, &config, 120, 40);
                    let reference = render_diagram_with_layout_and_config(
                        &narrow_ir, &layout, &config, 120, 40,
                    );
                    let header = if family == 0 {
                        format!("{text}<{text}>")
                    } else {
                        text.to_owned()
                    };
                    assert!(
                        rendered.output.contains(&format!("▶ {header} [1]")),
                        "{tier:?}/{mode:?} lost a decorated header:\n{}",
                        rendered.output
                    );
                    assert_eq!(
                        rendered.output.matches("▶ ").count(),
                        1,
                        "duplicate node caption"
                    );
                    let fields = match family {
                        0 => vec![
                            format!("«{text}»"),
                            format!("+String {text}"),
                            format!("+{text}()$ : List<T>"),
                            format!("+{text}()* : List<T>"),
                        ],
                        1 => vec![text.to_owned(), "field".into(), "PK".into(), "FK".into()],
                        2 => vec!["<<person>>".into(), format!("[{text}]"), text.to_owned()],
                        _ => vec![
                            format!("text: {text}"),
                            format!("doc: {text}"),
                            "risk: high".into(),
                        ],
                    };
                    for field in fields {
                        assert!(
                            rendered.output.contains(&field),
                            "{tier:?}/{mode:?} lost {field:?}:\n{}",
                            rendered.output
                        );
                    }
                    assert!(
                        rendered
                            .output
                            .lines()
                            .all(|row| row.width() <= rendered.width),
                        "{tier:?}/{mode:?} exceeded the declared display width"
                    );
                    assert_eq!(
                        rendered.output.replace(text, &same_columns),
                        reference.output,
                        "family {family}, {tier:?}/{mode:?} displaced geometry around {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn compact_outline_and_hidden_labels_do_not_enable_typed_rows() {
        for source in TYPED_NODE_SOURCES {
            let ir = fm_parser::parse(source).ir;
            let layout = roomy_typed_node_layout(&ir);
            for (tier, fidelity_override, show_labels, expect_header) in [
                (MermaidTier::Compact, None, true, true),
                (
                    MermaidTier::Rich,
                    Some(fm_core::MermaidFidelity::Outline),
                    true,
                    false,
                ),
                (MermaidTier::Rich, None, false, false),
            ] {
                let config = TermRenderConfig {
                    tier,
                    fidelity_override,
                    show_labels,
                    render_mode: MermaidRenderMode::CellOnly,
                    ..TermRenderConfig::rich()
                };
                let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 120, 40);
                assert_eq!(
                    result.output.contains("Header"),
                    expect_header,
                    "{}",
                    result.output
                );
                for field in [
                    "field",
                    "run",
                    "count",
                    "PK",
                    "FK",
                    "person",
                    "description",
                    "risk:",
                ] {
                    assert!(
                        !result.output.contains(field),
                        "{tier:?} exposed {field:?}:\n{}",
                        result.output
                    );
                }
            }
        }
    }

    #[test]
    fn short_class_compartments_preserve_bottom_borders_and_cell_mode_name() {
        let ir = fm_parser::parse("classDiagram\nclass Tiny\n<<interface>> Tiny\n").ir;
        let config = TermRenderConfig {
            render_mode: MermaidRenderMode::CellOnly,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 40, 20));
        for height in [2, 3, 4] {
            let mut buffer = CellBuffer::new(40, 20);
            renderer.draw_shape_border(&mut buffer, 2, 1, 20, height, NodeShape::Rect);
            let mut grid: Vec<_> = buffer.cells.chunks(40).map(<[char]>::to_vec).collect();
            let bottom = grid[height].clone();
            let mut labels = Vec::new();
            assert!(renderer.overlay_node_compartments(
                &mut grid,
                &mut labels,
                (2, 1, 20, height),
                &ir,
                &ir.nodes[0],
                40,
            ));
            assert_eq!(grid[height], bottom, "height {height} overwrote the border");
            assert!(labels.iter().all(|label| label.y < height));
        }

        let mut node_box = layout_diagram(&ir).nodes[0].clone();
        node_box.bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 20.0,
            height: 3.0,
        };
        let mut buffer = CellBuffer::new(40, 20);
        renderer.render_node_cell(
            &mut buffer,
            &ir,
            &node_box,
            1.0,
            1.0,
            false,
            &ResolvedDiagramStyles::default(),
        );
        let output = buffer.to_output_string();
        assert!(
            output.contains("Tiny"),
            "small-box fallback lost the name:\n{output}"
        );
        assert!(
            !output.contains("interface"),
            "the stereotype displaced the name"
        );
        assert!(!renderer.use_cell_compartments(ir.nodes.first(), 20, 3));
    }

    #[test]
    fn bundled_cardinalities_stay_outside_blank_node_interiors() {
        let mut ir = fm_parser::parse("classDiagram\nA \"one\" --> B\n").ir;
        let mut layout = layout_diagram(&ir);
        for (node, x) in layout.nodes.iter_mut().zip([10.0, 36.0]) {
            node.bounds = LayoutRect {
                x,
                y: 2.0,
                width: 14.0,
                height: 10.0,
            };
        }
        // The first candidate starts inside A at (11, 5). The entire run fits on its left.
        let mut path = terminal_edge_test_path(&[(10.0, 4.0), (10.0, 8.0), (36.0, 8.0)]);
        path.bundled = true;
        layout.edges[0] = path;
        let config = TermRenderConfig {
            padding: 0,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 60, 20));
        for hidden in [false, true] {
            if hidden {
                ir.edges[0].arrow = ArrowType::Invisible;
            }
            let cell = renderer.render_cell_mode(&ir, &layout, 60, 20, 1.0, 1.0);
            let grid = vec![vec![' '; 60]; 20];
            let (_, subcell, _) = renderer.overlay_labels(
                grid,
                vec![vec![TermCellStyle::default(); 60]; 20],
                &ResolvedDiagramStyles::default(),
                &ir,
                &layout,
                60,
                20,
                1.0,
                1.0,
                &[],
            );
            for output in [&cell.output, &subcell] {
                if hidden {
                    assert!(!output.contains("one"), "{output}");
                } else {
                    let row = output.lines().nth(5).unwrap();
                    assert_eq!(row.chars().skip(7).take(3).collect::<String>(), "one");
                    assert_eq!(output.matches("one").count(), 1, "{output}");
                }
            }
        }
    }

    #[test]
    fn cardinality_candidates_cannot_erase_staged_compartment_rows() {
        let ir = fm_parser::parse(
            "classDiagram\nclass A {\n+String field\n}\nclass B\nA \"1\" --> \"many\" B\n",
        )
        .ir;
        let mut layout = layout_diagram(&ir);
        let config = TermRenderConfig {
            padding: 0,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 60, 20));
        let mut buffer = CellBuffer::new(60, 20);
        for (node, x) in layout.nodes.iter_mut().zip([2, 35]) {
            node.bounds = LayoutRect {
                x: x as f32,
                y: 2.0,
                width: 20.0,
                height: 8.0,
            };
            renderer.draw_shape_border(&mut buffer, x, 2, 20, 8, NodeShape::Rect);
        }
        // The source anchor is (2, 5); its first candidate (3, 5) is the staged attribute's
        // first column. The next candidate (1, 5) is free and must retain the cardinality.
        layout.edges[0].points = vec![
            fm_layout::LayoutPoint { x: 2.0, y: 4.0 },
            fm_layout::LayoutPoint { x: 2.0, y: 8.0 },
        ]
        .into();
        let grid = buffer.cells.chunks(60).map(<[char]>::to_vec).collect();
        let (_, output, _) = renderer.overlay_labels(
            grid,
            vec![vec![TermCellStyle::default(); 60]; 20],
            &ResolvedDiagramStyles::default(),
            &ir,
            &layout,
            60,
            20,
            1.0,
            1.0,
            &[],
        );
        let row = output.lines().nth(5).expect("attribute row");
        assert!(
            row.contains("+String field"),
            "cardinality erased a member:\n{output}"
        );
        assert_eq!(
            row.chars().nth(1),
            Some('1'),
            "cardinality had no safe fallback:\n{output}"
        );
    }

    #[test]
    fn parsed_node_icons_remain_visible_in_every_terminal_render_mode() {
        for (source, icon, name) in [
            ("flowchart TB\nA[\"🚀 Launch\"]", "🚀", "Launch"),
            (
                "mindmap\n  root((Cloud))\n    ::icon(fa fa-cloud)",
                "[cloud]",
                "Cloud",
            ),
            (
                "architecture-beta\nservice api(server)[API]",
                "[server]",
                "API",
            ),
        ] {
            let ir = fm_parser::parse(source).ir;
            assert_eq!(ir.nodes.len(), 1, "{source}");
            assert!(ir.nodes[0].icon().is_some(), "fixture must extract an icon");
            let mut layout = layout_diagram(&ir);
            layout.nodes[0].bounds = LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 240.0,
                height: 80.0,
            };
            layout.bounds = layout.nodes[0].bounds;
            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::HalfBlock,
                MermaidRenderMode::Block,
                MermaidRenderMode::Braille,
            ] {
                for tier in [MermaidTier::Compact, MermaidTier::Normal, MermaidTier::Rich] {
                    let config = TermRenderConfig {
                        tier,
                        render_mode: mode,
                        max_label_chars: 80,
                        max_label_lines: 1,
                        ..Default::default()
                    };
                    let rendered =
                        render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 20);
                    assert!(
                        rendered.output.contains(&format!("{icon} {name}")),
                        "{mode:?}/{tier:?}: {}",
                        rendered.output
                    );
                    assert!(
                        rendered
                            .output
                            .lines()
                            .all(|row| row.width() <= rendered.width)
                    );
                    let repeated =
                        render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 20);
                    assert_eq!(rendered.output, repeated.output);
                }
            }
        }
    }

    #[test]
    fn node_icon_captions_preserve_joined_glyphs_links_and_ascii_fallback() {
        let mut ir =
            fm_parser::parse("flowchart TB\nA[Team]\nclick A \"https://example.com/team\"").ir;
        ir.nodes[0].interaction_mut().icon = Some(String::from("👩🏽‍💻"));
        let config = TermRenderConfig {
            link_mode: fm_core::MermaidLinkMode::Footnote,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 20));
        let label = renderer
            .node_display_label(&ir, ir.nodes.first(), "A")
            .unwrap();
        assert_eq!(label, "👩🏽‍💻 Team [1]");
        let fitted = renderer.fit_node_label_line(&ir, ir.nodes.first(), &label, 8);
        assert!(fitted.ends_with(" [1]"), "{fitted}");
        assert!(fitted.width() <= 8);
        assert!(fitted.starts_with("👩🏽‍💻"), "{fitted}");

        let ascii = TermRenderer::new(ResolvedConfig::resolve(
            &TermRenderConfig {
                glyph_mode: fm_core::MermaidGlyphMode::Ascii,
                ..config
            },
            80,
            20,
        ));
        assert_eq!(
            ascii
                .node_display_label(&ir, ir.nodes.first(), "A")
                .unwrap(),
            "[icon] Team [1]"
        );
        ir.nodes[0].interaction_mut().icon = Some(String::from("fa:fa-server\n\u{1b}"));
        let label = ascii
            .node_display_label(&ir, ir.nodes.first(), "A")
            .unwrap();
        assert_eq!(label, "[server] Team [1]");
        assert!(!label.chars().any(char::is_control));
    }

    #[test]
    fn generic_unicode_node_captions_keep_border_columns_in_every_render_mode() {
        // A leading emoji is parsed as a separate node icon. Keep both emoji in the
        // caption here so this test exercises their display columns and grapheme boundaries.
        for text in ["界面缓存", "e\u{301}quipe", "Team 👩🏽‍💻 🏳️‍🌈"] {
            let ir = fm_parser::parse(&format!("flowchart TB\nA[\"{text}\"]")).ir;
            let mut layout = layout_diagram(&ir);
            layout.nodes[0].bounds = LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 240.0,
                height: 80.0,
            };
            layout.bounds = layout.nodes[0].bounds;
            let mut narrow_ir = ir.clone();
            let label = ir.nodes[0].label.unwrap();
            let same_columns = "X".repeat(text.width());
            narrow_ir.labels[label.0].text.clone_from(&same_columns);
            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::HalfBlock,
                MermaidRenderMode::Block,
                MermaidRenderMode::Braille,
            ] {
                let config = TermRenderConfig {
                    tier: MermaidTier::Normal,
                    render_mode: mode,
                    max_label_chars: 80,
                    max_label_lines: 1,
                    ..Default::default()
                };
                let rendered = render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 20);
                let reference =
                    render_diagram_with_layout_and_config(&narrow_ir, &layout, &config, 80, 20);
                assert!(
                    rendered.output.contains(text),
                    "{mode:?}: {}",
                    rendered.output
                );
                assert!(
                    rendered
                        .output
                        .lines()
                        .all(|row| row.width() <= rendered.width)
                );
                assert_eq!(
                    rendered.output.replace(text, &same_columns),
                    reference.output,
                    "{mode:?} displaced geometry around {text:?}"
                );
            }
        }
    }

    #[test]
    fn generic_unicode_cluster_captions_keep_border_columns_in_every_render_mode() {
        let ir = fm_parser::parse("flowchart TB\nsubgraph s[Cluster]\nA[Member]\nend").ir;
        let mut layout = layout_diagram(&ir);
        layout.clusters[0].bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 200.0,
        };
        layout.nodes[0].bounds = LayoutRect {
            x: 120.0,
            y: 80.0,
            width: 120.0,
            height: 60.0,
        };
        layout.bounds = layout.clusters[0].bounds;
        for text in ["系统边界", "e\u{301}quipe", "👩🏽‍💻 🏳️‍🌈"] {
            layout.clusters[0].title = Some(text.to_owned());
            let mut narrow_layout = layout.clone();
            let same_columns = "X".repeat(text.width());
            narrow_layout.clusters[0].title = Some(same_columns.clone());
            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::HalfBlock,
                MermaidRenderMode::Block,
                MermaidRenderMode::Braille,
            ] {
                let config = TermRenderConfig {
                    tier: MermaidTier::Normal,
                    render_mode: mode,
                    max_label_chars: 80,
                    max_label_lines: 1,
                    ..Default::default()
                };
                let rendered =
                    render_diagram_with_layout_and_config(&ir, &layout, &config, 100, 30);
                let reference =
                    render_diagram_with_layout_and_config(&ir, &narrow_layout, &config, 100, 30);
                assert!(
                    rendered.output.contains(text),
                    "{mode:?}: {}",
                    rendered.output
                );
                assert!(
                    rendered
                        .output
                        .lines()
                        .all(|row| row.width() <= rendered.width)
                );
                assert_eq!(
                    rendered.output.replace(text, &same_columns),
                    reference.output,
                    "{mode:?} displaced cluster geometry around {text:?}"
                );
            }
        }
    }

    #[test]
    fn terminal_caption_clipping_preserves_graphemes_and_tiny_widths() {
        for (text, width, expected) in [
            ("界面缓存", 5, "界面…"),
            ("e\u{301}e\u{301}e\u{301}e\u{301}", 3, "e\u{301}e\u{301}…"),
            ("👩🏽‍💻👩🏽‍💻👩🏽‍💻", 5, "👩🏽‍💻👩🏽‍💻…"),
            ("🏳️‍🌈🏳️‍🌈", 3, "🏳️‍🌈…"),
            ("界面", 1, "…"),
            ("界面", 0, ""),
            ("\u{301}", 0, ""),
        ] {
            assert_eq!(fit_cell_text(text, width), expected);
            assert_eq!(
                wrap_cell_label(text, width, 1),
                if width == 0 {
                    Vec::new()
                } else {
                    vec![expected.to_owned()]
                }
            );
        }
        assert!(wrap_cell_label("anything", 4, 0).is_empty());
        assert_eq!(fit_cell_text("two\nrows", 20), "two rows");
    }

    #[test]
    fn blank_only_caption_placement_respects_already_staged_text() {
        let mut row = vec![' '; 12];
        let mut labels = Vec::new();
        stage_cell_label(&mut row, &mut labels, (1, 0), "First", 5, true);
        stage_cell_label(&mut row, &mut labels, (2, 0), "Next", 4, true);
        assert_eq!(
            serialize_cell_labels(&[row.clone()], &labels, true),
            " First"
        );
        stage_cell_label(&mut row, &mut labels, (2, 0), "Next", 4, false);
        assert_eq!(serialize_cell_labels(&[row], &labels, true), "  Next");
    }

    #[test]
    fn unicode_node_clipping_keeps_selection_and_footnote_markers() {
        let ir = fm_parser::parse(
            "flowchart TB\nA[\"界👩🏽‍💻面缓存服务\"]\nclick A \"https://example.com\"",
        )
        .ir;
        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            show_selection: true,
            selected_node: Some(0),
            link_mode: fm_core::MermaidLinkMode::Footnote,
            max_label_chars: 80,
            ..Default::default()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 40, 12));
        let mut node = layout_diagram(&ir).nodes[0].clone();
        node.bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 14.0,
            height: 5.0,
        };
        let mut buffer = CellBuffer::new(40, 12);
        renderer.render_node_cell(
            &mut buffer,
            &ir,
            &node,
            1.0,
            1.0,
            false,
            &ResolvedDiagramStyles::default(),
        );
        let output = buffer.to_output_string();
        assert!(output.contains("▶ 界👩🏽‍💻… [1]"), "{output}");
        assert!(output.lines().all(|row| row.width() <= 40));
        assert_eq!(
            renderer.fit_node_label_line(&ir, ir.nodes.first(), "name [1]", 3),
            "[1]"
        );
        assert!(
            renderer
                .fit_node_label_line(&ir, ir.nodes.first(), "name [1]", 2)
                .is_empty()
        );
    }

    #[test]
    fn debug_panel_preserves_unicode_columns_outside_its_prefix() {
        let tail = "|界面 e\u{301} 👩🏽‍💻|";
        let mut output = format!("x{}\n\n\n{tail}", "界".repeat(10));
        overlay_debug_panel(
            &mut output,
            20,
            4,
            TermDebugMetrics {
                crossings: 0,
                bends: 0,
                symmetry_permille: 1000,
                nodes: 1,
                edges: 0,
                ranks: 1,
                cycles: 0,
            },
        );
        let rows: Vec<_> = output.lines().collect();
        assert_eq!(rows[0], "[layout debug] 界界");
        assert_eq!(rows[3], tail);
        assert!(rows.iter().all(|row| row.width() <= 20));
    }

    #[test]
    #[ignore = "release-only same-binary performance probe"]
    fn compact_label_width_streaming_perf_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const SAMPLE_COUNT: usize = 9;
        const SWEEPS: usize = 16;
        const BOX_WIDTH: usize = 48;
        const BOX_X: usize = 7;

        let patterns = [
            "Node 0042",
            "API gateway",
            "界面 → 缓存",
            "e\u{301}quipe worker",
            "Δ-state_17",
            "🦀 render worker",
            "مرحبا service",
            "request\nresponse",
        ];
        let labels: Vec<String> = (0..4_096)
            .map(|index| format!("{}-{index}", patterns[index % patterns.len()]))
            .collect();

        fn centered_cell_stream(
            labels: &[String],
            width: impl Fn(&str) -> usize,
        ) -> Vec<(usize, usize, usize, char)> {
            let mut cells = Vec::new();
            for (label_index, label) in labels.iter().enumerate() {
                for (line_index, line) in label.lines().enumerate() {
                    let label_x = BOX_X + (BOX_WIDTH.saturating_sub(width(line))) / 2;
                    cells.extend(
                        line.chars()
                            .enumerate()
                            .map(|(offset, ch)| (label_index, line_index, label_x + offset, ch)),
                    );
                }
            }
            cells
        }

        fn measure(labels: &[String], width: impl Fn(&str) -> usize) -> (u128, u64) {
            let started = Instant::now();
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            for _ in 0..SWEEPS {
                for label in labels {
                    for line in black_box(label.as_str()).lines() {
                        let label_width = black_box(width(black_box(line)));
                        let label_x = BOX_X + (BOX_WIDTH.saturating_sub(label_width)) / 2;
                        digest ^= label_width as u64;
                        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                        digest ^= label_x as u64;
                        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                        for (offset, ch) in line.chars().enumerate() {
                            digest ^= ((label_x + offset) as u64).rotate_left(32)
                                ^ u64::from(u32::from(ch));
                            digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                        }
                    }
                }
            }
            (started.elapsed().as_nanos(), black_box(digest))
        }

        assert_eq!(
            centered_cell_stream(&labels, owned_compact_label_width_reference),
            centered_cell_stream(&labels, compact_label_width),
        );

        let mut baseline_samples = Vec::with_capacity(SAMPLE_COUNT);
        let mut candidate_samples = Vec::with_capacity(SAMPLE_COUNT);
        let mut expected_digest = None;
        for sample in 0..SAMPLE_COUNT {
            let (baseline, candidate) = if sample % 2 == 0 {
                (
                    measure(&labels, owned_compact_label_width_reference),
                    measure(&labels, compact_label_width),
                )
            } else {
                let candidate = measure(&labels, compact_label_width);
                let baseline = measure(&labels, owned_compact_label_width_reference);
                (baseline, candidate)
            };
            assert_eq!(candidate.1, baseline.1);
            assert_eq!(*expected_digest.get_or_insert(baseline.1), baseline.1);
            baseline_samples.push(baseline.0);
            candidate_samples.push(candidate.0);
        }

        baseline_samples.sort_unstable();
        candidate_samples.sort_unstable();
        let baseline_median = baseline_samples[SAMPLE_COUNT / 2];
        let candidate_median = candidate_samples[SAMPLE_COUNT / 2];
        let improvement = (1.0 - candidate_median as f64 / baseline_median as f64) * 100.0;

        eprintln!("baseline_ns={baseline_samples:?}");
        eprintln!("candidate_ns={candidate_samples:?}");
        eprintln!(
            "PERF compact_terminal_label_width baseline_median_ns={baseline_median} candidate_median_ns={candidate_median} improvement_pct={improvement:.3} parity=exact rounds={SAMPLE_COUNT} labels={} sweeps={SWEEPS} digest={:016x}",
            labels.len(),
            expected_digest.expect("at least one performance sample")
        );
    }

    #[test]
    fn cell_buffer_direct_output_matches_display() {
        for (width, height) in [(0, 0), (0, 3), (1, 1), (12, 4)] {
            let mut buffer = CellBuffer::new(width, height);
            if width >= 12 && height >= 4 {
                buffer.set_string(1, 0, "Node A");
                buffer.set_string(1, 1, "界面 → 缓存");
                buffer.set_string(1, 2, "a\tb\u{00a0}\u{2003}");
                buffer.set_string(0, 3, "full-row-1234");
            }
            assert_eq!(
                buffer.to_output_string(),
                buffer.to_string(),
                "direct output changed Display semantics for {width}x{height} buffer"
            );
        }
    }

    #[test]
    #[ignore = "release-only same-binary performance probe"]
    fn cell_buffer_direct_output_perf_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const SAMPLE_COUNT: usize = 9;
        const ITERATIONS: usize = 512;
        const WIDTH: usize = 160;
        const HEIGHT: usize = 72;

        let mut buffer = CellBuffer::new(WIDTH, HEIGHT);
        for row in 0..HEIGHT {
            match row % 7 {
                0 => buffer.set_string(2, row, "service_0042 --> cache"),
                1 => buffer.set_string(3, row, "界面 → 缓存 🦀"),
                2 => buffer.set_string(4, row, "internal   spaces remain"),
                3 => buffer.set_string(5, row, "a\tb\u{00a0}c\u{2003}"),
                4 => buffer.set_string(1, row, "request\u{2003}\u{00a0}"),
                5 => {}
                _ => {
                    for column in 0..WIDTH {
                        buffer.set(column, row, if column % 17 == 0 { '┼' } else { '─' });
                    }
                }
            }
        }

        let baseline_output = buffer.to_string();
        let candidate_output = buffer.to_output_string();
        assert_eq!(candidate_output, baseline_output);

        fn measure(buffer: &CellBuffer, serializer: impl Fn(&CellBuffer) -> String) -> (u128, u64) {
            let started = Instant::now();
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            for iteration in 0..ITERATIONS {
                let output = black_box(serializer(black_box(buffer)));
                let bytes = black_box(output.as_bytes());
                digest ^= bytes.len() as u64;
                if !bytes.is_empty() {
                    digest ^= u64::from(bytes[(iteration * 131) % bytes.len()]);
                }
                digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                black_box(output);
            }
            (started.elapsed().as_nanos(), black_box(digest))
        }

        let mut baseline_samples = Vec::with_capacity(SAMPLE_COUNT);
        let mut candidate_samples = Vec::with_capacity(SAMPLE_COUNT);
        let mut expected_digest = None;
        for sample in 0..SAMPLE_COUNT {
            let (baseline, candidate) = if sample % 2 == 0 {
                (
                    measure(&buffer, CellBuffer::to_string),
                    measure(&buffer, CellBuffer::to_output_string),
                )
            } else {
                let candidate = measure(&buffer, CellBuffer::to_output_string);
                let baseline = measure(&buffer, CellBuffer::to_string);
                (baseline, candidate)
            };
            assert_eq!(candidate.1, baseline.1);
            assert_eq!(*expected_digest.get_or_insert(baseline.1), baseline.1);
            baseline_samples.push(baseline.0);
            candidate_samples.push(candidate.0);
        }

        baseline_samples.sort_unstable();
        candidate_samples.sort_unstable();
        let baseline_median = baseline_samples[SAMPLE_COUNT / 2];
        let candidate_median = candidate_samples[SAMPLE_COUNT / 2];
        let improvement = (1.0 - candidate_median as f64 / baseline_median as f64) * 100.0;

        eprintln!("baseline_ns={baseline_samples:?}");
        eprintln!("candidate_ns={candidate_samples:?}");
        eprintln!(
            "PERF terminal_cell_buffer_direct_output baseline_median_ns={baseline_median} candidate_median_ns={candidate_median} improvement_pct={improvement:.3} parity=exact rounds={SAMPLE_COUNT} iterations={ITERATIONS} dimensions={WIDTH}x{HEIGHT} digest={:016x}",
            expected_digest.expect("at least one performance sample")
        );
    }

    #[test]
    fn renders_sequence_origin_cluster_titles_in_cell_mode() {
        let ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            ..Default::default()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 40, 12));
        let mut buffer = CellBuffer::new(40, 12);
        let cluster = LayoutClusterBox {
            cluster_index: 0,
            span: Default::default(),
            title: Some("Ops".to_string()),
            color: None,
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 20.0,
                height: 8.0,
            },
        };

        renderer.render_cluster_cell(
            &mut buffer,
            &ir,
            &cluster,
            1.0,
            1.0,
            &ResolvedDiagramStyles::default(),
        );

        assert!(buffer.to_string().contains("Ops"));
    }

    #[test]
    fn sequence_tiny_scaled_activation_bars_still_render() {
        let ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        let layout = DiagramLayout {
            nodes: Vec::new(),
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: Vec::new(),
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 1_000.0,
                height: 1_000.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions {
                activation_bars: vec![LayoutActivationBar {
                    participant_index: 0,
                    depth: 0,
                    bounds: LayoutRect {
                        x: 100.0,
                        y: 100.0,
                        width: 10.0,
                        height: 10.0,
                    },
                }],
                ..Default::default()
            },
            dirty_regions: Vec::new(),
        };
        let mut inactive = layout.clone();
        inactive.extensions.activation_bars.clear();
        for (mode, glyph_mode) in [
            (MermaidRenderMode::Block, fm_core::MermaidGlyphMode::Unicode),
            (
                MermaidRenderMode::CellOnly,
                fm_core::MermaidGlyphMode::Unicode,
            ),
            (
                MermaidRenderMode::CellOnly,
                fm_core::MermaidGlyphMode::Ascii,
            ),
        ] {
            let config = TermRenderConfig {
                tier: MermaidTier::Normal,
                render_mode: mode,
                glyph_mode,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 10, 10);
            assert!(
                result.output.chars().any(|ch| !ch.is_whitespace()),
                "{mode:?}: {}",
                result.output
            );
            let control = render_diagram_with_layout_and_config(&ir, &inactive, &config, 10, 10);
            assert!(
                control
                    .output
                    .chars()
                    .all(|ch| ch == '\n' || blank_terminal_cell(ch))
            );
            if mode == MermaidRenderMode::CellOnly {
                assert!(
                    result
                        .output
                        .contains(BoxGlyphs::for_mode(glyph_mode).block_full)
                );
            }
        }
    }

    fn sequence_central_marker_fixture(points: &[(f32, f32)]) -> (MermaidDiagramIr, DiagramLayout) {
        let ir = fm_parser::parse("sequenceDiagram\nAlice-->>Bob:").ir;
        let mut layout = layout_diagram(&ir);
        // Isolate message geometry: activation bars and headers must not make a missing dot
        // look present, and fitting must not hide a misplaced endpoint at this known scale.
        layout.nodes.clear();
        layout.extensions = LayoutExtensions::default();
        layout.edges[0].points = points
            .iter()
            .map(|&(x, y)| fm_layout::LayoutPoint { x, y })
            .collect();
        layout.bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 80.0,
            height: 24.0,
        };
        (ir, layout)
    }

    #[test]
    fn sequence_central_connections_preserve_direction_and_arrows_in_cell_mode() {
        use fm_core::SequenceCentralConnection::{Both, Source, Target};

        for glyph_mode in [
            fm_core::MermaidGlyphMode::Unicode,
            fm_core::MermaidGlyphMode::Ascii,
        ] {
            let config = TermRenderConfig {
                tier: MermaidTier::Normal,
                render_mode: MermaidRenderMode::CellOnly,
                glyph_mode,
                show_labels: false,
                padding: 0,
                ..Default::default()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
            let glyph = if glyph_mode == fm_core::MermaidGlyphMode::Ascii {
                'o'
            } else {
                '●'
            };
            for reverse in [false, true] {
                let (from, to) = if reverse { (50, 10) } else { (10, 50) };
                let (mut ir, layout) =
                    sequence_central_marker_fixture(&[(from as f32, 8.0), (to as f32, 8.0)]);
                for connection in [None, Some(Source), Some(Target), Some(Both)] {
                    ir.edges[0].extras_mut().sequence_central_connection = connection;
                    for arrow in [ArrowType::DottedArrow, ArrowType::DoubleDottedArrow] {
                        ir.edges[0].arrow = arrow;
                        let result = renderer.render_cell_mode(&ir, &layout, 80, 24, 1.0, 1.0);
                        let row: Vec<_> = result.output.lines().nth(8).unwrap().chars().collect();
                        let source = connection.is_some_and(|connection| connection.has_source());
                        let target = connection.is_some_and(|connection| connection.has_target());
                        assert_eq!(
                            result.output.matches(glyph).count(),
                            usize::from(source) + usize::from(target),
                            "{glyph_mode:?}/{connection:?}/{arrow:?}/reverse={reverse}: {}",
                            result.output,
                        );
                        if source {
                            assert_eq!(row[from], glyph);
                        }
                        if target {
                            assert_eq!(row[to], glyph);
                        }
                        let inward_target = if reverse { to + 1 } else { to - 1 };
                        let target_col = if target { inward_target } else { to };
                        assert_eq!(
                            row[target_col],
                            if reverse {
                                renderer.edge_glyphs.arrow_left
                            } else {
                                renderer.edge_glyphs.arrow_right
                            },
                            "{}",
                            result.output,
                        );
                        if arrow == ArrowType::DoubleDottedArrow {
                            let inward_source = if reverse { from - 1 } else { from + 1 };
                            let source_col = if source { inward_source } else { from };
                            assert_eq!(
                                row[source_col],
                                if reverse {
                                    renderer.edge_glyphs.arrow_right
                                } else {
                                    renderer.edge_glyphs.arrow_left
                                },
                                "{}",
                                result.output,
                            );
                        }
                        if glyph_mode == fm_core::MermaidGlyphMode::Ascii {
                            assert!(result.output.is_ascii());
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn sequence_dual_central_self_connections_keep_both_legs_and_return_arrow() {
        let (mut ir, layout) = sequence_central_marker_fixture(&[
            (10.0, 6.0),
            (50.0, 6.0),
            (50.0, 10.0),
            (10.0, 10.0),
        ]);
        ir.edges[0].extras_mut().sequence_central_connection =
            Some(fm_core::SequenceCentralConnection::Both);
        let config = TermRenderConfig {
            render_mode: MermaidRenderMode::CellOnly,
            show_labels: false,
            padding: 2,
            ..Default::default()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        let result = renderer.render_cell_mode(&ir, &layout, 80, 24, 1.0, 1.0);
        let rows: Vec<Vec<_>> = result
            .output
            .lines()
            .map(|line| line.chars().collect())
            .collect();
        assert_eq!(result.output.matches('●').count(), 2, "{}", result.output);
        assert_eq!(rows[8][12], '●');
        assert_eq!(rows[12][12], '●');
        assert_eq!(rows[12][13], renderer.edge_glyphs.arrow_left);
    }

    #[test]
    fn sequence_central_connections_survive_tight_cell_compression() {
        use fm_core::SequenceCentralConnection::{Both, Source, Target};
        let (mut ir, layout) = sequence_central_marker_fixture(&[(10.0, 8.0), (11.0, 8.0)]);
        ir.edges[0].arrow = ArrowType::DoubleArrow;
        let config = TermRenderConfig {
            render_mode: MermaidRenderMode::CellOnly,
            show_labels: false,
            padding: 0,
            ..Default::default()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        for (connection, expected) in [(Both, "●●"), (Source, "●▶"), (Target, "◀●")] {
            ir.edges[0].extras_mut().sequence_central_connection = Some(connection);
            let result = renderer.render_cell_mode(&ir, &layout, 80, 24, 1.0, 1.0);
            assert!(
                result.output.contains(expected),
                "{connection:?} changed the opposite endpoint: {}",
                result.output
            );
        }
    }

    #[test]
    fn sequence_central_connection_arrows_stay_on_diagonal_shafts() {
        let (mut ir, layout) = sequence_central_marker_fixture(&[(10.0, 4.0), (26.0, 20.0)]);
        ir.edges[0].arrow = ArrowType::DoubleArrow;
        ir.edges[0].extras_mut().sequence_central_connection =
            Some(fm_core::SequenceCentralConnection::Both);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                show_labels: false,
                padding: 0,
                ..TermRenderConfig::rich()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
            let result = if mode == MermaidRenderMode::CellOnly {
                renderer.render_cell_mode(&ir, &layout, 80, 24, 1.0, 1.0)
            } else {
                renderer.render_subcell_mode(&ir, &layout, 80, 24, 1.0, 1.0)
            };
            let mut arrows = 0;
            for (y, row) in result.output.lines().enumerate() {
                for (x, glyph) in row.chars().enumerate() {
                    if matches!(glyph, '▲' | '▼') {
                        arrows += 1;
                        assert_eq!(
                            x,
                            y + 6,
                            "{mode:?} moved an arrow off its shaft: {}",
                            result.output
                        );
                        assert!((11..26).contains(&x));
                    }
                }
            }
            assert_eq!(arrows, 2, "{mode:?}: {}", result.output);
        }
    }

    #[test]
    fn supplied_sequence_central_dots_share_signed_padding_with_arrows_and_shafts() {
        for reverse in [false, true] {
            let points = if reverse {
                [(15.0, 5.0), (-1.0, 5.0)]
            } else {
                [(-1.0, 5.0), (15.0, 5.0)]
            };
            let (mut ir, mut layout) = sequence_central_marker_fixture(&points);
            ir.direction = GraphDirection::LR;
            ir.edges[0].arrow = ArrowType::DoubleArrow;
            ir.edges[0].extras_mut().sequence_central_connection =
                Some(fm_core::SequenceCentralConnection::Both);
            // These are the fitter's minimum LR content dimensions, giving scale=1 in every
            // tier. The negative endpoint is still visible inside the two-column padding.
            layout.bounds.width = 20.0;
            layout.bounds.height = 10.0;
            for tier in [MermaidTier::Compact, MermaidTier::Normal, MermaidTier::Rich] {
                let config = TermRenderConfig {
                    tier,
                    render_mode: MermaidRenderMode::CellOnly,
                    show_labels: false,
                    padding: 2,
                    ..Default::default()
                };
                let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 24);
                let row: Vec<_> = result.output.lines().nth(7).unwrap().chars().collect();
                assert_eq!((row[1], row[2]), ('●', '◀'), "{tier:?}: {}", result.output);
                assert_eq!(
                    (row[16], row[17]),
                    ('▶', '●'),
                    "{tier:?}: {}",
                    result.output
                );
                assert!(row[3..16].iter().all(|&cell| cell == '─'));
                assert_eq!(result.output.matches('●').count(), 2);
                assert_eq!(result.output.matches('◀').count(), 1);
                assert_eq!(result.output.matches('▶').count(), 1);
            }
        }
    }

    #[test]
    fn sequence_central_connection_arrows_share_fractional_scale_rounding() {
        let (mut ir, layout) = sequence_central_marker_fixture(&[(10.0, 8.0), (50.0, 8.0)]);
        ir.edges[0].arrow = ArrowType::DoubleArrow;
        ir.edges[0].extras_mut().sequence_central_connection =
            Some(fm_core::SequenceCentralConnection::Both);
        let config = TermRenderConfig {
            render_mode: MermaidRenderMode::CellOnly,
            show_labels: false,
            padding: 0,
            ..TermRenderConfig::rich()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        let result = renderer.render_cell_mode(&ir, &layout, 80, 24, 0.7, 1.0);
        let row: Vec<_> = result.output.lines().nth(8).unwrap().chars().collect();
        assert_eq!((row[7], row[8]), ('●', '◀'), "{}", result.output);
        assert_eq!((row[34], row[35]), ('▶', '●'), "{}", result.output);
        assert_eq!(result.output.matches('◀').count(), 1);
        assert_eq!(result.output.matches('▶').count(), 1);
        ir.edges[0].extras_mut().sequence_central_connection = None;
        let result = renderer.render_cell_mode(&ir, &layout, 80, 24, 0.7, 1.0);
        let row: Vec<_> = result.output.lines().nth(8).unwrap().chars().collect();
        assert_eq!((row[7], row[35]), ('◀', '▶'), "{}", result.output);
    }

    #[test]
    fn supplied_sequence_central_dots_cull_extreme_endpoints_and_keep_boundary_pixels() {
        for mode in [
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Braille,
        ] {
            let config = TermRenderConfig {
                tier: MermaidTier::Rich,
                render_mode: mode,
                show_labels: false,
                padding: 2,
                ..Default::default()
            };
            for far in [f32::MAX / 16.0, f32::MAX, -f32::MAX / 16.0, -f32::MAX] {
                for reverse in [false, true] {
                    let points = if reverse {
                        [(far, 5.0), (8.0, 5.0)]
                    } else {
                        [(8.0, 5.0), (far, 5.0)]
                    };
                    let (mut ir, mut layout) = sequence_central_marker_fixture(&points);
                    ir.direction = GraphDirection::LR;
                    ir.edges[0].arrow = ArrowType::DoubleArrow;
                    ir.edges[0].extras_mut().sequence_central_connection =
                        Some(fm_core::SequenceCentralConnection::Both);
                    layout.bounds.width = 20.0;
                    layout.bounds.height = 10.0;
                    let result =
                        render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 24);
                    let above: Vec<_> = result.output.lines().nth(6).unwrap().chars().collect();
                    assert!(
                        above
                            .get(10)
                            .is_some_and(|&cell| !blank_terminal_cell(cell)),
                        "{mode:?}/reverse={reverse}: visible central dot was lost"
                    );
                }
            }

            let (mut ir, mut layout) = sequence_central_marker_fixture(&[(-3.0, 5.0), (12.0, 5.0)]);
            ir.direction = GraphDirection::LR;
            ir.edges[0].arrow = ArrowType::DoubleArrow;
            ir.edges[0].extras_mut().sequence_central_connection =
                Some(fm_core::SequenceCentralConnection::Both);
            layout.bounds.width = 20.0;
            layout.bounds.height = 10.0;
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 24);
            let above = result.output.lines().nth(6).unwrap();
            assert!(
                above
                    .chars()
                    .next()
                    .is_some_and(|cell| !blank_terminal_cell(cell)),
                "{mode:?}: a partially visible boundary dot was culled"
            );
            ir.edges[0].extras_mut().sequence_central_connection = None;
            let ordinary = render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 24);
            assert!(
                ordinary
                    .output
                    .lines()
                    .nth(6)
                    .unwrap()
                    .chars()
                    .all(blank_terminal_cell)
            );
        }
    }

    #[test]
    fn sequence_central_connections_fill_visible_dots_in_every_subcell_mode() {
        use fm_core::SequenceCentralConnection::{Both, Source, Target};

        for mode in [
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Braille,
        ] {
            let config = TermRenderConfig {
                tier: MermaidTier::Rich,
                render_mode: mode,
                show_labels: false,
                padding: 0,
                ..Default::default()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
            for reverse in [false, true] {
                let (from, to) = if reverse { (50, 10) } else { (10, 50) };
                let (mut ir, layout) =
                    sequence_central_marker_fixture(&[(from as f32, 8.0), (to as f32, 8.0)]);
                let ordinary = renderer.render_subcell_mode(&ir, &layout, 80, 24, 1.0, 1.0);
                for connection in [Source, Target, Both] {
                    ir.edges[0].extras_mut().sequence_central_connection = Some(connection);
                    let result = renderer.render_subcell_mode(&ir, &layout, 80, 24, 1.0, 1.0);
                    assert_ne!(result.output, ordinary.output, "{mode:?}/{connection:?}");
                    assert!(
                        result.output.contains(if reverse { '◀' } else { '▶' }),
                        "{mode:?}/{connection:?} lost its message arrow: {}",
                        result.output
                    );
                    // The row above the message is empty for a plain stroke. A filled circle
                    // extends into it only at the endpoint(s) requested by the source.
                    let row: Vec<_> = result.output.lines().nth(7).unwrap().chars().collect();
                    for (col, marked) in [
                        (from, connection.has_source()),
                        (to, connection.has_target()),
                    ] {
                        let filled = row.get(col).is_some_and(|ch| !blank_terminal_cell(*ch));
                        assert_eq!(
                            filled, marked,
                            "{mode:?}/{connection:?}/reverse={reverse}: {}",
                            result.output,
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn sequence_created_target_connections_survive_headers_and_labels_in_actual_rendering() {
        let parsed = fm_parser::parse(
            "sequenceDiagram\nhide footbox\nautonumber\nparticipant Alice\n\
             Alice->>Alice: Prepare\ncreate participant Bob as BBB<br/>BBB<br/>BBB\n\
             Alice->>()Bob: Start\nBob-->>Alice: Ready\n",
        );
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let ir = parsed.ir;
        let layout = layout_diagram(&ir);
        let path = layout
            .edges
            .iter()
            .find(|edge| edge.edge_index == 1)
            .unwrap();
        let marker = fm_layout::LayoutSequenceCentralMarker::for_edge(
            &ir,
            path,
            &fm_core::FontMetrics::default_metrics(),
        )
        .next()
        .unwrap();
        let created = layout
            .nodes
            .iter()
            .find(|node| node.node_index == 1)
            .unwrap();
        assert!((marker.center.x - created.bounds.center().x).abs() < 0.01);
        assert!((marker.center.y - created.bounds.center().y).abs() < 0.01);

        for (mode, glyph_mode) in [
            (
                MermaidRenderMode::CellOnly,
                fm_core::MermaidGlyphMode::Unicode,
            ),
            (
                MermaidRenderMode::CellOnly,
                fm_core::MermaidGlyphMode::Ascii,
            ),
            (MermaidRenderMode::Block, fm_core::MermaidGlyphMode::Unicode),
            (
                MermaidRenderMode::HalfBlock,
                fm_core::MermaidGlyphMode::Unicode,
            ),
            (
                MermaidRenderMode::Braille,
                fm_core::MermaidGlyphMode::Unicode,
            ),
        ] {
            let config = TermRenderConfig {
                tier: MermaidTier::Normal,
                render_mode: mode,
                glyph_mode,
                max_width: 240,
                max_height: 160,
                padding: 2,
                ..Default::default()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 240, 160));
            let result = renderer.render_layout(&ir, &layout);
            let (x, y) = renderer.map_layout_point_to_cells(&layout, ir.direction, marker.center);
            let glyph = result
                .output
                .lines()
                .nth(y)
                .and_then(|row| row.chars().nth(x))
                .unwrap();
            if mode == MermaidRenderMode::CellOnly {
                assert_eq!(
                    glyph,
                    if glyph_mode == fm_core::MermaidGlyphMode::Ascii {
                        'o'
                    } else {
                        '●'
                    },
                    "{mode:?}/{glyph_mode:?}: {}",
                    result.output,
                );
            } else {
                assert!(
                    matches!(glyph, '\u{2580}'..='\u{259f}' | '\u{2800}'..='\u{28ff}')
                        && !blank_terminal_cell(glyph),
                    "the marker was replaced by its participant label in {mode:?}: {}",
                    result.output,
                );
            }
            assert!(
                result.output.contains("2 Start"),
                "{mode:?}: {}",
                result.output
            );
        }
    }

    #[test]
    fn sequence_cell_lifelines_end_at_the_padded_destroy_marker() {
        let ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        let top = fm_layout::LayoutPoint { x: 31.0, y: 20.0 };
        let bottom = fm_layout::LayoutPoint { x: 31.0, y: 60.0 };
        let layout = DiagramLayout {
            nodes: Vec::new(),
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: Vec::new(),
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions {
                bands: vec![fm_layout::LayoutBand {
                    kind: fm_layout::LayoutBandKind::Lane,
                    label: "Temporary".to_string(),
                    bounds: LayoutRect {
                        x: 30.0,
                        y: 20.0,
                        width: 2.0,
                        height: 40.0,
                    },
                }],
                sequence_lifecycle_markers: vec![fm_layout::LayoutSequenceLifecycleMarker {
                    participant_index: 0,
                    kind: fm_layout::LayoutSequenceLifecycleMarkerKind::Destroy,
                    center: bottom,
                    size: 12.0,
                }],
                ..Default::default()
            },
            dirty_regions: Vec::new(),
        };
        for (tier, glyph_mode, fidelity_override) in [
            (
                MermaidTier::Normal,
                fm_core::MermaidGlyphMode::Unicode,
                None,
            ),
            (
                MermaidTier::Compact,
                fm_core::MermaidGlyphMode::Unicode,
                None,
            ),
            (MermaidTier::Compact, fm_core::MermaidGlyphMode::Ascii, None),
            (
                MermaidTier::Compact,
                fm_core::MermaidGlyphMode::Unicode,
                Some(fm_core::MermaidFidelity::Outline),
            ),
        ] {
            let config = TermRenderConfig {
                tier,
                render_mode: MermaidRenderMode::CellOnly,
                glyph_mode,
                fidelity_override,
                max_width: 100,
                max_height: 100,
                padding: 3,
                show_labels: false,
                ..Default::default()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 100, 100));
            let result = renderer.render_layout(&ir, &layout);
            let (col, first_row) = renderer.map_layout_point_to_cells(&layout, ir.direction, top);
            let (end_col, last_row) =
                renderer.map_layout_point_to_cells(&layout, ir.direction, bottom);
            assert_eq!(col, end_col);
            let rows: Vec<_> = result.output.split('\n').collect();
            assert_eq!(rows.len(), result.height);
            for (row_index, row) in rows.iter().enumerate() {
                let cell = row.chars().nth(col).unwrap_or(' ');
                let expected = if row_index == last_row {
                    'X'
                } else if (first_row..last_row).contains(&row_index) {
                    EdgeGlyphs::for_mode(glyph_mode).dotted_v
                } else {
                    ' '
                };
                assert_eq!(
                    cell, expected,
                    "{tier:?}/{glyph_mode:?} has the wrong lifetime at row {row_index}:\n{}",
                    result.output
                );
            }
            assert!(!result.output.contains("Temporary"));
        }
    }

    #[test]
    fn renders_sequence_destroy_marker_in_cell_mode() {
        let ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        let layout = DiagramLayout {
            nodes: Vec::new(),
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: Vec::new(),
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 40.0,
                height: 20.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions {
                sequence_lifecycle_markers: vec![fm_layout::LayoutSequenceLifecycleMarker {
                    participant_index: 0,
                    kind: fm_layout::LayoutSequenceLifecycleMarkerKind::Destroy,
                    center: fm_layout::LayoutPoint { x: 12.0, y: 8.0 },
                    size: 6.0,
                }],
                ..Default::default()
            },
            dirty_regions: Vec::new(),
        };
        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            ..Default::default()
        };

        let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 40, 20);

        assert!(result.output.contains('X'));
    }

    #[test]
    fn typed_sequence_participants_keep_names_in_initial_creation_and_mirror_headers() {
        for kind in [
            "actor",
            "boundary",
            "control",
            "entity",
            "database",
            "collections",
            "queue",
        ] {
            let source = format!(
                "sequenceDiagram\nparticipant A {{\"type\":\"{kind}\",\"alias\":\"Requester\"}}\n\
                 create participant B {{\"type\":\"{kind}\",\"alias\":\"Worker\"}}\n\
                 A->>B: start\n"
            );
            let mut ir = fm_parser::parse(&source).ir;
            assert_eq!(ir.nodes.len(), 2, "{kind} must parse as two participants");
            ir.meta.init.config.sequence_mirror_actors = Some(true);
            let layout = layout_diagram(&ir);
            assert_eq!(layout.extensions.sequence_mirror_headers.len(), 2);
            let initial = layout
                .nodes
                .iter()
                .find(|node| node.node_id == "A")
                .unwrap();
            let created = layout
                .nodes
                .iter()
                .find(|node| node.node_id == "B")
                .unwrap();
            assert!(
                created.bounds.y > initial.bounds.y,
                "{kind}: creation header is deferred"
            );

            for mode in [
                MermaidRenderMode::CellOnly,
                MermaidRenderMode::Braille,
                MermaidRenderMode::Block,
                MermaidRenderMode::HalfBlock,
            ] {
                let config = TermRenderConfig {
                    tier: MermaidTier::Normal,
                    render_mode: mode,
                    max_label_chars: 64,
                    ..Default::default()
                };
                let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 120, 60);
                for name in ["Requester", "Worker"] {
                    assert_eq!(
                        result.output.matches(name).count(),
                        2,
                        "{kind} {mode:?}: initial/created name and its mirror must survive:\n{}",
                        result.output
                    );
                }
                if mode == MermaidRenderMode::CellOnly {
                    assert_eq!(
                        result.output.matches(&format!("[{kind}]")).count(),
                        4,
                        "each cell header must disclose its type:\n{}",
                        result.output
                    );
                }
            }
        }
    }

    #[test]
    fn typed_sequence_participants_have_distinct_subcell_symbols() {
        for mode in [
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                ..TermRenderConfig::rich()
            };
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 160, 60));
            let mut symbols = std::collections::BTreeSet::new();
            for kind in [
                "actor",
                "boundary",
                "control",
                "entity",
                "database",
                "collections",
                "queue",
            ] {
                let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
                ir.nodes.push(IrNode {
                    id: "Alice".to_owned(),
                    classes: vec![format!("sequence-participant-{kind}")],
                    ..Default::default()
                });
                let node = LayoutNodeBox {
                    node_index: 0,
                    node_id: "Alice".to_owned(),
                    rank: 0,
                    order: 0,
                    span: Default::default(),
                    bounds: LayoutRect {
                        x: 0.0,
                        y: 0.0,
                        width: 120.0,
                        height: 100.0,
                    },
                };
                let mut canvas = Canvas::new(160, 60, mode);
                renderer.render_node_canvas(&mut canvas, &ir, &node, 1.0, 1.0, 0, 0, 0);
                let grid = canvas.render_char_grid();
                assert!(
                    grid.iter().flatten().any(|ch| !blank_terminal_cell(*ch)),
                    "{kind} {mode:?}: empty symbol"
                );
                assert!(
                    !canvas.get_pixel(0, 0),
                    "{kind} must not retain the generic box border"
                );
                assert!(
                    symbols.insert(grid),
                    "{kind} {mode:?}: duplicate participant symbol"
                );
            }
            assert_eq!(symbols.len(), 7);
        }
    }

    #[test]
    fn typed_sequence_compact_cells_keep_distinct_symbols_and_unicode_names() {
        let config = TermRenderConfig {
            max_label_chars: 64,
            ..TermRenderConfig::compact()
        };
        let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 80, 24));
        for (kind, symbol) in [
            ("actor", "o/\\"),
            ("boundary", "|o"),
            ("control", "^o"),
            ("entity", "o_"),
            ("database", "[=]"),
            ("collections", "[+]"),
            ("queue", "(=)"),
        ] {
            let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
            ir.labels.push(IrLabel {
                text: "界e\u{301}".to_owned(),
                ..Default::default()
            });
            ir.nodes.push(IrNode {
                id: "User".to_owned(),
                label: Some(IrLabelId(0)),
                classes: vec![format!("sequence-participant-{kind}")],
                ..Default::default()
            });
            let node = LayoutNodeBox {
                node_index: 0,
                node_id: "User".to_owned(),
                rank: 0,
                order: 0,
                span: Default::default(),
                bounds: LayoutRect {
                    x: 0.0,
                    y: 0.0,
                    width: 120.0,
                    height: 100.0,
                },
            };
            let mut buffer = CellBuffer::new(20, 24);
            renderer.render_node_cell(
                &mut buffer,
                &ir,
                &node,
                0.04,
                0.15,
                false,
                &ResolvedDiagramStyles::default(),
            );
            let output = buffer.to_output_string();
            assert!(
                output.contains(symbol),
                "{kind}: compact symbol lost:\n{output}"
            );
            assert!(
                output.contains("界e\u{301}"),
                "{kind}: Unicode name lost:\n{output}"
            );
        }
    }

    #[test]
    fn renders_sequence_mirror_headers_in_cell_mode() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        ir.labels.push(fm_core::IrLabel {
            text: "Alice".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "Alice".to_string(),
            label: Some(fm_core::IrLabelId(0)),
            ..Default::default()
        });

        let layout = DiagramLayout {
            nodes: vec![LayoutNodeBox {
                node_index: 0,
                node_id: "Alice".to_string(),
                rank: 0,
                order: 0,
                span: Default::default(),
                bounds: LayoutRect {
                    x: 2.0,
                    y: 0.0,
                    width: 12.0,
                    height: 3.0,
                },
            }],
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: Vec::new(),
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 20.0,
                height: 12.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions {
                sequence_mirror_headers: vec![LayoutNodeBox {
                    node_index: 0,
                    node_id: "Alice".to_string(),
                    rank: 1,
                    order: 0,
                    span: Default::default(),
                    bounds: LayoutRect {
                        x: 2.0,
                        y: 8.0,
                        width: 12.0,
                        height: 3.0,
                    },
                }],
                ..Default::default()
            },
            dirty_regions: Vec::new(),
        };
        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            ..Default::default()
        };

        let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 40, 20);

        assert!(result.output.matches("Alice").count() >= 2);
    }

    #[test]
    fn hide_footbox_suppresses_sequence_mirror_headers_in_cell_mode() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        ir.meta.init.config.sequence_mirror_actors = Some(true);
        ir.sequence_meta = Some(fm_core::IrSequenceMeta {
            hide_footbox: true,
            ..Default::default()
        });
        ir.labels.push(fm_core::IrLabel {
            text: "Alice".to_string(),
            ..Default::default()
        });
        ir.labels.push(fm_core::IrLabel {
            text: "Bob".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "Alice".to_string(),
            label: Some(fm_core::IrLabelId(0)),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "Bob".to_string(),
            label: Some(fm_core::IrLabelId(1)),
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            ..Default::default()
        });

        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::CellOnly,
            ..Default::default()
        };
        let result = render_diagram_with_config(&ir, &config, 60, 20);

        assert_eq!(result.output.matches("Alice").count(), 1);
        assert_eq!(result.output.matches("Bob").count(), 1);
    }

    #[test]
    fn sequence_autonumber_uses_configured_start_and_increment_in_block_mode() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        ir.sequence_meta = Some(fm_core::IrSequenceMeta {
            autonumber: true,
            autonumber_start: 10,
            autonumber_increment: 5,
            ..Default::default()
        });
        ir.labels.push(fm_core::IrLabel {
            text: "Ping".to_string(),
            ..Default::default()
        });
        ir.labels.push(fm_core::IrLabel {
            text: "Pong".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "Alice".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "Bob".to_string(),
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            label: Some(fm_core::IrLabelId(0)),
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(1)),
            to: IrEndpoint::Node(IrNodeId(0)),
            arrow: ArrowType::Arrow,
            label: Some(fm_core::IrLabelId(1)),
            ..Default::default()
        });

        let layout = DiagramLayout {
            nodes: Vec::new(),
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: vec![
                LayoutEdgePath {
                    edge_index: 0,
                    span: Default::default(),
                    points: [
                        fm_layout::LayoutPoint { x: 5.0, y: 6.0 },
                        fm_layout::LayoutPoint { x: 30.0, y: 6.0 },
                    ]
                    .into_iter()
                    .collect(),
                    reversed: false,
                    is_self_loop: false,
                    parallel_offset: 0.0,
                    bundle_count: 1,
                    bundled: false,
                },
                LayoutEdgePath {
                    edge_index: 1,
                    span: Default::default(),
                    points: [
                        fm_layout::LayoutPoint { x: 30.0, y: 12.0 },
                        fm_layout::LayoutPoint { x: 5.0, y: 12.0 },
                    ]
                    .into_iter()
                    .collect(),
                    reversed: false,
                    is_self_loop: false,
                    parallel_offset: 0.0,
                    bundle_count: 1,
                    bundled: false,
                },
            ],
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 40.0,
                height: 18.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions::default(),
            dirty_regions: Vec::new(),
        };
        let config = TermRenderConfig {
            tier: MermaidTier::Normal,
            render_mode: MermaidRenderMode::Block,
            ..Default::default()
        };
        let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 80, 24);

        assert!(result.output.contains("10 Ping"), "{}", result.output);
        assert!(result.output.contains("15 Pong"), "{}", result.output);
    }

    #[test]
    fn sequence_captions_and_scoped_numbers_reach_every_terminal_mode() {
        let ir = fm_parser::parse(
            "sequenceDiagram\n\
             hideFootbox\n\
             participant Alice\n\
             participant Bob\n\
             autonumber 10 5\n\
             Alice->>Bob: Ping\n\
             Bob->>Bob:\n\
             autonumber off\n\
             Bob-->>Alice: Pause\n\
             autonumber 40 3\n\
             Alice->>Bob: Again\n\
             Bob-->>Alice:\n",
        )
        .ir;
        assert_eq!(ir.edges.len(), 5);
        assert_eq!(
            ir.sequence_meta.as_ref().unwrap().autonumber_value(1),
            Some(15)
        );
        assert_eq!(ir.sequence_meta.as_ref().unwrap().autonumber_value(2), None);
        let layout = layout_diagram(&ir);
        for (tier, mode) in [
            (MermaidTier::Compact, MermaidRenderMode::CellOnly),
            (MermaidTier::Normal, MermaidRenderMode::CellOnly),
            (MermaidTier::Rich, MermaidRenderMode::Block),
            (MermaidTier::Rich, MermaidRenderMode::HalfBlock),
            (MermaidTier::Rich, MermaidRenderMode::Braille),
        ] {
            let config = TermRenderConfig {
                tier,
                render_mode: mode,
                max_width: 240,
                max_height: 160,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 240, 160);
            for caption in ["10 Ping", "Pause", "40 Again"] {
                assert_eq!(
                    result.output.matches(caption).count(),
                    1,
                    "{tier:?}/{mode:?} lost or duplicated {caption}:\n{}",
                    result.output,
                );
            }
            for number in ["15", "43"] {
                assert_eq!(
                    result
                        .output
                        .split_whitespace()
                        .filter(|word| *word == number)
                        .count(),
                    1,
                    "{tier:?}/{mode:?} lost unlabeled message {number}:\n{}",
                    result.output,
                );
            }
            assert!(!result.output.contains("20 Pause"), "{}", result.output);
            assert_eq!(result.occluded_edge_label_count, 0, "{}", result.output);
        }
    }

    #[test]
    fn sequence_counters_survive_caption_limits_and_unicode_columns() {
        let ir = fm_parser::parse(
            "sequenceDiagram\n\
             hideFootbox\n\
             autonumber 4294967295 4294967295\n\
             A->>B: 界面 cafe\u{301}\n\
             B->>B:\n",
        )
        .ir;
        assert_eq!(ir.edges.len(), 2);
        let layout = layout_diagram(&ir);
        for mode in [MermaidRenderMode::CellOnly, MermaidRenderMode::Braille] {
            let config = TermRenderConfig {
                tier: MermaidTier::Rich,
                render_mode: mode,
                max_width: 200,
                max_height: 100,
                max_label_chars: 12,
                max_label_lines: 1,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 200, 100);
            assert!(
                result.output.contains("4294967295 界面 cafe\u{301}"),
                "{}",
                result.output
            );
            assert!(result.output.contains("8589934590"), "{}", result.output);
            assert_eq!(result.occluded_edge_label_count, 0, "{}", result.output);
            assert!(
                result
                    .output
                    .lines()
                    .all(|line| line.width() <= result.width)
            );
        }
    }

    #[test]
    fn sequence_outline_keeps_its_text_free_contract() {
        let ir = fm_parser::parse(
            "sequenceDiagram\nautonumber 99\nA->>B: Secret\nNote over A: Private<br/>Note\n",
        )
        .ir;
        let result = render_diagram_with_config(&ir, &TermRenderConfig::outline(), 80, 24);
        assert!(!result.output.contains("Secret"), "{}", result.output);
        assert!(!result.output.contains("99"), "{}", result.output);
        assert!(!result.output.contains("Private"), "{}", result.output);
        assert!(!result.output.contains("Note"), "{}", result.output);
        assert_eq!(result.occluded_edge_label_count, 0);
    }

    #[test]
    fn sequence_alternatives_keep_note_only_and_empty_branches_in_source_order() {
        let ir = fm_parser::parse(
            "sequenceDiagram\n\
             hideFootbox\n\
             participant A\n\
             participant B\n\
             alt warm\n\
               A->>B: Prime\n\
             else wait\n\
               Note over A,B: Hold\n\
             else cold\n\
               B->>A: Retry\n\
             else idle\n\
             end\n\
             par read\n\
               A->>B: Read\n\
             and write\n\
               B->>A: Write\n\
             end\n\
             critical lock\n\
               A->>B: Save\n\
             option race\n\
               B->>A: Abort\n\
             end\n",
        )
        .ir;
        let meta = ir.sequence_meta.as_ref().unwrap();
        assert_eq!(meta.fragments.len(), 3);
        assert_eq!(meta.fragments[0].alternatives.len(), 3);
        let layout = layout_diagram(&ir);
        assert_eq!(layout.extensions.sequence_fragments[0].branch_tops.len(), 3);
        for (tier, mode) in [
            (MermaidTier::Compact, MermaidRenderMode::CellOnly),
            (MermaidTier::Rich, MermaidRenderMode::CellOnly),
            (MermaidTier::Rich, MermaidRenderMode::Block),
            (MermaidTier::Rich, MermaidRenderMode::HalfBlock),
            (MermaidTier::Rich, MermaidRenderMode::Braille),
        ] {
            let config = TermRenderConfig {
                tier,
                render_mode: mode,
                max_width: 240,
                max_height: 240,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 240, 240);
            for caption in [
                "alt warm",
                "else wait",
                "Hold",
                "else cold",
                "Retry",
                "else idle",
                "par read",
                "and write",
                "option race",
                "Abort",
            ] {
                assert_eq!(
                    result.output.matches(caption).count(),
                    1,
                    "{tier:?}/{mode:?} lost or duplicated {caption}:\n{}",
                    result.output
                );
            }
            let mut previous = 0;
            for caption in ["else wait", "Hold", "else cold", "Retry", "else idle"] {
                let offset = result.output.find(caption).unwrap();
                assert!(
                    offset >= previous,
                    "{tier:?}/{mode:?} reordered {caption}:\n{}",
                    result.output
                );
                previous = offset;
            }
            assert_eq!(result.occluded_edge_label_count, 0, "{}", result.output);
        }
    }

    #[test]
    fn sequence_wrapped_conditions_and_side_notes_survive_every_terminal_mode() {
        let opening = "OPENCAP process each queued request until the complete transaction has been durably recorded and every subscribed observer has acknowledged the resulting change without losing the previous retry history OPENTAIL";
        let alternative = "ELSECAP preserve the complete pending request while waiting for the remote participant to become available and verify the transaction state before starting the next attempt and releasing its durable reservation ELSETAIL";
        let ir = fm_parser::parse(&format!(
            "sequenceDiagram\nhideFootbox\nparticipant A\nparticipant B\nalt {opening}\nNote left of A: LEFTNOTE\nNote right of B: RIGHTNOTE\nelse {alternative}\nend\nA->>B: FINISHED\n",
        )).ir;
        let layout = layout_diagram(&ir);
        let original = layout.clone();
        assert!(layout.bounds.x < 0.0);
        assert!(
            layout.extensions.sequence_fragments[0]
                .captions
                .iter()
                .all(|caption| caption.lines().count() > 1)
        );
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Braille,
        ] {
            let config = TermRenderConfig {
                tier: MermaidTier::Rich,
                render_mode: mode,
                max_width: 120,
                max_height: 240,
                max_label_chars: 512,
                max_label_lines: 16,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 120, 240);
            let rows: Vec<_> = result.output.lines().collect();
            let row_for = |text| {
                rows.iter()
                    .position(|row| row.contains(text))
                    .unwrap_or_else(|| panic!("{mode:?} lost {text}:\n{}", result.output))
            };
            let mut previous = 0;
            for text in [
                "OPENCAP",
                "OPENTAIL",
                "LEFTNOTE",
                "RIGHTNOTE",
                "ELSECAP",
                "ELSETAIL",
                "FINISHED",
            ] {
                assert_eq!(
                    result.output.matches(text).count(),
                    1,
                    "{mode:?} lost or duplicated {text}:\n{}",
                    result.output
                );
                let row = row_for(text);
                assert!(
                    row > previous,
                    "{mode:?} collapsed or reordered {text}:\n{}",
                    result.output
                );
                previous = row;
            }
            assert_eq!(result.occluded_edge_label_count, 0, "{}", result.output);
            assert!(rows.iter().all(|row| row.width() <= result.width));
            let renderer = TermRenderer::new(ResolvedConfig::resolve(&config, 120, 240));
            assert_eq!(
                renderer.map_layout_point_to_cells(
                    &layout,
                    ir.direction,
                    fm_layout::LayoutPoint {
                        x: layout.bounds.x,
                        y: layout.bounds.y
                    }
                ),
                (config.padding, config.padding)
            );
            let note = renderer.map_layout_point_to_cells(
                &layout,
                ir.direction,
                layout.extensions.sequence_notes[0].bounds.center(),
            );
            let actor = renderer.map_layout_point_to_cells(
                &layout,
                ir.direction,
                layout.nodes[0].bounds.center(),
            );
            assert!(
                note.0 > config.padding && note.0 < actor.0,
                "the negative side note maps to its visible column"
            );
        }
        assert_eq!(
            layout, original,
            "terminal normalization must not mutate shared layout geometry"
        );
    }

    #[test]
    fn sequence_branch_dividers_render_with_legacy_layouts_and_without_text() {
        let ir = fm_parser::parse(
            "sequenceDiagram\nhideFootbox\nalt warm\nA->>B: Prime\nelse cold\nB->>A: Retry\nend\n",
        )
        .ir;
        let mut layout = layout_diagram(&ir);
        layout.extensions.sequence_fragments[0].branch_tops.clear();
        let branches = sequence_fragment_branches(&ir, &layout, 0);
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].1, "cold");
        let config = TermRenderConfig {
            tier: MermaidTier::Rich,
            render_mode: MermaidRenderMode::CellOnly,
            max_width: 240,
            max_height: 160,
            ..Default::default()
        };
        let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 240, 160);
        assert!(result.output.contains("else cold"), "{}", result.output);
        assert!(
            result.output.contains(EdgeGlyphs::UNICODE.dotted_h),
            "{}",
            result.output
        );
        let hidden = render_diagram_with_layout_and_config(
            &ir,
            &layout,
            &TermRenderConfig {
                show_labels: false,
                ..config
            },
            240,
            160,
        );
        assert!(!hidden.output.contains("cold"), "{}", hidden.output);
        assert!(!hidden.output.contains("Prime"), "{}", hidden.output);
        assert!(
            hidden.output.contains(EdgeGlyphs::UNICODE.dotted_h),
            "{}",
            hidden.output
        );
    }

    #[test]
    fn sequence_notes_preserve_blank_lines_and_unicode_display_columns() {
        let ir = fm_parser::parse(
            "sequenceDiagram\n\
             hideFootbox\n\
             participant A\n\
             participant B\n\
             Note over A,B: First<br/><br/>界面 cafe\u{301}<br/>Last\n\
             A->>B: Next\n",
        )
        .ir;
        assert_eq!(
            ir.sequence_meta.as_ref().unwrap().notes[0].text,
            "First\n\n界面 cafe\u{301}\nLast"
        );
        let layout = layout_diagram(&ir);
        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Braille,
        ] {
            let config = TermRenderConfig {
                tier: MermaidTier::Rich,
                render_mode: mode,
                max_width: 240,
                max_height: 160,
                max_label_chars: 80,
                max_label_lines: 6,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 240, 160);
            let rows: Vec<_> = result.output.split('\n').collect();
            assert_eq!(rows.len(), result.height, "{mode:?}: {}", result.output);
            assert!(
                rows.iter().all(|row| row.width() <= result.width),
                "{mode:?}: {}",
                result.output
            );
            for text in ["First", "界面 cafe\u{301}", "Last", "Next"] {
                assert_eq!(
                    result.output.matches(text).count(),
                    1,
                    "{mode:?} lost or duplicated {text}:\n{}",
                    result.output
                );
            }
            let first = rows.iter().position(|row| row.contains("First")).unwrap();
            let wide = rows
                .iter()
                .position(|row| row.contains("界面 cafe\u{301}"))
                .unwrap();
            let last = rows.iter().position(|row| row.contains("Last")).unwrap();
            assert_eq!(
                wide,
                first + 2,
                "{mode:?} collapsed the authored blank row:\n{}",
                result.output
            );
            assert_eq!(last, first + 3, "{mode:?}: {}", result.output);
            assert_eq!(result.occluded_edge_label_count, 0, "{}", result.output);

            // Cropping a note must not inject new physical rows or overrun terminal columns.
            for (cols, height) in [(8, 8), (20, 10)] {
                let clipped =
                    render_diagram_with_layout_and_config(&ir, &layout, &config, cols, height);
                assert_eq!(clipped.output.split('\n').count(), clipped.height);
                assert!(
                    clipped
                        .output
                        .split('\n')
                        .all(|row| row.width() <= clipped.width),
                    "{mode:?} {cols}x{height}: {}",
                    clipped.output
                );
            }
        }
    }

    #[test]
    fn compact_gantt_preserves_calendar_milestones_and_partial_completion() {
        let ir = fm_parser::parse(
            "gantt\n\
             dateFormat YYYY-MM-DD\n\
             axisFormat %m-%d\n\
             section Work\n\
             Build :active, build, 2026-01-01, 8d, 50%\n\
             Tested :crit, done, tested, 2026-01-01, 8d\n\
             Release :milestone, release, 2026-01-05, 0d\n",
        )
        .ir;
        let layout = layout_diagram(&ir);
        for (glyph_mode, fill, track, done, milestone) in [
            (fm_core::MermaidGlyphMode::Ascii, '=', '-', '.', '*'),
            (fm_core::MermaidGlyphMode::Unicode, '▒', '·', '░', '◆'),
        ] {
            let config = TermRenderConfig {
                glyph_mode,
                tier: MermaidTier::Compact,
                render_mode: MermaidRenderMode::CellOnly,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 100, 40);
            let row = |name: &str| {
                result
                    .output
                    .lines()
                    .find(|line| line.starts_with(name))
                    .unwrap()
            };
            let due = row("Release");
            assert_eq!(
                due.trim_start_matches("Release").trim(),
                milestone.to_string()
            );
            let build = row("Build");
            let filled = build.chars().filter(|&ch| ch == fill).count();
            let remaining = build.chars().filter(|&ch| ch == track).count();
            assert!(filled > 1 && filled.abs_diff(remaining) <= 1, "{build}");
            let tested = row("Tested");
            assert!(tested.contains('!') && tested.contains(done), "{tested}");
            let col = due.chars().position(|ch| ch == milestone).unwrap();
            assert!(col > build.chars().position(|ch| ch == fill).unwrap());
            assert!(col < build.width());
            let dates = result.output.lines().nth(1).unwrap();
            assert!(
                layout
                    .extensions
                    .axis_ticks
                    .iter()
                    .any(|tick| dates.contains(&tick.label))
            );
            if glyph_mode == fm_core::MermaidGlyphMode::Ascii {
                assert!(result.output.is_ascii(), "{}", result.output);
            }
        }
    }

    #[test]
    fn compact_gantt_bounds_truncated_names_and_keeps_ascii_geometry() {
        let mut ir = fm_parser::parse(
            "gantt\n\
             dateFormat YYYY-MM-DD\n\
             title A calendar whose title exceeds the viewport\n\
             section A long section name\n\
             A very long task name :task, 2026-01-01, 8d\n",
        )
        .ir;
        for glyph_mode in [
            fm_core::MermaidGlyphMode::Ascii,
            fm_core::MermaidGlyphMode::Unicode,
        ] {
            if glyph_mode == fm_core::MermaidGlyphMode::Unicode {
                let label_id = ir.nodes[ir.gantt_meta.as_ref().unwrap().tasks[0].node.0]
                    .label
                    .unwrap();
                ir.labels[label_id.0].text = "编译接口和验证任务".to_owned();
                ir.gantt_meta.as_mut().unwrap().sections[0].name = "交付路线".to_owned();
            }
            let layout = layout_diagram(&ir);
            for cols in [18, 24, 40] {
                let config = TermRenderConfig {
                    glyph_mode,
                    tier: MermaidTier::Compact,
                    render_mode: MermaidRenderMode::CellOnly,
                    ..Default::default()
                };
                let result = render_diagram_with_layout_and_config(&ir, &layout, &config, cols, 20);
                assert!(
                    result
                        .output
                        .lines()
                        .all(|line| line.width() <= result.width),
                    "{cols} columns: {}",
                    result.output
                );
                if glyph_mode == fm_core::MermaidGlyphMode::Ascii {
                    assert!(result.output.is_ascii(), "{}", result.output);
                    assert!(result.output.contains('~'), "{}", result.output);
                } else {
                    assert!(result.output.contains("编译"), "{}", result.output);
                }
            }
        }
    }

    #[test]
    fn gantt_cell_mode_uses_task_labels_and_layout_positions() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Gantt);
        ir.labels.push(IrLabel {
            text: "Build UI".to_string(),
            ..Default::default()
        });
        ir.labels.push(IrLabel {
            text: "Verify".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "build_1".to_string(),
            label: Some(IrLabelId(0)),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "verify_1".to_string(),
            label: Some(IrLabelId(1)),
            ..Default::default()
        });
        let mut tasks = vec![
            IrGanttTask {
                node: IrNodeId(0),
                section_idx: 0,
                task_id: Some("build_1".to_string()),
                start: Some(GanttDate::Absolute("2026-02-01".to_string())),
                end: Some(GanttDate::DurationDays(2)),
                flags: fm_core::GanttTaskFlags {
                    done: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            IrGanttTask {
                node: IrNodeId(1),
                section_idx: 0,
                task_id: Some("verify_1".to_string()),
                start: Some(GanttDate::Absolute("2026-02-05".to_string())),
                end: Some(GanttDate::DurationDays(2)),
                ..Default::default()
            },
        ];
        // Exercise the dense node-box lookup used by larger Gantt diagrams.
        for index in 2..16 {
            tasks.push(IrGanttTask {
                node: IrNodeId(index % 2),
                section_idx: 0,
                flags: fm_core::GanttTaskFlags::default(),
                ..Default::default()
            });
        }
        ir.gantt_meta = Some(IrGanttMeta {
            title: Some("Roadmap".to_string()),
            sections: vec![IrGanttSection {
                name: "Alpha".to_string(),
            }],
            tasks,
            ..Default::default()
        });

        let layout = DiagramLayout {
            nodes: vec![
                LayoutNodeBox {
                    node_index: 0,
                    node_id: "build_1".to_string(),
                    rank: 0,
                    order: 0,
                    span: Default::default(),
                    bounds: LayoutRect {
                        x: 0.0,
                        y: 0.0,
                        width: 20.0,
                        height: 6.0,
                    },
                },
                LayoutNodeBox {
                    node_index: 1,
                    node_id: "verify_1".to_string(),
                    rank: 1,
                    order: 1,
                    span: Default::default(),
                    bounds: LayoutRect {
                        x: 60.0,
                        y: 10.0,
                        width: 20.0,
                        height: 6.0,
                    },
                },
                // A duplicate index proves the dense lookup retains the old linear search's first match.
                LayoutNodeBox {
                    node_index: 0,
                    node_id: "duplicate_build".to_string(),
                    rank: 2,
                    order: 2,
                    span: Default::default(),
                    bounds: LayoutRect {
                        x: 90.0,
                        y: 20.0,
                        width: 10.0,
                        height: 6.0,
                    },
                },
            ],
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: Vec::new(),
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 24.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions::default(),
            dirty_regions: Vec::new(),
        };
        let config = TermRenderConfig {
            tier: MermaidTier::Compact,
            render_mode: MermaidRenderMode::CellOnly,
            ..Default::default()
        };

        let result = render_diagram_with_layout_and_config(&ir, &layout, &config, 60, 12);
        let lines = result.output.lines().collect::<Vec<_>>();
        let build_line = lines
            .iter()
            .find(|line| line.contains("Build UI"))
            .expect("Build UI line");
        let verify_line = lines
            .iter()
            .find(|line| line.contains("Verify"))
            .expect("Verify line");

        assert!(!build_line.contains("build_1"));
        assert!(verify_line.find('█').unwrap_or(0) > build_line.find('░').unwrap_or(0));
    }

    #[test]
    fn compact_gantt_uses_available_columns_without_distorting_supplied_schedule() {
        let parsed = fm_parser::parse(
            "gantt\n\
             section Alpha\n\
             Build UI :done, build, 2026-02-01, 2d\n\
             Verify :verify, 2026-02-05, 4d\n",
        );
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let ir = parsed.ir;
        assert_eq!(ir.nodes.len(), 2);
        let layout = DiagramLayout {
            nodes: [(0.0, 20.0), (60.0, 40.0)]
                .into_iter()
                .enumerate()
                .map(|(index, (x, width))| LayoutNodeBox {
                    node_index: index,
                    node_id: ir.nodes[index].id.clone(),
                    rank: index,
                    order: index,
                    span: Default::default(),
                    bounds: LayoutRect {
                        x,
                        y: index as f32 * 10.0,
                        width,
                        height: 6.0,
                    },
                })
                .collect(),
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: Vec::new(),
            bounds: LayoutRect {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 24.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions::default(),
            dirty_regions: Vec::new(),
        };

        for (cols, max_width) in [(18, 120), (60, 120), (60, 32)] {
            let config = TermRenderConfig {
                tier: MermaidTier::Compact,
                render_mode: MermaidRenderMode::CellOnly,
                max_width,
                ..Default::default()
            };
            let result = render_diagram_with_layout_and_config(&ir, &layout, &config, cols, 12);
            assert!(result.width <= cols.min(max_width) && result.height <= 12);
            assert!(
                result
                    .output
                    .lines()
                    .all(|line| line.width() <= result.width)
            );
            let build = result
                .output
                .lines()
                .find(|line| line.contains('░'))
                .unwrap();
            let verify = result
                .output
                .lines()
                .find(|line| line.contains('█'))
                .unwrap();
            if cols.min(max_width) >= 24 {
                assert!(build.starts_with("Build UI"), "{}", result.output);
                assert!(verify.starts_with("Verify"), "{}", result.output);
            } else {
                assert!(build.contains('…'), "{}", result.output);
            }
            let build_cells = build.chars().filter(|&ch| ch == '░').count();
            let verify_cells = verify.chars().filter(|&ch| ch == '█').count();
            assert!(build_cells > 0 && verify_cells.abs_diff(build_cells * 2) <= 2);
            let build_end = build
                .chars()
                .enumerate()
                .filter_map(|(index, ch)| (ch == '░').then_some(index))
                .last()
                .unwrap();
            let verify_start = verify.chars().position(|ch| ch == '█').unwrap();
            assert!(verify_start > build_end);
        }
    }

    #[test]
    fn renders_generic_diagram_title_in_compact_mode() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.meta.title = Some("Shipping History".to_string());
        // A flowchart draws its title only with front-matter provenance -- mermaid ignores a
        // `title` statement there -- so this is the state the parser actually produces for a
        // titled flowchart. See `MermaidDiagramIr::declared_title_if_drawn`.
        ir.meta.title_from_front_matter = true;
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            ..IrNode::default()
        });

        let config = TermRenderConfig::compact();
        let result = render_diagram_with_config(&ir, &config, 40, 12);
        let first_line = result.output.lines().next().unwrap_or("");

        assert!(first_line.contains("Shipping"));
    }

    #[test]
    fn renders_generic_diagram_title_in_rich_mode() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.meta.title = Some("Shipping History".to_string());
        // A flowchart draws its title only with front-matter provenance -- mermaid ignores a
        // `title` statement there -- so this is the state the parser actually produces for a
        // titled flowchart. See `MermaidDiagramIr::declared_title_if_drawn`.
        ir.meta.title_from_front_matter = true;
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            ..IrNode::default()
        });

        let config = TermRenderConfig::rich();
        let result = render_diagram_with_config(&ir, &config, 40, 12);
        let first_line = result.output.lines().next().unwrap_or("");

        assert!(first_line.contains("Shipping History"));
    }

    #[test]
    fn block_beta_space_nodes_are_hidden_in_compact_term_output() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::BlockBeta);
        ir.nodes.push(IrNode {
            id: "__space_12".to_string(),
            classes: vec!["block-beta".to_string(), "block-beta-space".to_string()],
            ..IrNode::default()
        });

        let config = TermRenderConfig::compact();
        let result = render_diagram_with_config(&ir, &config, 40, 12);
        assert!(!result.output.contains("__space_12"));
        assert!(!result.output.chars().any(|ch| !ch.is_whitespace()));
    }

    #[test]
    fn block_beta_space_nodes_are_hidden_in_rich_term_output() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::BlockBeta);
        ir.nodes.push(IrNode {
            id: "__space_34".to_string(),
            classes: vec!["block-beta".to_string(), "block-beta-space".to_string()],
            ..IrNode::default()
        });

        let config = TermRenderConfig::rich();
        let result = render_diagram_with_config(&ir, &config, 40, 12);
        assert!(!result.output.contains("__space_34"));
        assert!(
            result
                .output
                .chars()
                .all(|ch| ch.is_whitespace() || ch == '⠀')
        );
    }

    #[test]
    fn debug_overlay_appends_stats_banner_when_enabled() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            ..IrNode::default()
        });

        let default_res = render_diagram_with_config(&ir, &TermRenderConfig::default(), 60, 20);
        assert!(!default_res.output.contains("[layout debug]"));
        assert!(default_res.debug_metrics.is_none());

        let debug_cfg = TermRenderConfig {
            debug_overlay: true,
            ..TermRenderConfig::default()
        };
        let debug_res = render_diagram_with_config(&ir, &debug_cfg, 60, 20);
        assert!(debug_res.output.contains("[layout debug]"));
        assert!(debug_res.output.contains("nodes=2"));
        assert!(debug_res.output.contains("edges=0"));
        assert_eq!(debug_res.height, default_res.height);
        assert_eq!(debug_res.width, default_res.width);

        let mut banner = String::new();
        let (rows, _width) = append_term_debug_overlay(&mut banner, &layout_diagram(&ir));
        assert_eq!(rows, 1);
        assert!(banner.contains("[debug: nodes=2 edges=0"));
    }

    #[test]
    fn cell_mode_renders_treemap_radar_and_notes() {
        let compact = TermRenderConfig::compact();

        // 1. Treemap in Compact / CellOnly mode
        let mut treemap_ir = MermaidDiagramIr::empty(DiagramType::Treemap);
        treemap_ir.treemap_meta = Some(fm_core::IrTreemapMeta {
            nodes: vec![
                fm_core::IrTreemapItem {
                    label: "Root".to_string(),
                    value: None,
                    parent: None,
                    children: vec![1],
                    depth: 0,
                    ..Default::default()
                },
                fm_core::IrTreemapItem {
                    label: "LeafA".to_string(),
                    value: Some(40.0),
                    parent: Some(0),
                    children: Vec::new(),
                    depth: 1,
                    ..Default::default()
                },
            ],
            roots: vec![0],
        });
        let treemap_res = render_diagram_with_config(&treemap_ir, &compact, 80, 24);
        assert!(
            treemap_res.output.contains("LeafA"),
            "Compact cell mode must render treemap leaf labels: {}",
            treemap_res.output
        );

        // 2. Radar in Compact / CellOnly mode
        let mut radar_ir = MermaidDiagramIr::empty(DiagramType::Radar);
        radar_ir.radar_meta = Some(fm_core::IrRadarMeta {
            axes: vec![
                fm_core::IrRadarAxis {
                    id: "A".to_string(),
                    label: Some("Speed".to_string()),
                    span: Default::default(),
                },
                fm_core::IrRadarAxis {
                    id: "B".to_string(),
                    label: Some("Power".to_string()),
                    span: Default::default(),
                },
                fm_core::IrRadarAxis {
                    id: "C".to_string(),
                    label: Some("Range".to_string()),
                    span: Default::default(),
                },
            ],
            curves: vec![fm_core::IrRadarCurve {
                id: "c1".to_string(),
                label: Some("Bot".to_string()),
                values: vec![80.0, 60.0, 90.0],
                span: Default::default(),
            }],
            show_legend: true,
            ..Default::default()
        });
        let radar_res = render_diagram_with_config(&radar_ir, &compact, 80, 24);
        assert!(
            radar_res.output.contains("Speed") && radar_res.output.contains("Bot"),
            "Compact cell mode must render radar axis labels and legend: {}",
            radar_res.output
        );
    }

    #[test]
    fn footnotes_sanitize_osc_from_strictly_parsed_click_links() {
        let url = "https://example.com/\x1b]0;diagram-title\x07end";
        let source = format!("flowchart LR\nA[Documentation] --> B\nclick A \"{url}\"\n");
        let parsed = fm_parser::parse(&source);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(
            parsed.ir.meta.init.config.sanitize_mode,
            fm_core::MermaidSanitizeMode::Strict
        );
        assert_eq!(parsed.ir.find_node("A").unwrap().href(), Some(url));

        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Braille,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                link_mode: fm_core::MermaidLinkMode::Footnote,
                ..TermRenderConfig::rich()
            };
            let result = render_diagram_with_config(&parsed.ir, &config, 80, 24);
            let footer = result.output.split_once("\nLinks:\n").unwrap().1;
            assert_eq!(footer, "[1] A: https://example.com/ ]0;diagram-title end");
            assert!(
                result
                    .output
                    .chars()
                    .all(|ch| !ch.is_control() || ch == '\n')
            );
        }
        // Rendering must not rewrite link metadata consumed by other backends.
        assert_eq!(parsed.ir.find_node("A").unwrap().href(), Some(url));
    }

    #[test]
    fn footnotes_sanitize_controls_decoded_from_sequence_menu_json() {
        // The source itself contains only printable ASCII and line separators. JSON escapes
        // materialize the control characters after parsing, so input-byte filtering is insufficient.
        let source = concat!(
            "sequenceDiagram\nparticipant Alice\n",
            "links Alice: {\"Docs\":\"https://example.com/one\\ntwo\\rthree\\tfour",
            "\\u001b]0;changed\\u0007end\"}\n",
        );
        assert!(source.is_ascii());
        let parsed = fm_parser::parse(source);
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        let url = "https://example.com/one\ntwo\rthree\tfour\x1b]0;changed\x07end";
        assert_eq!(parsed.ir.find_node("Alice").unwrap().menu_links[0].url, url);
        let config = TermRenderConfig {
            link_mode: fm_core::MermaidLinkMode::Footnote,
            ..TermRenderConfig::compact()
        };
        let result = render_diagram_with_config(&parsed.ir, &config, 80, 24);
        let footer = result.output.split_once("\nLinks:\n").unwrap().1;
        assert_eq!(
            footer,
            "[1] Alice (Docs): https://example.com/one two three four ]0;changed end"
        );
        assert_eq!(footer.lines().count(), 1);
        assert!(
            result
                .output
                .chars()
                .all(|ch| !ch.is_control() || ch == '\n')
        );
        assert_eq!(parsed.ir.find_node("Alice").unwrap().menu_links[0].url, url);
    }

    #[test]
    fn footnotes_preserve_every_menu_destination_and_stable_node_numbers() {
        let source = concat!(
            "sequenceDiagram\nparticipant API\nparticipant Unlinked\nparticipant Hidden\nparticipant UI\n",
            "link API: Docs @ https://example.com/api\n",
            "link API: Status @ https://example.com/status\n",
            "link Hidden: Private @ https://example.com/private\n",
            "link UI: Manual @ https://example.com/ui",
        );
        let mut ir = fm_parser::parse(source).ir;
        let api = ir.nodes.iter_mut().find(|node| node.id == "API").unwrap();
        api.interaction_mut().href = Some("https://example.com".to_owned());
        api.menu_links[1].label = "系統\n状態".to_owned();
        ir.nodes
            .iter_mut()
            .find(|node| node.id == "Hidden")
            .unwrap()
            .hidden = true;
        let expected = concat!(
            "[1] API: https://example.com\n",
            "[1] API (Docs): https://example.com/api\n",
            "[1] API (系統 状態): https://example.com/status\n",
            "[2] UI (Manual): https://example.com/ui",
        );
        let mut footer = String::new();
        let (rows, width) =
            append_footnote_links(&mut footer, &ir, fm_core::MermaidLinkMode::Footnote);
        assert_eq!(rows, 5);
        assert_eq!(
            width,
            expected.lines().map(|row| row.width()).max().unwrap()
        );
        assert_eq!(TermRenderer::footnote_index(&ir, "Unlinked"), None);
        assert_eq!(TermRenderer::footnote_index(&ir, "Hidden"), None);
        assert_eq!(TermRenderer::footnote_index(&ir, "UI"), Some(2));

        for mode in [
            MermaidRenderMode::CellOnly,
            MermaidRenderMode::Block,
            MermaidRenderMode::HalfBlock,
            MermaidRenderMode::Braille,
        ] {
            let config = TermRenderConfig {
                render_mode: mode,
                link_mode: fm_core::MermaidLinkMode::Footnote,
                ..TermRenderConfig::rich()
            };
            let rendered = render_diagram_with_config(&ir, &config, 120, 40);
            assert_eq!(
                rendered.output.split_once("\nLinks:\n").unwrap().1,
                expected
            );
        }
    }

    #[test]
    fn footnotes_sanitize_public_ir_ids_and_preserve_ordinary_urls() {
        let url = "https://example.com/docs?q=two%20words&escaped=%1B#section";
        let source = format!("flowchart LR\nA[Documentation] --> B\nclick A \"{url}\"\n");
        let mut ir = fm_parser::parse(&source).ir;
        let config = TermRenderConfig {
            link_mode: fm_core::MermaidLinkMode::Footnote,
            ..TermRenderConfig::compact()
        };
        let ordinary = render_diagram_with_config(&ir, &config, 80, 24);
        assert_eq!(
            ordinary.output.split_once("\nLinks:\n").unwrap().1,
            format!("[1] A: {url}")
        );

        // Public IR consumers can supply identifiers that Mermaid's identifier normalizer would
        // otherwise clean. Sanitize the footer boundary, including DEL and C1 controls, as well.
        ir.nodes[0].id = "A\x1b[2J\rSpoof\t\x7f\u{9b}".to_string();
        let supplied = render_diagram_with_config(&ir, &config, 80, 24);
        assert_eq!(
            supplied.output.split_once("\nLinks:\n").unwrap().1,
            format!("[1] A [2J Spoof   : {url}")
        );
        assert!(
            supplied
                .output
                .chars()
                .all(|ch| !ch.is_control() || ch == '\n')
        );
        assert_eq!(ir.nodes[0].href(), Some(url));
    }

    #[test]
    fn outline_fidelity_and_selection_and_footnote_links_render_end_to_end() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut node_a = IrNode {
            id: "Alpha".to_string(),
            ..IrNode::default()
        };
        node_a.interaction_mut().href = Some("https://example.com/alpha".to_string());
        let node_b = IrNode {
            id: "Beta".to_string(),
            ..IrNode::default()
        };
        ir.nodes.push(node_a);
        ir.nodes.push(node_b);
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            ..Default::default()
        });

        assert_eq!(
            crate::select_fidelity(0.2, 0.2, 0.1, 2, 14, 5, fm_core::MermaidTier::Auto),
            fm_core::MermaidFidelity::Outline
        );

        let selection = crate::SelectionState::from_selected(0, &ir);
        assert_eq!(selection.selected_node, Some(0));
        assert_eq!(selection.highlighted_nodes, vec![1]);

        let adj = crate::build_adjacency(&ir);
        assert_eq!(adj[0], vec![1]);
        let layout = layout_diagram(&ir);
        let next = crate::navigate_direction(&layout, 0, 1.0, 0.0)
            .or_else(|| crate::navigate_direction(&layout, 0, 0.0, 1.0));
        assert_eq!(next, Some(1));

        let mut cfg = TermRenderConfig::compact().with_selection(&selection);
        cfg.link_mode = fm_core::MermaidLinkMode::Footnote;
        let res = render_diagram_with_config(&ir, &cfg, 80, 24);
        assert!(res.output.contains("▶ Alpha [1]"), "{}", res.output);
        assert!(res.output.contains("• Beta"), "{}", res.output);
        assert!(
            res.output.contains("[1] Alpha: https://example.com/alpha"),
            "{}",
            res.output
        );

        let outline_cfg = TermRenderConfig::outline().with_selection(&selection);
        let outline_res = render_diagram_with_config(&ir, &outline_cfg, 80, 24);
        assert!(!outline_res.output.is_empty(), "{}", outline_res.output);
        assert!(
            !outline_res.output.contains("Alpha"),
            "outline cell renderer leaked a label: {}",
            outline_res.output
        );
        assert!(
            !outline_res.output.contains("Beta"),
            "outline cell renderer leaked a label: {}",
            outline_res.output
        );

        // The low-level marker renderer takes fitted cell scales, not layout-pixel scales.
        // Its IDs obey the same label visibility setting as the public renderer.
        let render_skeleton = |config: &TermRenderConfig| {
            let renderer = TermRenderer::new(ResolvedConfig::resolve(config, 80, 24));
            let (cols, rows, scale_x, scale_y) =
                renderer.fit_cell_dimensions(&layout.bounds, ir.direction, &layout.nodes);
            renderer.render_outline_mode(&ir, &layout, cols, rows, scale_x, scale_y)
        };
        let skeleton = render_skeleton(&TermRenderConfig::compact().with_selection(&selection));
        assert!(skeleton.output.contains("▶[Alpha]"), "{}", skeleton.output);
        assert!(skeleton.output.contains("[Beta]"), "{}", skeleton.output);

        let textless = render_skeleton(&outline_cfg);
        assert!(textless.output.contains("▶[]"), "{}", textless.output);
        assert_eq!(
            textless.output.matches("[]").count(),
            2,
            "{}",
            textless.output
        );
        assert!(!textless.output.contains("Alpha"));
        assert!(!textless.output.contains("Beta"));
        assert!(textless.width <= outline_cfg.max_width);
        assert!(textless.height <= outline_cfg.max_height);
    }
}
