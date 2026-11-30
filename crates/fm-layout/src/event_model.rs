//! `eventmodeling` layout: timeframes in type swimlanes, placed the way the pinned mermaid 11.15.0
//! `eventmodeling` db places them.
//!
//! - Every frame's box is its measured text plus 10px padding, with a minimum of 80 × 80,
//!   plus 10px padding again (upstream's `boxPadding` twice). Large fonts and complete data
//!   rows grow the box rather than being forced into a fixed pixel maximum.
//! - Boxes advance left to right in SOURCE order, from x = 250 (or a wider measured lane-caption
//!   gutter): a frame
//!   in the same lane as the previous one sits 10px right of that lane's last box; a frame that
//!   changes lane starts 80px left of the previous box's right edge, so the model reads as a
//!   staircase.
//! - Lanes stack top to bottom in upstream's key order (UI/Automation, Command/Read Model, Events,
//!   each followed by its namespaced lanes), 10px apart, each as tall as its tallest box + 30px
//!   (at least 100px), and as wide as the whole model.
//! - A flow arrow leaves its source two thirds along and enters its target one third along, from
//!   the edges that face each other.
//!
//! Boxes, lanes and arrows are ordinary node boxes, clusters and edge routes, so every backend draws
//! the model without a family-specific branch.

use std::sync::Arc;

use fm_core::{FontMetrics, IrEndpoint, MermaidDiagramIr};

use crate::cluster_caption::ClusterCaptionLayout;
use crate::{
    DiagramLayout, LayoutClusterBox, LayoutEdgePath, LayoutExtensions, LayoutNodeBox, LayoutPoint,
    LayoutRect, LayoutStats, LayoutTrace, TracedLayout, compute_edge_length_metrics, push_snapshot,
};

/// Upstream `diagramProps`.
const CONTENT_START_X: f32 = 250.0;
const BOX_PADDING: f32 = 10.0;
const BOX_OVERLAP: f32 = 90.0;
const SWIMLANE_MIN_HEIGHT: f32 = 70.0;
const SWIMLANE_PADDING: f32 = 15.0;
const SWIMLANE_GAP: f32 = 10.0;

/// Lay out an `eventmodeling` diagram.
#[must_use]
pub(crate) fn layout_diagram_event_model_traced(
    ir: &MermaidDiagramIr,
    metrics: &FontMetrics,
) -> TracedLayout {
    let mut trace = LayoutTrace::default();
    let empty = fm_core::IrEventModelMeta::default();
    let meta = ir.event_model_meta.as_ref().unwrap_or(&empty);
    let lane_count = meta.lanes.len();
    let lane_captions: Vec<_> = meta
        .lanes
        .iter()
        .map(|&cluster| ClusterCaptionLayout::new(ir, cluster, None, metrics))
        .collect();
    let content_start_x = lane_captions
        .iter()
        .map(|caption| caption.width + BOX_PADDING)
        .fold(CONTENT_START_X, f32::max);
    let node_sizes: Vec<_> = ir
        .nodes
        .iter()
        .enumerate()
        .map(|(node_index, node)| {
            let metrics = ir.effective_node_font_metrics(node_index, metrics);
            // The name is bold, while subsequent data rows render in monospace. Keep the
            // established ASCII calibration; count complete Unicode glyphs for code data.
            let label = ir.node_layout_text(node, &metrics);
            let mut lines = label.lines();
            let name_width = lines
                .next()
                .map_or(0.0, |name| metrics.estimate_width(name) * 1.1);
            let code_metrics = FontMetrics::monospace(metrics.font_size());
            #[allow(clippy::cast_precision_loss)]
            let code_width = lines
                .map(|line| {
                    let columns = if line.is_ascii() {
                        line.len() as f32
                    } else {
                        code_metrics.estimate_width(line) / code_metrics.avg_char_width()
                    };
                    let monospace_width = columns * metrics.font_size() * 0.62;
                    // Native rich labels use monospace code spans; shared Scene text currently
                    // uses the node face for the full row. Both must fit the same card.
                    monospace_width.max(metrics.estimate_width(line))
                })
                .fold(0.0_f32, f32::max);
            let text_h = metrics.estimate_height(&label);
            let text_w = name_width.max(code_width);
            // Fixed pixel ceilings clipped authored fonts and long data blocks. This diagram
            // has no fixed chart coordinates: its cards and lanes can grow with their text.
            (
                2.0f32.mul_add(BOX_PADDING, text_w).max(80.0) + 2.0 * BOX_PADDING,
                2.0f32.mul_add(BOX_PADDING, text_h).max(80.0) + 2.0 * BOX_PADDING,
            )
        })
        .collect();

    // Boxes in source order, as upstream's `evolveFramePositioned` places them.
    let mut lane_right = vec![0.0_f32; lane_count];
    let mut lane_tallest = vec![0.0_f32; lane_count];
    let mut placed: Vec<(usize, usize, f32, f32, f32)> = Vec::with_capacity(meta.frames.len());
    let mut previous: Option<(usize, f32)> = None;
    let mut max_right = 0.0_f32;
    for &(node, lane) in &meta.frames {
        if node >= ir.nodes.len() || lane >= lane_count {
            continue;
        }
        let (width, height) = node_sizes[node];
        let x = match previous {
            None => content_start_x,
            Some((previous_lane, _)) if previous_lane == lane && lane_right[lane] > 0.0 => {
                lane_right[lane] + BOX_PADDING
            }
            // ⚠️ Upstream steps off the previous box only, so RETURNING to a lane after a narrow
            // detour lands on that lane's own last box. The staircase is kept; the overlap is not.
            Some((_, previous_right)) => {
                (previous_right - BOX_OVERLAP + BOX_PADDING).max(if lane_right[lane] > 0.0 {
                    lane_right[lane] + BOX_PADDING
                } else {
                    0.0
                })
            }
        };
        let right = x + width + BOX_PADDING;
        lane_right[lane] = x + width;
        lane_tallest[lane] = lane_tallest[lane].max(height);
        max_right = max_right.max(right);
        previous = Some((lane, right));
        placed.push((node, lane, x, width, height));
    }

    // Lanes stacked top to bottom.
    let mut lane_top = vec![0.0_f32; lane_count];
    let mut lane_height = vec![0.0_f32; lane_count];
    let mut cursor = 0.0_f32;
    for lane in 0..lane_count {
        lane_top[lane] = cursor;
        lane_height[lane] = 2.0f32.mul_add(
            SWIMLANE_PADDING,
            SWIMLANE_MIN_HEIGHT
                .max(lane_tallest[lane])
                .max(lane_captions[lane].height),
        );
        cursor += lane_height[lane] + SWIMLANE_GAP;
    }
    let total_height = (cursor - SWIMLANE_GAP).max(0.0);
    let total_width = max_right.max(if lane_count == 0 {
        0.0
    } else {
        content_start_x
    }) + SWIMLANE_PADDING;

    let mut boxes: Vec<Option<LayoutRect>> = vec![None; ir.nodes.len()];
    for &(node, lane, x, width, height) in &placed {
        boxes[node] = Some(LayoutRect {
            x,
            y: lane_top[lane] + SWIMLANE_PADDING,
            width,
            height,
        });
    }
    push_snapshot(
        &mut trace,
        "event_model_frames",
        ir.nodes.len(),
        ir.edges.len(),
        0,
        0,
    );

    let clusters = meta
        .lanes
        .iter()
        .enumerate()
        .map(|(lane, &cluster_index)| {
            let cluster = ir.clusters.get(cluster_index);
            LayoutClusterBox {
                cluster_index,
                span: cluster.map_or_else(Default::default, |c| c.span),
                title: cluster
                    .and_then(|c| c.title)
                    .and_then(|title| ir.labels.get(title.0))
                    .map(|label| label.text.clone()),
                color: None,
                bounds: LayoutRect {
                    x: 0.0,
                    y: lane_top[lane],
                    width: total_width,
                    height: lane_height[lane],
                },
            }
        })
        .collect();

    // Nodes no frame placed (a hand-built IR) retain measured text and separate slots below
    // the lanes. Their geometry must not silently fall back to overlapping 80px boxes.
    let mut fallback_y = total_height + SWIMLANE_GAP;
    let nodes: Vec<LayoutNodeBox> = ir
        .nodes
        .iter()
        .enumerate()
        .map(|(node_index, node)| LayoutNodeBox {
            node_index,
            node_id: node.id.clone(),
            rank: 0,
            order: node_index,
            span: node.span_primary,
            bounds: boxes[node_index].unwrap_or_else(|| {
                let (width, height) = node_sizes[node_index];
                let bounds = LayoutRect {
                    x: content_start_x,
                    y: fallback_y,
                    width,
                    height,
                };
                fallback_y += height + SWIMLANE_GAP;
                bounds
            }),
        })
        .collect();

    let box_of = |endpoint: IrEndpoint| match endpoint {
        IrEndpoint::Node(node) => nodes.get(node.0).map(|n| n.bounds),
        _ => None,
    };
    let edges: Vec<LayoutEdgePath> = ir
        .edges
        .iter()
        .enumerate()
        .map(|(edge_index, edge)| {
            let points = match (box_of(edge.from), box_of(edge.to)) {
                (Some(source), Some(target)) => {
                    let upwards = source.y > target.y;
                    let (source_y, target_y) = if upwards {
                        (source.y, target.y + target.height)
                    } else {
                        (source.y + source.height, target.y)
                    };
                    smallvec::smallvec![
                        LayoutPoint {
                            x: source.x + source.width * 2.0 / 3.0,
                            y: source_y,
                        },
                        LayoutPoint {
                            x: target.x + target.width / 3.0,
                            y: target_y,
                        },
                    ]
                }
                _ => smallvec::SmallVec::new(),
            };
            LayoutEdgePath {
                edge_index,
                span: edge.span,
                points,
                reversed: false,
                is_self_loop: false,
                parallel_offset: 0.0,
                bundle_count: 1,
                bundled: false,
            }
        })
        .collect();

    let mut bounds = LayoutRect {
        x: 0.0,
        y: 0.0,
        width: total_width,
        height: total_height,
    };
    for node in &nodes {
        let b = node.bounds;
        bounds.width = bounds.width.max(b.x + b.width);
        bounds.height = bounds.height.max(b.y + b.height);
    }
    let (total_edge_length, reversed_edge_total_length) = compute_edge_length_metrics(&edges);
    let stats = LayoutStats {
        node_count: ir.nodes.len(),
        edge_count: ir.edges.len(),
        total_edge_length,
        reversed_edge_total_length,
        phase_iterations: trace.snapshots.len(),
        ..LayoutStats::default()
    };
    TracedLayout {
        layout: Arc::new(DiagramLayout {
            nodes,
            clusters,
            cycle_clusters: Vec::new(),
            edges,
            bounds,
            stats,
            extensions: LayoutExtensions::default(),
            dirty_regions: Vec::new(),
        }),
        trace,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display_node_label_ref;

    fn layout(source: &str) -> (MermaidDiagramIr, DiagramLayout) {
        let ir = fm_parser::parse(source).ir;
        let traced = layout_diagram_event_model_traced(&ir, &FontMetrics::default_metrics());
        (ir, Arc::unwrap_or_clone(traced.layout))
    }

    /// The canonical cart model: UI, command, event, read model, UI. Lanes come out in upstream's
    /// order, every lane change overlaps the previous box by 80px, and the flow runs frame to frame.
    #[test]
    fn frames_staircase_through_the_type_lanes() {
        let (ir, layout) = layout(
            "eventmodeling\ntf 01 ui CartScreen\ntf 02 cmd AddItem\ntf 03 evt ItemAdded\ntf 04 rmo CartItems\ntf 05 ui CartScreen2\n",
        );
        let titles: Vec<&str> = layout
            .clusters
            .iter()
            .map(|c| c.title.as_deref().unwrap_or(""))
            .collect();
        assert_eq!(titles, ["UI/Automation", "Command/Read Model", "Events"]);
        let b = |i: usize| layout.nodes[i].bounds;
        assert_eq!(b(0).x, CONTENT_START_X);
        // Each frame entering a lane for the first time steps 80px back under the previous box.
        for i in 1..3 {
            let previous_right = b(i - 1).x + b(i - 1).width + BOX_PADDING;
            assert!(
                (b(i).x - (previous_right - BOX_OVERLAP + BOX_PADDING)).abs() < 0.01,
                "frame {i} is not stepped off frame {}",
                i - 1
            );
        }
        // Lanes stack with their gap, and each box sits inside its lane.
        assert!(
            layout.clusters[1].bounds.y
                > layout.clusters[0].bounds.y + layout.clusters[0].bounds.height
        );
        assert!(b(2).y > b(1).y && b(1).y > b(0).y);
        // UI -> command -> event -> read model -> UI: four arrows; the last climbs back up.
        assert_eq!(ir.edges.len(), 4);
        let last = &layout.edges[3].points;
        assert!(last[0].y > last[1].y, "the read model -> UI arrow climbs");
        assert!(
            (last[0].y - b(3).y).abs() < 0.01,
            "an upward arrow leaves the top edge"
        );
        assert!((last[1].y - (b(4).y + b(4).height)).abs() < 0.01);
    }

    /// Returning to a lane after a narrow detour never lands on that lane's own last box, which
    /// upstream's step-off-the-previous-box rule alone would do.
    #[test]
    fn returning_to_a_lane_never_overlaps_its_last_box() {
        let (_, layout) = layout(
            "eventmodeling\ntf 01 cmd PlaceAnOrderWithAVeryLongName\ntf 02 evt E\ntf 03 rmo Orders\n",
        );
        let (first, back) = (layout.nodes[0].bounds, layout.nodes[2].bounds);
        assert_eq!(first.y, back.y, "both sit in the command/read-model lane");
        assert!(
            back.x >= first.x + first.width + BOX_PADDING - 0.01,
            "{first:?} {back:?}"
        );
    }

    /// Consecutive frames in ONE lane sit side by side, 10px apart.
    #[test]
    fn frames_in_one_lane_sit_side_by_side() {
        let (_, layout) = layout("eventmodeling\ntf 01 evt A\ntf 02 evt B\n");
        let (a, b) = (layout.nodes[0].bounds, layout.nodes[1].bounds);
        assert!((b.x - (a.x + a.width + BOX_PADDING)).abs() < 0.01);
        assert_eq!(a.y, b.y);
        assert_eq!(layout.clusters.len(), 1);
    }

    #[test]
    fn configured_typography_grows_cards_and_lanes_without_changing_model_order() {
        let ir = fm_parser::parse(
            "eventmodeling\ntf 01 ui CartScreen\n\
             tf 02 cmd AddItem {\n  itemId: 42\n  quantity: 2\n}\n\
             tf 03 evt ItemAdded\ntf 04 rmo CartItems\ntf 05 ui CartScreen2\n",
        )
        .ir;
        let original_labels = ir.labels.clone();
        let original_meta = ir.event_model_meta.clone();
        let normal = layout_diagram_event_model_traced(&ir, &FontMetrics::default_metrics());
        let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 38.0,
            line_height: 2.0,
            preset: fm_core::FontPreset::Monospace,
            ..Default::default()
        });
        let enlarged = layout_diagram_event_model_traced(&ir, &metrics);
        let meta = ir.event_model_meta.as_ref().expect("event model metadata");
        assert!(enlarged.layout.nodes[1].bounds.width > normal.layout.nodes[1].bounds.width);
        assert!(enlarged.layout.nodes[1].bounds.height > normal.layout.nodes[1].bounds.height);
        assert!(
            enlarged.layout.clusters[1].bounds.height > normal.layout.clusters[1].bounds.height
        );
        assert_eq!(
            enlarged
                .layout
                .clusters
                .iter()
                .map(|lane| lane.title.as_deref())
                .collect::<Vec<_>>(),
            ["UI/Automation", "Command/Read Model", "Events"].map(Some)
        );
        let mut right_by_lane = vec![0.0_f32; meta.lanes.len()];
        for &(node, lane) in &meta.frames {
            let bounds = enlarged.layout.nodes[node].bounds;
            let container = enlarged.layout.clusters[lane].bounds;
            assert!(bounds.x >= right_by_lane[lane]);
            assert!(bounds.y >= container.y + SWIMLANE_PADDING);
            assert!(
                bounds.y + bounds.height
                    <= container.y + container.height - SWIMLANE_PADDING + 0.001
            );
            right_by_lane[lane] = bounds.x + bounds.width + BOX_PADDING;
        }
        for path in &enlarged.layout.edges {
            let edge = &ir.edges[path.edge_index];
            let (IrEndpoint::Node(source), IrEndpoint::Node(target)) = (edge.from, edge.to) else {
                panic!("event model edges join frames");
            };
            let source = enlarged.layout.nodes[source.0].bounds;
            let target = enlarged.layout.nodes[target.0].bounds;
            assert!((path.points[0].x - (source.x + source.width * 2.0 / 3.0)).abs() < 0.001);
            assert!((path.points[1].x - (target.x + target.width / 3.0)).abs() < 0.001);
            let (source_y, target_y) = if source.y > target.y {
                (source.y, target.y + target.height)
            } else {
                (source.y + source.height, target.y)
            };
            assert_eq!(path.points[0].y, source_y);
            assert_eq!(path.points[1].y, target_y);
        }
        assert_eq!(
            enlarged.layout,
            layout_diagram_event_model_traced(&ir, &metrics).layout
        );
        assert_eq!(ir.labels, original_labels);
        assert_eq!(ir.event_model_meta, original_meta);
    }

    #[test]
    fn authored_card_and_lane_fonts_reserve_independent_measured_space() {
        let mut ir = fm_parser::parse(
            "eventmodeling\ntf 01 cmd iiiiiiiiiiiiiiii\ntf 02 evt Confirmation\n",
        )
        .ir;
        let metrics = FontMetrics::default_metrics();
        let normal = layout_diagram_event_model_traced(&ir, &metrics);
        let style = ir.nodes[0]
            .inline_style
            .get_or_insert_with(|| Box::new(fm_core::parse_style_string("")));
        style.properties.insert("font-size".into(), "48px".into());
        style
            .properties
            .insert("font-family".into(), "monospace".into());
        let cluster = ir
            .event_model_meta
            .as_ref()
            .expect("event model metadata")
            .lanes[0];
        ir.style_refs.push(fm_core::IrStyleRef {
            target: fm_core::IrStyleTarget::Cluster(cluster),
            style: "font-size:42px,font-family:monospace".to_owned(),
            span: fm_core::Span::default(),
        });
        let enlarged = layout_diagram_event_model_traced(&ir, &metrics);
        let caption = ClusterCaptionLayout::new(&ir, cluster, None, &metrics);
        let card = enlarged.layout.nodes[0].bounds;
        assert!(
            card.width > 470.0,
            "a declared font must not hit the old width cap"
        );
        assert!(card.x >= caption.width + BOX_PADDING);
        assert!(card.x > CONTENT_START_X);
        for obstacle in caption.obstacles(enlarged.layout.clusters[0].bounds) {
            assert!(obstacle.x + obstacle.width + BOX_PADDING <= card.x);
        }
        assert_eq!(
            normal.layout.nodes[1].bounds.width,
            enlarged.layout.nodes[1].bounds.width,
            "the other frame keeps its own font metrics"
        );
        assert_eq!(
            normal.layout.nodes[1].bounds.height,
            enlarged.layout.nodes[1].bounds.height
        );
    }

    #[test]
    fn complete_large_data_blocks_outgrow_the_old_fixed_pixel_caps() {
        let data = (0..20)
            .map(|index| format!("  field_{index}: value"))
            .collect::<Vec<_>>()
            .join("\n");
        let source = format!(
            "eventmodeling\ntf 01 evt {} {{\n{data}\n}}\n",
            "W".repeat(30)
        );
        let ir = fm_parser::parse(&source).ir;
        let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 48.0,
            line_height: 1.8,
            preset: fm_core::FontPreset::Monospace,
            ..Default::default()
        });
        let traced = layout_diagram_event_model_traced(&ir, &metrics);
        let card = traced.layout.nodes[0].bounds;
        let label = display_node_label_ref(&ir, &ir.nodes[0]);
        assert!(card.width > 470.0 && card.height > 770.0);
        assert!(
            card.width
                >= metrics.estimate_width(&"W".repeat(30)) * 1.1 + 4.0 * BOX_PADDING - 0.001
        );
        assert!(card.height >= metrics.estimate_height(label) + 4.0 * BOX_PADDING - 0.001);
        let lane = traced.layout.clusters[0].bounds;
        assert!(lane.height >= card.height + 2.0 * SWIMLANE_PADDING);
        assert!(card.x + card.width <= traced.layout.bounds.width);
        assert!(card.y + card.height <= traced.layout.bounds.height);
    }

    #[test]
    fn wide_proportional_data_rows_fit_both_the_card_and_shared_scene() {
        let data = "WMW@".repeat(10);
        let source = format!("eventmodeling\ntf 01 evt N {{ {data} }}\n");
        let ir = fm_parser::parse(&source).ir;
        assert_eq!(ir.nodes.len(), 1);
        let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 30.0,
            preset: fm_core::FontPreset::SansSerif,
            ..Default::default()
        });
        let proportional_width = metrics.estimate_width(&data);
        let old_monospace_width = 40.0 * metrics.font_size() * 0.62;
        assert!(
            proportional_width > old_monospace_width,
            "the fixture must expose the gap between code and proportional advances"
        );
        let traced = layout_diagram_event_model_traced(&ir, &metrics);
        let card = traced.layout.nodes[0].bounds;
        assert!(card.width >= proportional_width + 4.0 * BOX_PADDING - 0.001);
        let scene = crate::build_render_scene_with_metrics(&ir, &traced.layout, &metrics);
        let labels = scene
            .root
            .children
            .iter()
            .find_map(|item| match item {
                crate::RenderItem::Group(group) if group.id.as_deref() == Some("labels") => {
                    Some(group)
                }
                _ => None,
            })
            .expect("the shared scene has a label layer");
        let text = labels
            .children
            .iter()
            .find_map(|item| match item {
                crate::RenderItem::Text(text)
                    if text.source == crate::RenderSource::Node(0) && text.text == data =>
                {
                    Some(text)
                }
                _ => None,
            })
            .expect("the complete data row reaches the shared scene");
        assert_eq!(text.font_size, metrics.font_size());
        assert!(
            text.x - proportional_width * 0.5 >= card.x + BOX_PADDING - 0.001
                && text.x + proportional_width * 0.5
                    <= card.x + card.width - BOX_PADDING + 0.001,
            "the proportional data row must stay inside its measured card"
        );
    }

    #[test]
    fn unplaced_frames_keep_their_font_metrics_and_separate_slots() {
        let mut ir = fm_parser::parse(
            "eventmodeling\ntf 01 ui Screen\ntf 02 cmd VeryLongUnplacedCommand\ntf 03 evt Result\n",
        )
        .ir;
        ir.event_model_meta
            .as_mut()
            .expect("event model metadata")
            .frames
            .truncate(1);
        let metrics = FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 40.0,
            line_height: 1.8,
            ..Default::default()
        });
        let traced = layout_diagram_event_model_traced(&ir, &metrics);
        let first = traced.layout.nodes[1].bounds;
        let second = traced.layout.nodes[2].bounds;
        assert!(first.width > 80.0 && first.height >= 100.0);
        assert!(second.y >= first.y + first.height + SWIMLANE_GAP);
        assert!(second.y + second.height <= traced.layout.bounds.height);
        for lane in &traced.layout.clusters {
            assert!(first.y >= lane.bounds.y + lane.bounds.height);
        }
    }
}
