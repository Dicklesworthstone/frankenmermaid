//! Intrinsic widths for nested block-beta grids. An outer column may contain an entire
//! multi-column grid. Its children set a lower bound on that column even when another
//! row spans the same columns differently.

use std::collections::BTreeMap;

use fm_core::{GraphDirection, MermaidDiagramIr};

use super::{
    BlockBetaGridItem, block_beta_direct_items, block_beta_group_used_columns,
    block_beta_inner_columns, block_beta_item_span,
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
}

pub(super) struct MeasuredGrid {
    cells: Vec<Cell>,
    columns: usize,
    rows: usize,
    pub(super) width: f64,
}

impl MeasuredGrid {
    pub(super) fn measure(
        ir: &MermaidDiagramIr,
        items: &[BlockBetaGridItem],
        columns: usize,
        pitch: f64,
        gap: f32,
        node_sizes: &[(f32, f32)],
    ) -> Self {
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
            let slot = pitch * span as f64;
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
                    let grid = Self::measure(
                        ir,
                        &children,
                        inner_columns,
                        slot / inner_columns as f64,
                        gap,
                        node_sizes,
                    );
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
                left: pitch * col as f64,
                right: pitch * end as f64,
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
        Self {
            cells,
            columns: used.max(1),
            rows: (row + if col == 0 { 0 } else { row_height }).max(1),
            width: used as f64 * pitch + total_growth,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn place(
        &self,
        direction: GraphDirection,
        left: f64,
        width: f64,
        base_col: usize,
        base_row: usize,
        row_pitch: f32,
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
                    centers[*index] = ((x + slot_width * 0.5) as f32, row as f32 * row_pitch);
                    node_sizes[*index].0 = node_sizes[*index].0.max(slot_width as f32 - gap);
                    (ranks[*index], orders[*index]) =
                        if matches!(direction, GraphDirection::LR | GraphDirection::RL) {
                            (col, row)
                        } else {
                            (row, col)
                        };
                }
                Content::Group(group) => group.place(
                    direction, x, slot_width, col, row, row_pitch, gap, node_sizes, ranks, orders,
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
        let layout = layout_diagram_traced_with_config(&ir, LayoutAlgorithm::Auto, config.clone())
            .layout;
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
