//! Intrinsic sizes for nested block-beta grids. An outer column may contain an entire
//! multi-column grid. Its children set a lower bound on that column even when another
//! row spans the same columns differently. Rows reserve the full height of nested frames.

use std::collections::BTreeMap;

use fm_core::{GraphDirection, MermaidDiagramIr};

use super::{
    BlockBetaGridItem, ClusterCaptionLayout, LayoutRect, LayoutSpacing, block_beta_direct_items,
    block_beta_group_used_columns, block_beta_inner_columns, block_beta_item_span,
    cluster_bounds_for_content,
};

enum Content {
    Node(usize),
    Group(MeasuredGrid),
}

struct Cell {
    content: Content,
    row: usize,
    col: usize,
    end: usize,
    left: f64,
    right: f64,
    y: f64,
}

#[derive(Clone, Copy, Default)]
struct Footprint {
    // Intervals in grid coordinates. The outer frame and its descendants can extend
    // beyond a cell's allocation. Unframed groups still carry their descendant frames.
    nodes: Option<(f64, f64)>,
    frames: Option<(f64, f64)>,
}

fn union(a: Option<(f64, f64)>, b: Option<(f64, f64)>) -> Option<(f64, f64)> {
    match (a, b) {
        (Some((l, r)), Some((x, y))) => Some((l.min(x), r.max(y))),
        _ => a.or(b),
    }
}

impl Footprint {
    fn shifted(self, offset: f64) -> Self {
        let shift = |(start, end)| (start + offset, end + offset);
        Self {
            nodes: self.nodes.map(shift),
            frames: self.frames.map(shift),
        }
    }

    fn include(&mut self, other: Self) {
        self.nodes = union(self.nodes, other.nodes);
        self.frames = union(self.frames, other.frames);
    }
}

impl Cell {
    fn footprint(&self, gap: f32) -> Footprint {
        match &self.content {
            Content::Node(_) => Footprint {
                nodes: Some((
                    self.left + f64::from(gap) * 0.5,
                    self.right - f64::from(gap) * 0.5,
                )),
                frames: None,
            },
            Content::Group(grid) => {
                // place() distributes surplus width between the child's columns. A larger
                // slot cannot move its leftmost extent left or its rightmost extent farther
                // right than the slot grows. Keep those outer bounds for the parent.
                let project = |(l, r)| (self.left + l, self.right + (r - grid.width));
                Footprint {
                    nodes: grid.footprint.nodes.map(project),
                    frames: grid.footprint.frames.map(project),
                }
            }
        }
    }

    fn vertical_footprint(&self, node_sizes: &[(f32, f32)]) -> Footprint {
        match &self.content {
            Content::Node(index) => {
                let half_height = f64::from(node_sizes[*index].1) * 0.5;
                Footprint {
                    nodes: Some((-half_height, half_height)),
                    frames: None,
                }
            }
            Content::Group(grid) => grid.vertical_footprint,
        }
        .shifted(self.y)
    }
}

pub(super) struct MeasuredGrid {
    cells: Vec<Cell>,
    footprint: Footprint,
    vertical_footprint: Footprint,
    columns: usize,
    rows: usize,
    pub(super) width: f64,
}

impl MeasuredGrid {
    pub(super) fn measure(
        ir: &MermaidDiagramIr,
        items: &[BlockBetaGridItem],
        columns: usize,
        pitch: (f64, f64),
        spacing: LayoutSpacing,
        metrics: &fm_core::FontMetrics,
        node_sizes: &[(f32, f32)],
    ) -> Self {
        let (column_pitch, row_pitch) = pitch;
        let gap = spacing.node_spacing;
        let mut cells = Vec::with_capacity(items.len());
        let mut col = 0;
        let mut row = 0;
        let mut row_height = 1;
        let mut used = 0;
        // Each [col, end) slot needs at least the measured width of its content, plus
        // its trailing gutter. Store only constraints exceeding the nominal slot.
        let mut deficits = Vec::new();
        for &item in items {
            let span = block_beta_item_span(ir, item, columns);
            if span > columns - col {
                col = 0;
                row += row_height;
                row_height = 1;
            }
            let end = col + span;
            used = used.max(end);
            let slot = column_pitch * span as f64;
            let (content, width) = match item {
                BlockBetaGridItem::Node(index) => (
                    Content::Node(index),
                    f64::from(node_sizes[index].0) + f64::from(gap),
                ),
                BlockBetaGridItem::Group(group) => {
                    let children = block_beta_direct_items(ir, Some(group));
                    let inner_columns = block_beta_group_used_columns(
                        ir,
                        &children,
                        block_beta_inner_columns(ir, group, span),
                    );
                    let mut grid = Self::measure(
                        ir,
                        &children,
                        inner_columns,
                        (slot / inner_columns as f64, row_pitch),
                        spacing,
                        metrics,
                        node_sizes,
                    );
                    grid.include_frame(ir, group, spacing, metrics);
                    row_height = row_height.max(grid.rows);
                    let width = grid.width;
                    (Content::Group(grid), width)
                }
            };
            if width > slot {
                deficits.push((end, col, width - slot));
            }
            cells.push(Cell {
                content,
                row,
                col,
                end,
                left: column_pitch * col as f64,
                right: column_pitch * end as f64,
                y: row as f64 * row_pitch,
            });
            col = end;
            if col == columns {
                col = 0;
                row += row_height;
                row_height = 1;
            }
        }

        // Prefix growth at the right boundary must cover growth at the left boundary
        // plus the deficit. End-ordered constraints settle each boundary exactly once.
        // Sparse boundaries keep memory proportional to items even for huge declared spans.
        deficits.sort_unstable_by_key(|&(end, _, _)| end);
        let mut growth = BTreeMap::new();
        let mut total_growth = 0.0_f64;
        for (end, start, extra) in deficits {
            let prior = growth.range(..=start).next_back().map_or(0.0, |(_, x)| *x);
            total_growth = total_growth.max(prior + extra);
            growth.insert(end, total_growth);
        }
        if !growth.is_empty() {
            for cell in &mut cells {
                let offset = |col| growth.range(..=col).next_back().map_or(0.0, |(_, x)| *x);
                cell.left += offset(cell.col);
                cell.right += offset(cell.end);
            }
        }
        let gutters = Self::separate_frames(&mut cells, gap);
        let mut footprint = Footprint::default();
        for cell in &cells {
            footprint.include(cell.footprint(gap));
        }
        let vertical_footprint = Self::separate_rows(&mut cells, node_sizes);
        Self {
            cells,
            footprint,
            vertical_footprint,
            columns: used.max(1),
            rows: (row + if col == 0 { 0 } else { row_height }).max(1),
            width: used as f64 * column_pitch + total_growth + gutters,
        }
    }

    fn include_frame(
        &mut self,
        ir: &MermaidDiagramIr,
        group: fm_core::IrSubgraphId,
        spacing: LayoutSpacing,
        metrics: &fm_core::FontMetrics,
    ) {
        let Some(id) = ir.graph.subgraph(group).and_then(|group| group.cluster) else {
            return;
        };
        let (Some(cluster), Some(nodes), Some(vertical_nodes)) = (
            ir.clusters.get(id.0),
            self.footprint.nodes,
            self.vertical_footprint.nodes,
        ) else {
            return;
        };
        let title = cluster
            .title
            .and_then(|id| ir.labels.get(id.0))
            .map(|label| label.text.as_str());
        let caption = ClusterCaptionLayout::new(ir, id.0, title, metrics);
        let rect = |((left, right), (top, bottom)): ((f64, f64), (f64, f64))| LayoutRect {
            x: left as f32,
            width: (right - left) as f32,
            y: top as f32,
            height: (bottom - top) as f32,
        };
        let bounds = cluster_bounds_for_content(
            rect((nodes, vertical_nodes)),
            self.footprint
                .frames
                .zip(self.vertical_footprint.frames)
                .into_iter()
                .map(rect),
            &caption,
            spacing,
        );
        self.footprint.frames = Some((f64::from(bounds.x), f64::from(bounds.x + bounds.width)));
        self.vertical_footprint.frames =
            Some((f64::from(bounds.y), f64::from(bounds.y + bounds.height)));
    }

    /// Keep each row aligned while clearing all earlier painted content. Nested grids
    /// bring their measured descendants and frame padding into the row's footprint.
    fn separate_rows(cells: &mut [Cell], node_sizes: &[(f32, f32)]) -> Footprint {
        let mut placed = Footprint::default();
        let mut shift = 0.0_f64;
        for row in cells.chunk_by_mut(|a, b| a.row == b.row) {
            let mut current = Footprint::default();
            for cell in row.iter() {
                current.include(cell.vertical_footprint(node_sizes));
            }
            if (placed.frames.is_some() || current.frames.is_some())
                && let (Some((_, bottom)), Some((top, _))) = (
                    union(placed.nodes, placed.frames),
                    union(current.nodes, current.frames),
                )
            {
                // Frame strokes extend half a unit outside their measured rectangles.
                shift = shift.max(bottom + 2.0 - top);
            }
            for cell in row {
                cell.y += shift;
            }
            placed.include(current.shifted(shift));
        }
        placed
    }

    /// Insert space only at boundaries where neighboring painted extents touch. All
    /// rows retain the same column coordinates. In rows where the boundary needs less
    /// clearance, the two adjacent slots divide the surplus; a spanning cell absorbs it.
    fn separate_frames(cells: &mut [Cell], gap: f32) -> f64 {
        let mut boundaries = BTreeMap::<usize, f64>::new();
        let mut row_gutters = BTreeMap::new();
        for pair in cells.windows(2) {
            let [left, right] = pair else { continue };
            if left.row != right.row {
                continue;
            }
            let a = left.footprint(gap);
            let b = right.footprint(gap);
            if a.frames.is_none() && b.frames.is_none() {
                continue;
            }
            let (Some((_, end)), Some((start, _))) =
                (union(a.nodes, a.frames), union(b.nodes, b.frames))
            else {
                continue;
            };
            // Both SVG frame borders have a one-unit stroke centered on their bounds.
            let clearance = end - start + 2.0;
            if clearance > 0.0 {
                let widest = boundaries.entry(right.col).or_default();
                *widest = widest.max(clearance);
                row_gutters.insert((right.row, right.col), clearance);
            }
        }
        if boundaries.is_empty() {
            return 0.0;
        }
        let mut total = 0.0;
        for width in boundaries.values_mut() {
            total += *width;
            *width = total;
        }
        let offset = |row, col, side| {
            let before = boundaries
                .range(..col)
                .next_back()
                .map_or(0.0, |(_, &sum)| sum);
            let Some(&after) = boundaries.get(&col) else {
                return before;
            };
            let gutter = row_gutters.get(&(row, col)).copied().unwrap_or(0.0);
            (before + after + side * gutter) * 0.5
        };
        for cell in cells {
            cell.left += offset(cell.row, cell.col, 1.0);
            cell.right += offset(cell.row, cell.end, -1.0);
        }
        total
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn place(
        &self,
        direction: GraphDirection,
        left: f64,
        width: f64,
        base_col: usize,
        base_row: usize,
        origin_y: f64,
        gap: f32,
        node_sizes: &mut [(f32, f32)],
        ranks: &mut [usize],
        orders: &mut [usize],
        centers: &mut [(f32, f32)],
    ) {
        // A wider sibling in another row can grow this group's allocated slot. Share
        // that extra width among its columns, preserving all intrinsic widths.
        let extra_per_column = (width - self.width).max(0.0) / self.columns as f64;
        for cell in &self.cells {
            let x = left + cell.left + extra_per_column * cell.col as f64;
            let slot_width =
                cell.right - cell.left + extra_per_column * (cell.end - cell.col) as f64;
            let row = base_row + cell.row;
            let col = base_col.saturating_add(cell.col);
            match &cell.content {
                Content::Node(index) => {
                    centers[*index] = ((x + slot_width * 0.5) as f32, (origin_y + cell.y) as f32);
                    node_sizes[*index].0 = node_sizes[*index].0.max(slot_width as f32 - gap);
                    (ranks[*index], orders[*index]) =
                        if matches!(direction, GraphDirection::LR | GraphDirection::RL) {
                            (col, row)
                        } else {
                            (row, col)
                        };
                }
                Content::Group(group) => group.place(
                    direction,
                    x,
                    slot_width,
                    col,
                    row,
                    origin_y + cell.y,
                    gap,
                    node_sizes,
                    ranks,
                    orders,
                    centers,
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{LayoutAlgorithm, LayoutConfig, LayoutSpacing, layout_diagram_traced_with_config};

    #[test]
    fn stacked_nested_groups_clear_other_frames_and_following_nodes() {
        let source = concat!(
            "block-beta\ncolumns 2\nheading[\"Service topology\"]:2\n",
            "block:first\n  columns 1\n  block:innerFirst\n    a\n  end\n  b\nend\n",
            "block:second\n  columns 1\n  c\n  block:innerSecond\n    d\n  end\nend\n",
            "block:third:2\n  columns 2\n  block:innerThird\n    e\n  end\n  f\nend\n",
            "finish[\"Ship changes\"]:2\nafter[\"Observe changes\"]:2\n",
        );
        let ir = fm_parser::parse(source).ir;
        for (font_size, padding, rank_spacing) in [(15.0, 28.0, 64.0), (36.0, 52.0, 12.0)] {
            let config = LayoutConfig {
                font_metrics: Some(fm_core::FontMetrics::monospace(font_size)),
                spacing: LayoutSpacing {
                    rank_spacing,
                    cluster_padding: padding,
                    ..Default::default()
                },
                ..Default::default()
            };
            let layout =
                layout_diagram_traced_with_config(&ir, LayoutAlgorithm::Auto, config.clone())
                    .layout;
            let separated = |a: crate::LayoutRect, b: crate::LayoutRect| {
                a.x + a.width + 1.99 <= b.x
                    || b.x + b.width + 1.99 <= a.x
                    || a.y + a.height + 1.99 <= b.y
                    || b.y + b.height + 1.99 <= a.y
            };
            for frame in &layout.clusters {
                let members = &ir.clusters[frame.cluster_index].members;
                for node in &layout.nodes {
                    if !members.iter().any(|id| id.0 == node.node_index) {
                        assert!(
                            separated(frame.bounds, node.bounds),
                            "frame {} overlaps outside node {}",
                            frame.cluster_index,
                            node.node_id,
                        );
                    }
                }
                for other in &layout.clusters {
                    if !ir.clusters[other.cluster_index]
                        .members
                        .iter()
                        .any(|id| members.contains(id))
                    {
                        assert!(separated(frame.bounds, other.bounds));
                    }
                }
            }
            let node = |id| layout.nodes.iter().find(|node| node.node_id == id).unwrap();
            assert!(
                (node("after").bounds.y
                    - node("finish").bounds.y
                    - node("finish").bounds.height
                    - rank_spacing * 0.6)
                    .abs()
                    < 0.01,
            );
            assert_eq!(
                layout,
                layout_diagram_traced_with_config(&ir, LayoutAlgorithm::Grid, config).layout,
            );
        }
    }

    #[test]
    fn block_beta_frames_clear_neighbors_while_plain_cells_keep_their_spacing() {
        let ir = fm_parser::parse(concat!(
            "block-beta\ncolumns 2\nblock:first\n  a\nend\n",
            "block:second\n  b\nend\n",
            "c d\nheader:2\nblock:third\n  e\nend\nf\n",
        ))
        .ir;
        for gap in [40.0, 12.0, 76.0] {
            let config = LayoutConfig {
                spacing: LayoutSpacing {
                    node_spacing: gap,
                    ..Default::default()
                },
                ..Default::default()
            };
            let layout =
                layout_diagram_traced_with_config(&ir, LayoutAlgorithm::Grid, config).layout;
            let node = |id| {
                layout
                    .nodes
                    .iter()
                    .find(|n| n.node_id == id)
                    .unwrap()
                    .bounds
            };
            let frame = |index| {
                layout
                    .clusters
                    .iter()
                    .find(|c| c.cluster_index == index)
                    .unwrap()
                    .bounds
            };
            assert!(frame(1).x >= frame(0).x + frame(0).width + 1.99);
            assert!(node("f").x >= frame(2).x + frame(2).width + 1.99);
            assert!((node("d").x - node("c").x - node("c").width - gap).abs() < 0.01);
            assert!((node("header").x - node("c").x).abs() < 0.01);
            assert!(
                (node("header").x + node("header").width - node("d").x - node("d").width).abs()
                    < 0.01
            );
            if gap >= 56.0 {
                assert!((node("b").x - node("a").x - node("a").width - gap).abs() < 0.01);
            }
        }
    }

    #[test]
    fn block_beta_nested_columns_reserve_their_measured_width_in_every_ancestor() {
        let ir = fm_parser::parse(concat!(
            "block-beta\ncolumns 2\n",
            "block:outer\n  columns 2\n  block:inner\n    columns 2\n",
            "    a[\"Request broker\"] b[\"Request broker\"]\n",
            "    footer[\"Footer\"]:2\n  end\n  c[\"Request broker\"]\nend\n",
            "d[\"Request broker\"]\nheader[\"All columns\"]:2\n",
            "style a font-size:48px\nstyle b font-size:48px\n",
        ))
        .ir;
        let gap = 36.0;
        let config = LayoutConfig {
            font_metrics: Some(fm_core::FontMetrics::monospace(24.0)),
            spacing: LayoutSpacing {
                node_spacing: gap,
                ..Default::default()
            },
            ..Default::default()
        };
        let layout =
            layout_diagram_traced_with_config(&ir, LayoutAlgorithm::Auto, config.clone()).layout;
        let bounds = |id: &str| {
            layout
                .nodes
                .iter()
                .find(|node| node.node_id == id)
                .unwrap()
                .bounds
        };
        let right = |id: &str| bounds(id).x + bounds(id).width;
        let mid_y = |id: &str| bounds(id).y + bounds(id).height / 2.0;
        for (left, next) in [("a", "b"), ("b", "c"), ("c", "d")] {
            assert!((mid_y(left) - mid_y(next)).abs() < 0.01);
            assert!(
                (bounds(next).x - right(left) - gap).abs() < 0.01,
                "{left}, {next}"
            );
        }
        // A span within the inner grid and another in the root cover their own full row.
        assert!((bounds("footer").x - bounds("a").x).abs() < 0.01);
        assert!((right("footer") - right("b")).abs() < 0.01);
        assert!((bounds("header").x - bounds("a").x).abs() < 0.01);
        assert!((right("header") - right("d")).abs() < 0.01);
        assert!(mid_y("header") > mid_y("footer"));
        assert_eq!(
            layout,
            layout_diagram_traced_with_config(&ir, LayoutAlgorithm::Grid, config).layout
        );
    }
}
