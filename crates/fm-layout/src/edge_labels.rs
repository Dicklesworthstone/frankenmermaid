//! Collision-aware graph label placement shared by vector and raster renderers.
//!
//! Renderers supply the dimensions of the text they actually paint. Placement is resolved in
//! paint order so an opaque label plate cannot hide an earlier label, node, or foreign route.

use crate::{
    DiagramLayout, ErMarkerGlyph, LayoutEdgePath, LayoutPoint, LayoutRect, MarkerKind,
    edge_label_position,
};
use fm_core::{ArrowType, DiagramType, IrStyleTarget, MermaidDiagramIr};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Diagrams whose labels annotate routed graph edges rather than a specialized chart axis.
#[must_use]
pub fn uses_graph_edge_labels(diagram_type: DiagramType) -> bool {
    matches!(
        diagram_type,
        DiagramType::Flowchart
            | DiagramType::State
            | DiagramType::Class
            | DiagramType::Er
            | DiagramType::Requirement
            | DiagramType::C4Context
            | DiagramType::C4Container
            | DiagramType::C4Component
            | DiagramType::C4Dynamic
            | DiagramType::C4Deployment
    )
}

/// Resolve the same edge style cascade for both measurement and painting.
#[must_use]
pub fn edge_label_style(ir: &MermaidDiagramIr, edge_index: usize) -> BTreeMap<String, String> {
    let mut properties = BTreeMap::new();
    for target in [IrStyleTarget::LinkDefault, IrStyleTarget::Link(edge_index)] {
        for style in &ir.style_refs {
            if style.target == target {
                properties.extend(fm_core::parse_style_string(&style.style).properties);
            }
        }
    }
    if let Some(style) = ir
        .edges
        .get(edge_index)
        .and_then(|edge| edge.inline_style.as_ref())
    {
        properties.extend(style.properties.clone());
    }
    properties
}

/// Measure an edge caption with the same declared size and validated family it paints with.
/// A family-only declaration keeps the surface's secondary-label size and line spacing.
#[must_use]
pub fn edge_label_font_metrics(
    style: &BTreeMap<String, String>,
    metrics: &fm_core::FontMetrics,
    default_font_size: f32,
) -> fm_core::FontMetrics {
    let defaults = fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
        font_size: default_font_size,
        ..metrics.config().clone()
    });
    let font = crate::RenderFont::from_style(style);
    defaults
        .with_style_overrides(style.get("font-size").map(String::as_str), font.family())
        .unwrap_or(defaults)
}

/// Caption footprints, not whole cluster rectangles: an internal transition may use the
/// container's empty space, but neither its connector nor its label may erase the heading.
pub(crate) fn graph_cluster_caption_bounds(
    ir: &MermaidDiagramIr,
    clusters: &[crate::LayoutClusterBox],
    metrics: &fm_core::FontMetrics,
) -> Vec<LayoutRect> {
    let mut captions = Vec::new();
    for cluster in clusters {
        let caption = crate::ClusterCaptionLayout::new(
            ir,
            cluster.cluster_index,
            cluster.title.as_deref(),
            metrics,
        );
        captions.extend(caption.obstacles(cluster.bounds));
    }
    captions
}

/// Stateful placement for one rendered graph, with shared route and previous-label obstacles.
pub struct EdgeLabelPlacer<'a> {
    ir: &'a MermaidDiagramIr,
    layout: &'a DiagramLayout,
    padding: f32,
    routes: Vec<(usize, EdgeLabelObstacle)>,
    captions: Vec<LayoutRect>,
    metrics: fm_core::FontMetrics,
    plates: Vec<LayoutRect>,
    containers: Arc<Vec<Vec<usize>>>,
    stroke_widths: Arc<Vec<f32>>,
}

impl<'a> EdgeLabelPlacer<'a> {
    /// Prepare obstacles once. Call [`Self::place`] in the renderer's label paint order.
    #[must_use]
    pub fn new(ir: &'a MermaidDiagramIr, layout: &'a DiagramLayout, padding: f32) -> Self {
        Self::with_font_metrics(
            ir,
            layout,
            padding,
            &fm_core::FontMetrics::default_metrics(),
        )
    }

    /// Use the surface's font metrics for subgraph captions as well as the measured edge plates.
    /// A cluster's interior is usable routing space; only its painted caption is an obstacle.
    #[must_use]
    pub fn with_font_metrics(
        ir: &'a MermaidDiagramIr,
        layout: &'a DiagramLayout,
        padding: f32,
        metrics: &fm_core::FontMetrics,
    ) -> Self {
        Self {
            ir,
            layout,
            padding,
            routes: graph_edge_label_route_obstacles(ir, layout, metrics),
            captions: graph_cluster_caption_bounds(ir, &layout.clusters, metrics),
            metrics: metrics.clone(),
            plates: Vec::new(),
            containers: Arc::new(crate::composite_containers(ir, ir.nodes.len())),
            stroke_widths: Arc::new(
                ir.edges
                    .iter()
                    .enumerate()
                    .map(|(index, edge)| {
                        let default = if matches!(
                            edge.arrow,
                            ArrowType::ThickArrow
                                | ArrowType::DoubleThickArrow
                                | ArrowType::ThickLine
                        ) {
                            2.5
                        } else {
                            1.5
                        };
                        edge_label_style(ir, index)
                            .get("stroke-width")
                            .and_then(|width| width.trim_end_matches("px").parse::<f32>().ok())
                            .filter(|width| width.is_finite() && *width > 0.0)
                            .unwrap_or(default)
                    })
                    .collect(),
            ),
        }
    }

    /// Measure one disconnected component without rescanning the rest of the diagram for every
    /// label. Its layout retains the original node/edge indexes, so semantic container and style
    /// lookups can be shared unchanged. Routes and previous plates stay local to this component.
    pub(crate) fn for_component<'b>(&'b self, layout: &'b DiagramLayout) -> EdgeLabelPlacer<'b> {
        EdgeLabelPlacer {
            ir: self.ir,
            layout,
            padding: self.padding,
            routes: graph_edge_label_route_obstacles(self.ir, layout, &self.metrics),
            captions: graph_cluster_caption_bounds(self.ir, &layout.clusters, &self.metrics),
            metrics: self.metrics.clone(),
            plates: Vec::new(),
            containers: Arc::clone(&self.containers),
            stroke_widths: Arc::clone(&self.stroke_widths),
        }
    }

    /// Find a clear center for a measured backing plate and reserve it for subsequent labels.
    /// The returned plate can extend outside the original layout; include it in render bounds.
    pub fn place(&mut self, path: &LayoutEdgePath, width: f32, height: f32) -> LayoutPoint {
        let route = self.prepare(path);
        self.place_prepared(&route, width, height)
    }

    /// Everything about placing a label on `path` that depends on neither the plate size nor
    /// the plates already placed: the painted route and the obstacles other connectors form
    /// around it. A caller placing several plate sizes on one layout can prepare it once.
    fn prepare(&self, path: &LayoutEdgePath) -> PreparedRoute {
        let rendered = rendered_edge_route(self.ir, path);
        let path = &rendered;
        let mut foreign_routes = Vec::new();
        let mut shared_corridors = Vec::new();
        for &(edge_index, obstacle) in &self.routes {
            match obstacle {
                EdgeLabelObstacle::Bounds(_) => foreign_routes.push(obstacle),
                EdgeLabelObstacle::Segment(from, to) if edge_index != path.edge_index => {
                    let tolerance = (self.stroke_widths.get(edge_index).copied().unwrap_or(1.5)
                        + self
                            .stroke_widths
                            .get(path.edge_index)
                            .copied()
                            .unwrap_or(1.5))
                        / 2.0;
                    if append_foreign_route_obstacles_with_tolerance(
                        path,
                        from,
                        to,
                        tolerance,
                        &mut foreign_routes,
                    ) {
                        shared_corridors.push((from, to, tolerance));
                    }
                }
                EdgeLabelObstacle::Segment(_, _) => {}
            }
        }
        foreign_routes.extend(self.captions.iter().copied().map(EdgeLabelObstacle::Bounds));
        // A composite state is also a routing node, but its interior holds its own transitions.
        // Keep unrelated containers as obstacles while allowing a label inside its parent state.
        let mut ignored_nodes = Vec::new();
        if !self.containers.is_empty()
            && let Some(edge) = self.ir.edges.get(path.edge_index)
        {
            for endpoint in [edge.from, edge.to] {
                if let Some(node) = crate::endpoint_node_index(self.ir, endpoint)
                    && let Some(parents) = self.containers.get(node)
                {
                    ignored_nodes.extend_from_slice(parents);
                }
            }
            ignored_nodes.sort_unstable();
            ignored_nodes.dedup();
        }
        PreparedRoute {
            rendered,
            foreign_routes,
            shared_corridors,
            ignored_nodes,
        }
    }

    /// [`Self::place`] for a route from [`Self::prepare`] on this placer's layout.
    fn place_prepared(&mut self, route: &PreparedRoute, width: f32, height: f32) -> LayoutPoint {
        let PreparedRoute {
            rendered: path,
            foreign_routes,
            shared_corridors,
            ignored_nodes,
        } = route;
        let mut obstacles: Vec<_> = self
            .layout
            .nodes
            .iter()
            .filter(|node| !ignored_nodes.contains(&node.node_index))
            .map(|node| EdgeLabelObstacle::Bounds(node.bounds))
            .chain(
                self.layout
                    .extensions
                    .state_notes
                    .iter()
                    .map(|note| EdgeLabelObstacle::Bounds(note.bounds)),
            )
            .chain(self.plates.iter().copied().map(EdgeLabelObstacle::Bounds))
            .chain(foreign_routes.iter().copied())
            .collect();
        let anchor = edge_label_position(path);
        // A label on a shared trunk can describe several branches equally well. Prefer a
        // clear part belonging only to this connector, including a plate touching its side.
        // Fully coincident routes have no such slot; skip the additional interval searches.
        let distinct_center = if !shared_corridors.is_empty()
            && route_may_have_distinct_span(path, shared_corridors)
        {
            let distinct_anchor = distinct_branch_anchor(path, anchor, shared_corridors);
            let ordinary_obstacles = obstacles.len();
            obstacles.extend(
                shared_corridors
                    .iter()
                    .map(|&(from, to, _)| EdgeLabelObstacle::Segment(from, to)),
            );
            let center =
                closest_clear_route_position(path, distinct_anchor, width, height, &obstacles)
                    .or_else(|| {
                        closest_clear_touching_route_position(
                            path,
                            distinct_anchor,
                            width,
                            height,
                            &obstacles,
                            self.layout.bounds,
                        )
                    });
            obstacles.truncate(ordinary_obstacles);
            center
        } else {
            None
        };
        // Short branches and coincident parallel routes still need their complete captions.
        // Retain the existing shared-corridor fallback when no distinct plate can fit.
        let center = distinct_center
            .or_else(|| closest_clear_route_position(path, anchor, width, height, &obstacles))
            .or_else(|| {
                closest_clear_touching_route_position(
                    path,
                    anchor,
                    width,
                    height,
                    &obstacles,
                    self.layout.bounds,
                )
            });
        let center = match center {
            Some(center) => center,
            None => closest_clear_route_neighborhood(
                path,
                width,
                height,
                self.layout,
                self.padding,
                &self.plates,
                foreign_routes,
                ignored_nodes,
                obstacles,
            ),
        };
        self.plates.push(LayoutRect {
            x: center.x - width / 2.0,
            y: center.y - height / 2.0,
            width,
            height,
        });
        center
    }

    /// Forget every reserved plate, as if this placer had just been built for its layout.
    fn clear_plates(&mut self) {
        self.plates.clear();
    }

    /// Replace the latest reservation after a raster surface snaps it to its actual cells.
    /// Pass `None` when the finite viewport cannot paint this label.
    pub fn update_last_placement(&mut self, bounds: Option<LayoutRect>) {
        if let Some(last) = self.plates.last_mut() {
            if let Some(bounds) = bounds {
                *last = bounds;
            } else {
                self.plates.pop();
            }
        }
    }

    /// Original layout plus every measured label plate, for camera fitting and export clipping.
    #[must_use]
    pub fn bounds(&self) -> LayoutRect {
        self.plates
            .iter()
            .fold(self.layout.bounds, |bounds, plate| {
                let x = bounds.x.min(plate.x);
                let y = bounds.y.min(plate.y);
                LayoutRect {
                    x,
                    y,
                    width: (bounds.x + bounds.width).max(plate.x + plate.width) - x,
                    height: (bounds.y + bounds.height).max(plate.y + plate.height) - y,
                }
            })
    }
}

/// The plate-independent part of one label placement; see [`EdgeLabelPlacer::prepare`].
struct PreparedRoute {
    /// The painted connector the plate attaches to.
    rendered: LayoutEdgePath,
    /// Other connectors' visible spans, marker envelopes and cluster captions.
    foreign_routes: Vec<EdgeLabelObstacle>,
    /// Other connectors sharing part of this one's corridor, with their stroke tolerance.
    shared_corridors: Vec<(LayoutPoint, LayoutPoint, f32)>,
    /// Containers of the endpoints, whose interiors this label may use.
    ignored_nodes: Vec<usize>,
}

/// Routing waypoints are not the painted connector: a smoothed bend can depart from its
/// diagonal chord by several pixels. Attachment, collision avoidance, and spacing refinement
/// must all consume the same bounded curve geometry used by the graphical renderers.
#[must_use]
pub fn rendered_edge_route(ir: &MermaidDiagramIr, path: &LayoutEdgePath) -> LayoutEdgePath {
    let mut rendered = path.clone();
    rendered.points.clear();
    let mut current = None;
    let _ =
        crate::edge_paths::emit_diagram_edge_path(ir, path.edge_index, &path.points, |command| {
            crate::edge_paths::flatten_connector_command(command, &mut current, &mut |from, to| {
                if rendered.points.last().copied() != Some(from) {
                    rendered.points.push(from);
                }
                if from != to {
                    rendered.points.push(to);
                }
            });
        });
    rendered
}

/// Retain foreign branches beyond a shared trunk. Exempting an entire segment merely because
/// part of it is shared allows a plate to erase a different edge beyond the branching point.
pub fn append_foreign_route_obstacles(
    path: &LayoutEdgePath,
    from: LayoutPoint,
    to: LayoutPoint,
    obstacles: &mut Vec<EdgeLabelObstacle>,
) {
    append_foreign_route_obstacles_with_tolerance(path, from, to, 0.0, obstacles);
}

fn append_foreign_route_obstacles_with_tolerance(
    path: &LayoutEdgePath,
    from: LayoutPoint,
    to: LayoutPoint,
    tolerance: f32,
    obstacles: &mut Vec<EdgeLabelObstacle>,
) -> bool {
    let corridor = RouteCorridor::new(from, to, tolerance);
    let (dx, dy, length_squared) = (corridor.dx, corridor.dy, corridor.length_squared);
    if length_squared <= f32::EPSILON {
        return false;
    }
    let mut shared = Vec::new();
    for pair in path.points.windows(2) {
        if corridor.shares(pair[0], pair[1]) {
            let a = corridor.along(pair[0]) / length_squared;
            let b = corridor.along(pair[1]) / length_squared;
            shared.push((a.min(b).max(0.0), a.max(b).min(1.0)));
        }
    }
    let has_shared_corridor = !shared.is_empty();
    shared.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let point = |t| LayoutPoint {
        x: dx.mul_add(t, from.x),
        y: dy.mul_add(t, from.y),
    };
    let mut cursor = 0.0_f32;
    for (start, end) in shared {
        if start > cursor {
            obstacles.push(EdgeLabelObstacle::Segment(point(cursor), point(start)));
        }
        cursor = cursor.max(end);
    }
    if cursor < 1.0 {
        obstacles.push(EdgeLabelObstacle::Segment(point(cursor), to));
    }
    has_shared_corridor
}

/// Cheaply rule out routes whose every span is completely covered by another connector.
/// Several shorter corridors may also cover a span; the exact interval search handles that
/// less common case. This avoids repeating those searches for fully coincident parallel edges.
fn route_may_have_distinct_span(
    path: &LayoutEdgePath,
    shared_corridors: &[(LayoutPoint, LayoutPoint, f32)],
) -> bool {
    path.points.windows(2).any(|pair| {
        let (from, to) = (pair[0], pair[1]);
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        let length_squared = dx * dx + dy * dy;
        length_squared > f32::EPSILON
            && !shared_corridors.iter().any(|&(a, b, tolerance)| {
                if !edge_label_routes_share_corridor(from, to, a, b, tolerance) {
                    return false;
                }
                let start = (a.x - from.x) * dx + (a.y - from.y) * dy;
                let end = (b.x - from.x) * dx + (b.y - from.y) * dy;
                start.min(end) <= 0.0 && start.max(end) >= length_squared
            })
    })
}

/// A split's target and a join's source identify the individual branch. Favor that end
/// before a clear stretch of the trunk can consume a neighboring branch's caption space.
fn distinct_branch_anchor(
    path: &LayoutEdgePath,
    midpoint: LayoutPoint,
    shared_corridors: &[(LayoutPoint, LayoutPoint, f32)],
) -> LayoutPoint {
    let (Some(&start), Some(&end)) = (path.points.first(), path.points.last()) else {
        return midpoint;
    };
    let is_shared = |point: LayoutPoint| {
        shared_corridors.iter().any(|&(from, to, tolerance)| {
            let (dx, dy) = (to.x - from.x, to.y - from.y);
            let length_squared = dx * dx + dy * dy;
            let along = (point.x - from.x) * dx + (point.y - from.y) * dy;
            let cross = (point.x - from.x) * dy - (point.y - from.y) * dx;
            length_squared > f32::EPSILON
                && along >= 0.0
                && along <= length_squared
                && cross * cross <= tolerance * tolerance * length_squared
        })
    };
    match (is_shared(start), is_shared(end)) {
        (true, false) => end,
        (false, true) => start,
        _ => midpoint,
    }
}

/// Parameter interval in which a moving plate intersects one obstacle. A segment's
/// Minkowski sum with the plate has three separating axes, including its normal;
/// a bounding box alone incorrectly blocks empty corners beside diagonal routes.
fn forbidden_route_interval(
    from: LayoutPoint,
    to: LayoutPoint,
    obstacle: EdgeLabelObstacle,
    width: f32,
    height: f32,
) -> EdgeLabelInterval {
    let (half_width, half_height) = (width / 2.0 + 2.0, height / 2.0 + 2.0);
    let (a, b, cx, cy) = match obstacle {
        EdgeLabelObstacle::Bounds(bounds) => (
            LayoutPoint {
                x: bounds.x,
                y: bounds.y,
            },
            LayoutPoint {
                x: bounds.x + bounds.width,
                y: bounds.y + bounds.height,
            },
            half_width,
            half_height,
        ),
        EdgeLabelObstacle::Segment(a, b) => (a, b, half_width + 3.0, half_height + 3.0),
    };
    let mut interval = (0.0_f32, 1.0_f32);
    let mut clip = |origin: f32, delta: f32, lo: f32, hi: f32| {
        if delta.abs() <= f32::EPSILON {
            return lo < origin && origin < hi;
        }
        let first = (lo - origin) / delta;
        let second = (hi - origin) / delta;
        interval.0 = interval.0.max(first.min(second));
        interval.1 = interval.1.min(first.max(second));
        interval.0 < interval.1
    };
    if !clip(from.x, to.x - from.x, a.x.min(b.x) - cx, a.x.max(b.x) + cx)
        || !clip(from.y, to.y - from.y, a.y.min(b.y) - cy, a.y.max(b.y) + cy)
    {
        return None;
    }
    if matches!(obstacle, EdgeLabelObstacle::Segment(_, _)) {
        let normal = (a.y - b.y, b.x - a.x);
        let base = normal.0 * a.x + normal.1 * a.y;
        let radius = normal.0.abs() * cx + normal.1.abs() * cy;
        if !clip(
            normal.0 * from.x + normal.1 * from.y,
            normal.0 * (to.x - from.x) + normal.1 * (to.y - from.y),
            base - radius,
            base + radius,
        ) {
            return None;
        }
    }
    Some(interval)
}

fn closest_clear_route_position(
    path: &LayoutEdgePath,
    anchor: LayoutPoint,
    width: f32,
    height: f32,
    obstacles: &[EdgeLabelObstacle],
) -> Option<LayoutPoint> {
    closest_clear_route_position_with_offset(
        path,
        anchor,
        width,
        height,
        obstacles,
        LayoutPoint { x: 0.0, y: 0.0 },
    )
}

/// Search the complete route for a clear plate whose side or corner touches its connector. A
/// narrow corridor may have no room for a centered plate while still having a readable
/// slot beside it; checking only route vertices and midpoints misses these intervals.
fn closest_clear_touching_route_position(
    path: &LayoutEdgePath,
    anchor: LayoutPoint,
    width: f32,
    height: f32,
    obstacles: &[EdgeLabelObstacle],
    bounds: LayoutRect,
) -> Option<LayoutPoint> {
    let reach = LayoutPoint {
        x: width.abs() / 2.0,
        y: height.abs() / 2.0,
    };
    let near = route_band_obstacles(
        path,
        width,
        height,
        obstacles,
        LayoutPoint {
            x: -reach.x,
            y: -reach.y,
        },
        reach,
    );
    let mut best = None;
    let mut best_score = (f32::INFINITY, f32::INFINITY, f32::INFINITY);
    for offsets in [
        [
            (width / 2.0, 0.0),
            (-width / 2.0, 0.0),
            (0.0, height / 2.0),
            (0.0, -height / 2.0),
        ],
        [
            (width / 2.0, height / 2.0),
            (width / 2.0, -height / 2.0),
            (-width / 2.0, height / 2.0),
            (-width / 2.0, -height / 2.0),
        ],
    ] {
        for (x, y) in offsets {
            // Keep obstacles and shared-corridor exemptions from the original route.
            // Only the candidate plate center is translated.
            let Some(center) = closest_clear_route_position_in_band(
                path,
                anchor,
                width,
                height,
                &near,
                LayoutPoint { x, y },
            ) else {
                continue;
            };
            let plate = LayoutRect {
                x: center.x - width / 2.0,
                y: center.y - height / 2.0,
                width,
                height,
            };
            let area = ((bounds.x + bounds.width).max(plate.x + width) - bounds.x.min(plate.x))
                * ((bounds.y + bounds.height).max(plate.y + height) - bounds.y.min(plate.y));
            let score = (
                edge_label_route_distance_squared(path, plate),
                area,
                (center.x - anchor.x).powi(2) + (center.y - anchor.y).powi(2),
            );
            if score < best_score {
                best = Some(center);
                best_score = score;
            }
        }
        // Preserve clear side-attached placements. Corners recover otherwise missing slots
        // at short bends without moving captions that already fit beside their connector.
        if best.is_some() {
            break;
        }
    }
    best
}

/// Clearance-expanded obstacle extents. A touching search evaluates four side offsets and,
/// if all four fail, four corners. Rounded addition is monotone, so the route's extreme
/// coordinates translated by the extreme offsets enclose every translated segment.
#[derive(Clone, Copy)]
struct RouteBandObstacle {
    obstacle: EdgeLabelObstacle,
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
}

fn route_band_obstacles(
    path: &LayoutEdgePath,
    width: f32,
    height: f32,
    obstacles: &[EdgeLabelObstacle],
    min_offset: LayoutPoint,
    max_offset: LayoutPoint,
) -> Vec<RouteBandObstacle> {
    let (mut left, mut right, mut top, mut bottom) = (
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
    );
    for p in &path.points {
        left = left.min(p.x + min_offset.x);
        right = right.max(p.x + max_offset.x);
        top = top.min(p.y + min_offset.y);
        bottom = bottom.max(p.y + max_offset.y);
    }
    let (cx, cy) = (width / 2.0 + 5.0, height / 2.0 + 5.0);
    obstacles
        .iter()
        .filter_map(|&obstacle| {
            let (x0, x1, y0, y1) = match obstacle {
                EdgeLabelObstacle::Bounds(r) => (r.x, r.x + r.width, r.y, r.y + r.height),
                EdgeLabelObstacle::Segment(a, b) => {
                    (a.x.min(b.x), a.x.max(b.x), a.y.min(b.y), a.y.max(b.y))
                }
            };
            let band = RouteBandObstacle {
                obstacle,
                left: x0 - cx,
                right: x1 + cx,
                top: y0 - cy,
                bottom: y1 + cy,
            };
            (band.left <= right && band.right >= left && band.top <= bottom && band.bottom >= top)
                .then_some(band)
        })
        .collect()
}

fn closest_clear_route_position_with_offset(
    path: &LayoutEdgePath,
    anchor: LayoutPoint,
    width: f32,
    height: f32,
    obstacles: &[EdgeLabelObstacle],
    offset: LayoutPoint,
) -> Option<LayoutPoint> {
    let near = route_band_obstacles(path, width, height, obstacles, offset, offset);
    closest_clear_route_position_in_band(path, anchor, width, height, &near, offset)
}

fn closest_clear_route_position_in_band(
    path: &LayoutEdgePath,
    anchor: LayoutPoint,
    width: f32,
    height: f32,
    near: &[RouteBandObstacle],
    offset: LayoutPoint,
) -> Option<LayoutPoint> {
    // Order segments best-first by a lower bound on the squared distance from `anchor` to the
    // segment's AABB (see the proof in this file's fix note); degenerate segments are dropped.
    let mut segments: Vec<(usize, LayoutPoint, LayoutPoint, f32, f32, f32, f32)> = Vec::new();
    for (index, pair) in path.points.windows(2).enumerate() {
        let from = LayoutPoint {
            x: pair[0].x + offset.x,
            y: pair[0].y + offset.y,
        };
        let to = LayoutPoint {
            x: pair[1].x + offset.x,
            y: pair[1].y + offset.y,
        };
        let (dx, dy) = (to.x - from.x, to.y - from.y);
        let length_squared = dx * dx + dy * dy;
        if length_squared <= f32::EPSILON {
            continue;
        }
        let clamped_x = anchor.x.clamp(from.x.min(to.x), from.x.max(to.x));
        let clamped_y = anchor.y.clamp(from.y.min(to.y), from.y.max(to.y));
        let lower_bound = (anchor.x - clamped_x).powi(2) + (anchor.y - clamped_y).powi(2);
        segments.push((index, from, to, dx, dy, length_squared, lower_bound));
    }
    segments.sort_unstable_by(|a, b| a.6.total_cmp(&b.6).then(a.0.cmp(&b.0)));

    let mut best = None;
    // Key = (distance, original segment index, in-segment interval order): its lexicographic minimum
    // is exactly the linear scan's route-order-first pick under `distance < best_distance`.
    let mut best_key = (f32::INFINITY, usize::MAX, u32::MAX);
    'segments: for &(index, from, to, dx, dy, length_squared, lower_bound) in &segments {
        if lower_bound > best_key.0 {
            break;
        }
        let preferred = (((anchor.x - from.x) * dx + (anchor.y - from.y) * dy) / length_squared)
            .clamp(0.0, 1.0);
        // Level 2 cheap reject before the ~30ns forbidden_route_interval.
        let (seg_x_lo, seg_x_hi) = (from.x.min(to.x), from.x.max(to.x));
        let (seg_y_lo, seg_y_hi) = (from.y.min(to.y), from.y.max(to.y));
        // Advance a fraction of a pixel past an exclusion boundary so f32 rounding cannot
        // turn a tangency into an overlap when a renderer reconstructs the plate.
        let epsilon = 0.01 / length_squared.sqrt();
        let mut intervals: Vec<(f32, f32)> = Vec::new();
        for band in near {
            if band.left > seg_x_hi
                || band.right < seg_x_lo
                || band.top > seg_y_hi
                || band.bottom < seg_y_lo
            {
                continue;
            }
            if let Some(interval) = forbidden_route_interval(from, to, band.obstacle, width, height)
            {
                // This obstacle alone leaves neither endpoint nor an interior gap.
                // Use the sweep's arithmetic: on long segments hi + epsilon can
                // round back to 1.0, leaving the endpoint eligible.
                if interval.0 - epsilon < 0.0 && interval.1 + epsilon > 1.0 {
                    continue 'segments;
                }
                intervals.push(interval);
            }
        }
        intervals.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let mut cursor = 0.0_f32;
        let mut gap_order = 0u32;
        let mut consider = |lo: f32, hi: f32, order: u32| {
            if lo > hi {
                return;
            }
            let t = preferred.clamp(lo, hi);
            let candidate = LayoutPoint {
                x: dx.mul_add(t, from.x),
                y: dy.mul_add(t, from.y),
            };
            let distance = (candidate.x - anchor.x).powi(2) + (candidate.y - anchor.y).powi(2);
            let key = (distance, index, order);
            if key < best_key {
                best_key = key;
                best = Some(candidate);
            }
        };
        for (lo, hi) in intervals {
            consider(cursor, lo - epsilon, gap_order);
            gap_order += 1;
            cursor = cursor.max(hi + epsilon);
        }
        consider(cursor, 1.0, gap_order);
    }
    best
}

/// `obstacles` is what `clear_edge_label_position_ignoring_nodes` scans for these arguments:
/// the nodes other than `ignored_nodes`, the state notes, `plates`, then `routes`.
#[allow(clippy::too_many_arguments)]
fn closest_clear_route_neighborhood(
    path: &LayoutEdgePath,
    width: f32,
    height: f32,
    layout: &DiagramLayout,
    padding: f32,
    plates: &[LayoutRect],
    routes: &[EdgeLabelObstacle],
    ignored_nodes: &[usize],
    obstacles: Vec<EdgeLabelObstacle>,
) -> LayoutPoint {
    let anchor = edge_label_position(path);
    let mut best = anchor;
    let mut best_score = (f32::INFINITY, f32::INFINITY, f32::INFINITY);
    let queries: Vec<LayoutPoint> = std::iter::once(anchor)
        .chain(path.points.iter().copied())
        .chain(path.points.windows(2).map(|p| LayoutPoint {
            x: f32::midpoint(p[0].x, p[1].x),
            y: f32::midpoint(p[0].y, p[1].y),
        }))
        .flat_map(|origin| {
            [
                (0.0, 0.0),
                (width / 2.0, 0.0),
                (-width / 2.0, 0.0),
                (0.0, height / 2.0),
                (0.0, -height / 2.0),
            ]
            .map(|(dx, dy)| LayoutPoint {
                x: origin.x + dx,
                y: origin.y + dy,
            })
        })
        .collect();
    // Every query shares one plate and one obstacle set: index the obstacles once.
    let mut index = (!clear_position_index_disabled())
        .then(|| {
            let frame = ClearPlateFrame::new(layout.bounds, padding, width, height);
            let projected: Vec<_> = queries.iter().map(|&query| frame.project(query)).collect();
            ClearPositionIndex::new(frame, obstacles, &projected)
        })
        .flatten();
    for query in queries {
        let center = index.as_mut().map_or_else(
            || {
                clear_edge_label_position_ignoring_nodes(
                    query,
                    width,
                    height,
                    layout,
                    padding,
                    plates,
                    routes,
                    ignored_nodes,
                )
            },
            |index| index.clear_position(query),
        );
        let plate = LayoutRect {
            x: center.x - width / 2.0,
            y: center.y - height / 2.0,
            width,
            height,
        };
        let area = ((layout.bounds.x + layout.bounds.width).max(plate.x + width)
            - layout.bounds.x.min(plate.x))
            * ((layout.bounds.y + layout.bounds.height).max(plate.y + height)
                - layout.bounds.y.min(plate.y));
        let anchor_distance = (center.x - anchor.x).powi(2) + (center.y - anchor.y).powi(2);
        // Attachment distance cannot beat zero. When the remaining tie-breakers cannot
        // improve the incumbent either, measuring this plate against every bend is redundant.
        if best_score.0 == 0.0 && (area, anchor_distance) >= (best_score.1, best_score.2) {
            continue;
        }
        let score = (
            edge_label_route_distance_squared(path, plate),
            area,
            anchor_distance,
        );
        if score < best_score {
            best = center;
            best_score = score;
        }
    }
    best
}

/// Squared distance from the painted plate to its own connector, zero when they touch.
#[must_use]
pub fn edge_label_route_distance_squared(path: &LayoutEdgePath, plate: LayoutRect) -> f32 {
    let point_distance = |point: LayoutPoint| {
        let dx = (plate.x - point.x)
            .max(0.0)
            .max(point.x - plate.x - plate.width);
        let dy = (plate.y - point.y)
            .max(0.0)
            .max(point.y - plate.y - plate.height);
        dx * dx + dy * dy
    };
    let mut nearest = f32::INFINITY;
    for pair in path.points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        // Cancel the collision helper's two-pixel clearance when measuring actual ink.
        if forbidden_route_interval(a, b, EdgeLabelObstacle::Bounds(plate), -4.0, -4.0).is_some() {
            return 0.0;
        }
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let length_squared = dx * dx + dy * dy;
        let mut distance = point_distance(a).min(point_distance(b));
        if length_squared > f32::EPSILON {
            for (x, y) in [
                (plate.x, plate.y),
                (plate.x + plate.width, plate.y),
                (plate.x, plate.y + plate.height),
                (plate.x + plate.width, plate.y + plate.height),
            ] {
                let t = (((x - a.x) * dx + (y - a.y) * dy) / length_squared).clamp(0.0, 1.0);
                distance = distance
                    .min((dx.mul_add(t, a.x) - x).powi(2) + (dy.mul_add(t, a.y) - y).powi(2));
            }
        }
        nearest = nearest.min(distance);
        // A boundary touch can measure zero even when the open intersection test fails.
        if nearest == 0.0 {
            break;
        }
    }
    nearest
}

/// Geometry that must remain visible around a graph edge label.
#[derive(Clone, Copy, Debug)]
pub enum EdgeLabelObstacle {
    /// A node, note, marker envelope, or already placed label.
    Bounds(LayoutRect),
    /// A visible connector segment, including its stroke clearance.
    Segment(LayoutPoint, LayoutPoint),
}

type EdgeLabelInterval = Option<(f32, f32)>;

/// Whether straight route segments overlap along the same line.
/// Branches sharing part of a trunk should not displace a label from its own centerline.
#[must_use]
pub fn edge_label_routes_share_line(
    a: LayoutPoint,
    b: LayoutPoint,
    from: LayoutPoint,
    to: LayoutPoint,
) -> bool {
    edge_label_routes_share_corridor(a, b, from, to, 0.0)
}

fn edge_label_routes_share_corridor(
    a: LayoutPoint,
    b: LayoutPoint,
    from: LayoutPoint,
    to: LayoutPoint,
    tolerance: f32,
) -> bool {
    RouteCorridor::new(a, b, tolerance).shares(from, to)
}

/// The segment `a`-`b` with the stroke tolerance of `edge_label_routes_share_corridor`.
/// Label placement tests each foreign route segment against every segment of the labelled
/// path, thousands of times per label, so the values that depend on `a`-`b` alone are
/// computed once per segment. The methods are inlined at build time: a browser engine
/// inlines a wasm call only while the caller has inlining budget left, and
/// `EdgeLabelPlacer::prepare`, which runs this loop, has too little for it.
#[derive(Clone, Copy)]
struct RouteCorridor {
    a: LayoutPoint,
    dx: f32,
    dy: f32,
    length_squared: f32,
    cross_tolerance: f32,
}

impl RouteCorridor {
    #[inline(always)]
    fn new(a: LayoutPoint, b: LayoutPoint, tolerance: f32) -> Self {
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let length_squared = dx * dx + dy * dy;
        Self {
            a,
            dx,
            dy,
            length_squared,
            cross_tolerance: tolerance * length_squared.sqrt(),
        }
    }

    /// The projection of `point` onto the segment, scaled by its squared length.
    #[inline(always)]
    fn along(self, point: LayoutPoint) -> f32 {
        (point.x - self.a.x) * self.dx + (point.y - self.a.y) * self.dy
    }

    #[inline(always)]
    fn shares(self, from: LayoutPoint, to: LayoutPoint) -> bool {
        let cross =
            |point: LayoutPoint| (point.x - self.a.x) * self.dy - (point.y - self.a.y) * self.dx;
        let (along_from, along_to) = (self.along(from), self.along(to));
        // Unequal node widths can put opposing parallel trunks less than a stroke apart.
        // Their painted ink already shares a corridor: treating one as a foreign crossing
        // ejects every label from the other. Exempt only the longitudinal overlap, and only
        // when BOTH ends remain inside the two strokes' combined half-widths.
        self.length_squared > f32::EPSILON
            && cross(from).abs() <= self.cross_tolerance
            && cross(to).abs() <= self.cross_tolerance
            && along_from.min(along_to) < self.length_squared
            && along_from.max(along_to) > 0.0
    }
}

/// Clip to the cross-axis slab before projecting the forbidden interval. A diagonal route's
/// whole bounding box would displace labels from empty space far away from the actual line.
fn edge_label_segment_interval(
    from: (f32, f32),
    to: (f32, f32),
    cross_position: f32,
    cross_clearance: f32,
    along_clearance: f32,
) -> EdgeLabelInterval {
    let delta = to.1 - from.1;
    let (lo, hi) = if delta.abs() <= f32::EPSILON {
        if from.1 <= cross_position - cross_clearance || from.1 >= cross_position + cross_clearance
        {
            return None;
        }
        (0.0, 1.0)
    } else {
        let a = (cross_position - cross_clearance - from.1) / delta;
        let b = (cross_position + cross_clearance - from.1) / delta;
        let (lo, hi) = (a.min(b).max(0.0), a.max(b).min(1.0));
        if lo > hi {
            return None;
        }
        (lo, hi)
    };
    let a = from.0 + (to.0 - from.0) * lo;
    let b = from.0 + (to.0 - from.0) * hi;
    Some((a.min(b) - along_clearance, a.max(b) + along_clearance))
}

impl EdgeLabelObstacle {
    fn exclusion_intervals(
        self,
        anchor: LayoutPoint,
        clearance_x: f32,
        clearance_y: f32,
    ) -> (EdgeLabelInterval, EdgeLabelInterval) {
        (
            self.x_exclusion(anchor.y, clearance_x, clearance_y),
            self.y_exclusion(anchor.x, clearance_x, clearance_y),
        )
    }

    /// The x interval a plate centred at height `y` must avoid. It depends on `y` alone.
    fn x_exclusion(self, y: f32, clearance_x: f32, clearance_y: f32) -> EdgeLabelInterval {
        count_obstacle_evaluation();
        match self {
            Self::Bounds(bounds) => {
                let band = (
                    bounds.y - clearance_y,
                    bounds.y + bounds.height + clearance_y,
                );
                (band.0 < y && y < band.1).then_some((
                    bounds.x - clearance_x,
                    bounds.x + bounds.width + clearance_x,
                ))
            }
            // Includes the stroke and the rounded elbow's <=1.5px route departure.
            Self::Segment(from, to) => edge_label_segment_interval(
                (from.x, from.y),
                (to.x, to.y),
                y,
                clearance_y + 3.0,
                clearance_x + 3.0,
            ),
        }
    }

    /// The y interval a plate centred at `x` must avoid. It depends on `x` alone.
    fn y_exclusion(self, x: f32, clearance_x: f32, clearance_y: f32) -> EdgeLabelInterval {
        count_obstacle_evaluation();
        match self {
            Self::Bounds(bounds) => {
                let band = (
                    bounds.x - clearance_x,
                    bounds.x + bounds.width + clearance_x,
                );
                (band.0 < x && x < band.1).then_some((
                    bounds.y - clearance_y,
                    bounds.y + bounds.height + clearance_y,
                ))
            }
            Self::Segment(from, to) => edge_label_segment_interval(
                (from.y, from.x),
                (to.y, to.x),
                x,
                clearance_x + 3.0,
                clearance_y + 3.0,
            ),
        }
    }
}

/// Where a cardinality label goes for the edge end at `end`, whose path continues towards `next`.
///
/// The label is stepped along the path past the end marker and kept on the path's side of the node
/// border. A fixed offset from the endpoint put it INSIDE the node whenever the edge left to the left
/// or upwards, and cardinality is drawn before the nodes, so the node box covered it.
#[must_use]
pub fn class_cardinality_anchor(
    end: &LayoutPoint,
    next: &LayoutPoint,
    font_size: f32,
) -> (f32, f32, &'static str) {
    const ALONG: f32 = 14.0;
    const ASIDE: f32 = 6.0;
    let (dx, dy) = (next.x - end.x, next.y - end.y);
    let length = dx.hypot(dy);
    if length <= f32::EPSILON {
        return (end.x + ASIDE, end.y - ASIDE, "start");
    }
    let (ux, uy) = (dx / length, dy / length);
    let (x, y) = (end.x + ux * ALONG, end.y + uy * ALONG);
    if ux.abs() >= uy.abs() {
        // Horizontal: above the line, extending away from the node.
        (x, y - ASIDE, if ux < 0.0 { "end" } else { "start" })
    } else if uy > 0.0 {
        // Leaving downwards: the baseline sits a full line below the border.
        (x + ASIDE, y + font_size * 0.5, "start")
    } else {
        (x + ASIDE, y, "start")
    }
}

/// Reserve the two painted footprints separately. SVG uses an alphabetic baseline and a
/// directional text anchor. Canvas centres text at a font-scaled inset along the edge.
fn class_cardinality_footprints(
    text: &str,
    end: LayoutPoint,
    next: LayoutPoint,
    metrics: &fm_core::FontMetrics,
) -> [LayoutRect; 2] {
    let base_size = metrics.font_size();
    // These are single text runs on both surfaces, including whitespace in the label.
    let base_width = metrics.estimate_width(text) * 1.15;
    let svg_size = base_size * 0.7;
    let svg_width = base_width * 0.7;
    let (x, y, anchor) = class_cardinality_anchor(&end, &next, svg_size);
    let svg = LayoutRect {
        x: (if anchor == "end" { x - svg_width } else { x }) - 2.0,
        y: y - svg_size - 2.0,
        width: svg_width + 4.0,
        height: svg_size * 1.3 + 4.0,
    };

    let (dx, dy) = (next.x - end.x, next.y - end.y);
    let length = dx.hypot(dy);
    let (ux, uy) = if length > 0.0 {
        (dx / length, dy / length)
    } else {
        (0.0, 0.0)
    };
    let inset = base_size * 1.2;
    let canvas_width = base_width * 0.85 + 4.0;
    let canvas_height = base_size * 0.85 * 1.2 + 4.0;
    let canvas = LayoutRect {
        x: end.x + ux * inset - canvas_width / 2.0,
        y: end.y + uy * inset - canvas_height / 2.0,
        width: canvas_width,
        height: canvas_height,
    };
    [svg, canvas]
}

fn graph_edge_label_route_obstacles(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    metrics: &fm_core::FontMetrics,
) -> Vec<(usize, EdgeLabelObstacle)> {
    let mut obstacles = Vec::new();
    // Consume the shared marker semantics, including reversed paths, UML and co-arrows.
    // Keeping endpoint decoration in the obstacle set also protects a label's OWN arrow.
    let markers: BTreeMap<_, _> = crate::build_edge_layer(ir, layout)
        .children
        .into_iter()
        .filter_map(|item| match item {
            crate::RenderItem::Path(path) => match path.source {
                crate::RenderSource::Edge(index) => {
                    Some((index, (path.marker_start, path.marker_end)))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    for path in &layout.edges {
        let Some(edge) = ir.edges.get(path.edge_index) else {
            continue;
        };
        if path.bundled || edge.arrow == ArrowType::Invisible || path.points.len() < 2 {
            continue;
        }
        let rendered = rendered_edge_route(ir, path);
        for pair in rendered.points.windows(2) {
            if pair[0] != pair[1] {
                obstacles.push((
                    path.edge_index,
                    EdgeLabelObstacle::Segment(pair[0], pair[1]),
                ));
            }
        }
        let (start_kind, end_kind) = markers.get(&path.edge_index).copied().unwrap_or_default();
        let style = edge_label_style(ir, path.edge_index);
        let stroke_width = style
            .get("stroke-width")
            .and_then(|value| value.trim_end_matches("px").parse::<f32>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(1.5);
        if ir.diagram_type == DiagramType::Class {
            let last = path.points.len() - 1;
            // Painters use the immediately adjacent point, including a repeated endpoint.
            // Arrowheads below use the first nonzero tangent instead.
            for (text, end, next) in [
                (edge.source_cardinality(), path.points[0], path.points[1]),
                (
                    edge.target_cardinality(),
                    path.points[last],
                    path.points[last - 1],
                ),
            ] {
                if let Some(text) = text.filter(|text| !text.is_empty()) {
                    obstacles.extend(
                        class_cardinality_footprints(text, end, next, metrics)
                            .map(|bounds| (path.edge_index, EdgeLabelObstacle::Bounds(bounds))),
                    );
                }
            }
        }
        for (endpoint, neighbor, kind) in [
            (
                path.points[0],
                path.points
                    .iter()
                    .copied()
                    .find(|point| *point != path.points[0]),
                start_kind,
            ),
            (
                *path.points.last().unwrap(),
                path.points
                    .iter()
                    .rev()
                    .copied()
                    .find(|point| Some(point) != path.points.last()),
                end_kind,
            ),
        ] {
            let Some(neighbor) = neighbor else {
                continue;
            };
            let dx = neighbor.x - endpoint.x;
            let dy = neighbor.y - endpoint.y;
            let length = dx.hypot(dy);
            if length <= f32::EPSILON {
                continue;
            }
            let (dx, dy) = (dx / length, dy / length);
            let (depth, half_width) = match kind {
                MarkerKind::None => (4.0, stroke_width / 2.0),
                MarkerKind::ThickArrow => (
                    23.0_f32.max(stroke_width * 8.0),
                    10.0_f32.max(stroke_width * 4.0),
                ),
                MarkerKind::Diamond
                | MarkerKind::DiamondOpen
                | MarkerKind::TriangleOpen
                | MarkerKind::TriangleOpenStart
                | MarkerKind::Lollipop
                | MarkerKind::LollipopStart => (
                    24.0_f32.max(stroke_width * 8.0),
                    8.0_f32.max(stroke_width * 4.0),
                ),
                _ if kind.er_glyph().is_some() => (4.0, stroke_width / 2.0),
                _ => (
                    15.0_f32.max(stroke_width * 8.0),
                    7.0_f32.max(stroke_width * 4.0),
                ),
            };
            let corners = [
                (0.0, -half_width),
                (0.0, half_width),
                (depth, -half_width),
                (depth, half_width),
            ]
            .map(|(along, across)| LayoutPoint {
                x: endpoint.x + dx * along - dy * across,
                y: endpoint.y + dy * along + dx * across,
            });
            let x = corners
                .iter()
                .map(|point| point.x)
                .fold(f32::INFINITY, f32::min);
            let y = corners
                .iter()
                .map(|point| point.y)
                .fold(f32::INFINITY, f32::min);
            obstacles.push((
                path.edge_index,
                EdgeLabelObstacle::Bounds(LayoutRect {
                    x,
                    y,
                    width: corners
                        .iter()
                        .map(|point| point.x)
                        .fold(f32::NEG_INFINITY, f32::max)
                        - x,
                    height: corners
                        .iter()
                        .map(|point| point.y)
                        .fold(f32::NEG_INFINITY, f32::max)
                        - y,
                }),
            ));
        }
        let Some(notation) = edge.er_notation() else {
            continue;
        };
        let (left, right) = fm_core::parse_er_cardinality_forms(notation);
        let first = path.points[0];
        let last = path.points[path.points.len() - 1];
        for (endpoint, neighbor, kind, start) in [
            (
                first,
                path.points.iter().copied().find(|point| *point != first),
                left.map(|form| MarkerKind::er_pair(form).0),
                true,
            ),
            (
                last,
                path.points
                    .iter()
                    .copied()
                    .rev()
                    .find(|point| *point != last),
                right.map(|form| MarkerKind::er_pair(form).1),
                false,
            ),
        ] {
            let (Some(neighbor), Some(glyph)) = (neighbor, kind.and_then(|kind| kind.er_glyph()))
            else {
                continue;
            };
            let direction = if start {
                (neighbor.x - endpoint.x, neighbor.y - endpoint.y)
            } else {
                (endpoint.x - neighbor.x, endpoint.y - neighbor.y)
            };
            let length = direction.0.hypot(direction.1);
            if !length.is_finite() || length <= f32::EPSILON {
                continue;
            }
            let (dx, dy) = (direction.0 / length, direction.1 / length);
            let mut lo = f32::INFINITY;
            let mut hi = f32::NEG_INFINITY;
            for x in &glyph.bars {
                lo = lo.min(*x);
                hi = hi.max(*x);
            }
            if glyph.foot {
                lo = lo.min(-ErMarkerGlyph::FOOT_HALF_LENGTH);
                hi = hi.max(ErMarkerGlyph::FOOT_HALF_LENGTH);
            }
            if let Some(x) = glyph.bubble {
                lo = lo.min(x - ErMarkerGlyph::BUBBLE_RADIUS);
                hi = hi.max(x + ErMarkerGlyph::BUBBLE_RADIUS);
            }
            let half_height = if glyph.foot || !glyph.bars.is_empty() {
                ErMarkerGlyph::BAR_HALF_HEIGHT
            } else {
                ErMarkerGlyph::BUBBLE_RADIUS
            };
            let mut bounds = LayoutRect {
                x: f32::INFINITY,
                y: f32::INFINITY,
                width: 0.0,
                height: 0.0,
            };
            let (mut right, mut bottom) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
            for (x, y) in [
                (lo, -half_height),
                (lo, half_height),
                (hi, -half_height),
                (hi, half_height),
            ] {
                let (x, y) = (endpoint.x + dx * x - dy * y, endpoint.y + dy * x + dx * y);
                bounds.x = bounds.x.min(x);
                bounds.y = bounds.y.min(y);
                right = right.max(x);
                bottom = bottom.max(y);
            }
            bounds.width = right - bounds.x;
            bounds.height = bottom - bounds.y;
            obstacles.push((path.edge_index, EdgeLabelObstacle::Bounds(bounds)));
        }
    }
    obstacles
}

/// Merge connected projections so a label cannot oscillate between adjacent obstacles.
fn edge_label_exclusion_interval(mut intervals: Vec<(f32, f32)>, position: f32) -> (f32, f32) {
    intervals.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut merged: Option<(f32, f32)> = None;
    for (start, end) in intervals {
        if let Some((left, right)) = merged {
            if start < right {
                merged = Some((left, right.max(end)));
                continue;
            }
            if left < position && position < right {
                return (left, right);
            }
        }
        merged = Some((start, end));
    }
    merged
        .filter(|(left, right)| *left < position && position < *right)
        .unwrap_or((position, position))
}

/// Keep a measured plate clear of nodes, state notes, earlier plates, and foreign routes.
/// Prefer the nearest clear axis-aligned candidate within the frame, or a clear outside
/// candidate when necessary. The renderer must include the resulting plate in its bounds.
#[must_use]
pub fn clear_edge_label_position(
    anchor: LayoutPoint,
    width: f32,
    height: f32,
    layout: &DiagramLayout,
    padding: f32,
    placed_labels: &[LayoutRect],
    foreign_routes: &[EdgeLabelObstacle],
) -> LayoutPoint {
    clear_edge_label_position_ignoring_nodes(
        anchor,
        width,
        height,
        layout,
        padding,
        placed_labels,
        foreign_routes,
        &[],
    )
}

#[allow(clippy::too_many_arguments)]
fn clear_edge_label_position_ignoring_nodes(
    anchor: LayoutPoint,
    width: f32,
    height: f32,
    layout: &DiagramLayout,
    padding: f32,
    placed_labels: &[LayoutRect],
    foreign_routes: &[EdgeLabelObstacle],
    ignored_nodes: &[usize],
) -> LayoutPoint {
    let frame = ClearPlateFrame::new(layout.bounds, padding, width, height);
    let projected = frame.project(anchor);
    let obstacles = || {
        layout
            .nodes
            .iter()
            .filter(|node| !ignored_nodes.contains(&node.node_index))
            .map(|node| EdgeLabelObstacle::Bounds(node.bounds))
            .chain(
                layout
                    .extensions
                    .state_notes
                    .iter()
                    .map(|note| EdgeLabelObstacle::Bounds(note.bounds)),
            )
            .chain(placed_labels.iter().copied().map(EdgeLabelObstacle::Bounds))
            .chain(foreign_routes.iter().copied())
    };
    if !obstacles().any(|obstacle| frame.blocks(obstacle, projected)) {
        return projected;
    }
    let mut x_intervals = Vec::new();
    let mut y_intervals = Vec::new();
    for obstacle in obstacles() {
        let (x, y) = obstacle.exclusion_intervals(projected, frame.clearance_x, frame.clearance_y);
        x_intervals.extend(x);
        y_intervals.extend(y);
    }
    frame.nearest_clear_candidate(
        anchor,
        projected,
        edge_label_exclusion_interval(x_intervals, projected.x),
        edge_label_exclusion_interval(y_intervals, projected.y),
    )
}

/// The plate-size constants of one clear-position query: the frame a plate centre may occupy
/// and the clearance every obstacle projects around it. A neighborhood search asks many
/// queries for one plate, so they are computed once.
#[derive(Clone, Copy)]
struct ClearPlateFrame {
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    clearance_x: f32,
    clearance_y: f32,
}

impl ClearPlateFrame {
    fn new(bounds: LayoutRect, padding: f32, width: f32, height: f32) -> Self {
        let half_width = width / 2.0;
        let half_height = height / 2.0;
        Self {
            min_x: bounds.x - padding + half_width + 2.0,
            max_x: bounds.x + bounds.width + padding - half_width - 2.0,
            min_y: bounds.y - padding + half_height + 2.0,
            max_y: bounds.y + bounds.height + padding - half_height - 2.0,
            clearance_x: half_width + 2.0,
            clearance_y: half_height + 2.0,
        }
    }

    /// The query anchor moved inside the frame, or to its middle when the plate is wider.
    fn project(self, anchor: LayoutPoint) -> LayoutPoint {
        let project = |value: f32, low: f32, high: f32| {
            if low <= high {
                value.clamp(low, high)
            } else {
                (low + high) / 2.0
            }
        };
        LayoutPoint {
            x: project(anchor.x, self.min_x, self.max_x),
            y: project(anchor.y, self.min_y, self.max_y),
        }
    }

    /// Whether `obstacle` covers a plate centred on the projected anchor.
    fn blocks(self, obstacle: EdgeLabelObstacle, projected: LayoutPoint) -> bool {
        let (x, y) = obstacle.exclusion_intervals(projected, self.clearance_x, self.clearance_y);
        x.is_some_and(|(lo, hi)| lo < projected.x && projected.x < hi)
            && y.is_some_and(|(lo, hi)| lo < projected.y && projected.y < hi)
    }

    /// Prefer the nearest clear axis-aligned candidate within the frame, or the nearest one
    /// outside it when none fits: the ends of the merged exclusions around the projected anchor
    /// along x (`left`, `right`) and along y (`top`, `bottom`). Distances are measured from the
    /// unprojected `anchor`.
    fn nearest_clear_candidate(
        self,
        anchor: LayoutPoint,
        projected: LayoutPoint,
        (left, right): (f32, f32),
        (top, bottom): (f32, f32),
    ) -> LayoutPoint {
        let mut closest_inside = None;
        let mut inside_distance = f32::INFINITY;
        let mut closest = projected;
        let mut distance = f32::INFINITY;
        for (x, y) in [
            (projected.x, bottom),
            (projected.x, top),
            (right, projected.y),
            (left, projected.y),
        ] {
            let candidate_distance = (x - anchor.x).abs() + (y - anchor.y).abs();
            if candidate_distance < distance {
                closest = LayoutPoint { x, y };
                distance = candidate_distance;
            }
            if x >= self.min_x
                && x <= self.max_x
                && y >= self.min_y
                && y <= self.max_y
                && candidate_distance < inside_distance
            {
                closest_inside = Some(LayoutPoint { x, y });
                inside_distance = candidate_distance;
            }
        }
        closest_inside.unwrap_or(closest)
    }
}

// Test-only hooks: force the linear clear-position scan, so a test can prove the index changes
// no answer, and count obstacle evaluations, so a test can bound the work. Outside tests they
// compile to a constant `false` and an empty call.
#[cfg(test)]
thread_local! {
    static LINEAR_CLEAR_POSITION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static OBSTACLE_EVALUATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn clear_position_index_disabled() -> bool {
    LINEAR_CLEAR_POSITION.with(std::cell::Cell::get)
}

#[cfg(not(test))]
const fn clear_position_index_disabled() -> bool {
    false
}

#[cfg(test)]
fn count_obstacle_evaluation() {
    OBSTACLE_EVALUATIONS.with(|count| count.set(count.get() + 1));
}

#[cfg(not(test))]
const fn count_obstacle_evaluation() {}

/// Obstacle candidates for the clear-position queries of one neighborhood search.
///
/// `clear_edge_label_position_ignoring_nodes` evaluates every obstacle for every query. The
/// fallback search asks it about ten times per route point for one plate against one fixed
/// obstacle set, so a congested diagram did O(queries x obstacles) interval work per label:
/// 967 million interval evaluations, about 87% of a 7.4 s native render, for one 36-node
/// flowchart.
///
/// An obstacle's x interval depends only on the query's `y`, and its y interval only on the
/// query's `x`. So a query needs the obstacles whose x interval exists at its `y` (its row)
/// and, when it is blocked, those whose y interval exists at its `x` (its column). Each
/// obstacle is filed under the query buckets its stab range overlaps, a query evaluates only
/// its own buckets, and a row or column is merged once per distinct coordinate, since the
/// five plate offsets around each route point share coordinates. The answer is unchanged:
/// - every obstacle with a `Some` interval is in the bucket (`stab_ranges` is a superset and
///   bucketing is monotone), and is evaluated exactly once there;
/// - a bucket's other obstacles yield `None`, which the linear scan drops as well;
/// - a blocking obstacle has an x interval containing the query's `x`, so it is in the row,
///   and its y interval is evaluated exactly as the linear scan does;
/// - the intervals are sorted before they are merged, and two intervals that compare equal
///   under `total_cmp` are bitwise identical, so evaluation order cannot change the merge;
/// - a cached row or column is keyed by the coordinate's bits, so it is the same value.
struct ClearPositionIndex {
    frame: ClearPlateFrame,
    obstacles: Vec<EdgeLabelObstacle>,
    rows: StabBuckets,
    columns: StabBuckets,
    // Shared sort workspace. Cached rows/columns retain only their merged components.
    interval_keys: Vec<u64>,
    /// By the bits of a query `y`.
    row_cache: BTreeMap<u32, ClearRow>,
    /// By the bits of a query `x`: the merged components of the y intervals there.
    column_cache: BTreeMap<u32, Vec<(f32, f32)>>,
}

/// The obstacles whose x interval exists at one query `y`, with that interval, and the
/// merged components of those intervals.
struct ClearRow {
    intervals: Vec<(usize, (f32, f32))>,
    // Clear queries return their projection and never need a sorted row.
    components: Option<Vec<(f32, f32)>>,
}

impl ClearPositionIndex {
    /// Queries per bucket that keep the build cheaper than the scans it replaces.
    const QUERIES_PER_BUCKET: usize = 4;
    const MAX_BUCKETS: usize = 64;

    /// `None` when any coordinate is not finite or not below 1e30, or a negative plate size
    /// makes a clearance negative: the stab ranges need arithmetic that cannot overflow and
    /// segment reaches that are not inverted, so those searches keep the linear scan.
    fn new(
        frame: ClearPlateFrame,
        obstacles: Vec<EdgeLabelObstacle>,
        queries: &[LayoutPoint],
    ) -> Option<Self> {
        // `max` skips NaN, so check every input explicitly rather than only the maximum.
        let mut finite = [frame.min_x, frame.max_x, frame.min_y, frame.max_y]
            .into_iter()
            .all(f32::is_finite);
        let mut magnitude = frame.clearance_x.abs().max(frame.clearance_y.abs()) + 3.0;
        let mut include = |value: f32| {
            magnitude = magnitude.max(value.abs());
            finite &= value.is_finite();
        };
        include(frame.clearance_x);
        include(frame.clearance_y);
        for query in queries {
            include(query.x);
            include(query.y);
        }
        for obstacle in &obstacles {
            let corners = match *obstacle {
                EdgeLabelObstacle::Bounds(rect) => [rect.x, rect.y, rect.width, rect.height],
                EdgeLabelObstacle::Segment(a, b) => [a.x, a.y, b.x, b.y],
            };
            corners.into_iter().for_each(&mut include);
        }
        let finite = finite && magnitude < 1.0e30;
        if !finite || frame.clearance_x < 0.0 || frame.clearance_y < 0.0 || queries.is_empty() {
            return None;
        }
        // Hundreds of times the rounding error of the interval arithmetic; see `stab_ranges`.
        let margin = 1.0e-3 * (1.0 + magnitude);
        let ranges: Vec<_> = obstacles
            .iter()
            .map(|&obstacle| stab_ranges(obstacle, frame, margin))
            .collect();
        let buckets = (queries.len() / Self::QUERIES_PER_BUCKET).clamp(1, Self::MAX_BUCKETS);
        Some(Self {
            frame,
            rows: StabBuckets::new(queries, &ranges, false, buckets),
            columns: StabBuckets::new(queries, &ranges, true, buckets),
            obstacles,
            interval_keys: Vec::new(),
            row_cache: BTreeMap::new(),
            column_cache: BTreeMap::new(),
        })
    }

    /// `clear_edge_label_position_ignoring_nodes` for a query whose projection was indexed.
    fn clear_position(&mut self, anchor: LayoutPoint) -> LayoutPoint {
        let Self {
            frame,
            obstacles,
            rows,
            columns,
            interval_keys,
            row_cache,
            column_cache,
        } = self;
        let (clearance_x, clearance_y) = (frame.clearance_x, frame.clearance_y);
        let projected = frame.project(anchor);
        let row = row_cache.entry(projected.y.to_bits()).or_insert_with(|| {
            let intervals: Vec<_> = rows
                .candidates(projected.y)
                .iter()
                .filter_map(|&index| {
                    obstacles[index]
                        .x_exclusion(projected.y, clearance_x, clearance_y)
                        .map(|interval| (index, interval))
                })
                .collect();
            ClearRow {
                intervals,
                components: None,
            }
        });
        let blocked = row.intervals.iter().any(|&(index, (left, right))| {
            left < projected.x
                && projected.x < right
                && obstacles[index]
                    .y_exclusion(projected.x, clearance_x, clearance_y)
                    .is_some_and(|(top, bottom)| top < projected.y && projected.y < bottom)
        });
        if !blocked {
            return projected;
        }
        let components = row.components.get_or_insert_with(|| {
            interval_keys.clear();
            interval_keys.extend(
                row.intervals
                    .iter()
                    .map(|&(_, pair)| interval_sort_key(pair)),
            );
            merged_components(interval_keys)
        });
        let horizontal = component_containing(components, projected.x);
        let vertical = column_cache
            .entry(projected.x.to_bits())
            .or_insert_with(|| {
                interval_keys.clear();
                interval_keys.extend(columns.candidates(projected.x).iter().filter_map(|&index| {
                    obstacles[index]
                        .y_exclusion(projected.x, clearance_x, clearance_y)
                        .map(interval_sort_key)
                }));
                merged_components(interval_keys)
            });
        let vertical = component_containing(vertical, projected.y);
        frame.nearest_clear_candidate(anchor, projected, horizontal, vertical)
    }
}

/// One integer comparison orders both endpoints exactly as two lexicographic `total_cmp`s.
fn interval_sort_key((start, end): (f32, f32)) -> u64 {
    fn ordered(value: f32) -> u32 {
        let bits = value.to_bits();
        if value.is_sign_negative() {
            !bits
        } else {
            bits ^ (1 << 31)
        }
    }
    (u64::from(ordered(start)) << 32) | u64::from(ordered(end))
}

fn interval_from_sort_key(key: u64) -> (f32, f32) {
    fn original(bits: u32) -> f32 {
        f32::from_bits(if bits >> 31 == 0 {
            !bits
        } else {
            bits ^ (1 << 31)
        })
    }
    (original((key >> 32) as u32), original(key as u32))
}

/// The connected unions `edge_label_exclusion_interval` forms, in the same order. Decode
/// before merging: -0.0 and +0.0 sort distinctly but must still touch without overlapping.
fn merged_components(keys: &mut [u64]) -> Vec<(f32, f32)> {
    keys.sort_unstable();
    let mut components: Vec<(f32, f32)> = Vec::new();
    for (start, end) in keys.iter().copied().map(interval_from_sort_key) {
        match components.last_mut() {
            Some((_, right)) if start < *right => *right = right.max(end),
            _ => components.push((start, end)),
        }
    }
    components
}

/// `edge_label_exclusion_interval` over precomputed components. That function closes the
/// components in order and returns the first one strictly containing `position`, or the
/// empty interval at `position` when none does.
fn component_containing(components: &[(f32, f32)], position: f32) -> (f32, f32) {
    components
        .iter()
        .copied()
        .find(|&(left, right)| left < position && position < right)
        .unwrap_or((position, position))
}

/// One obstacle's row range and column range, as [`stab_ranges`] returns them.
type StabRanges = ((f32, f32), (f32, f32));

/// Closed ranges of query `y` (row) and query `x` (column) outside which
/// `exclusion_intervals` returns `None` for the x and y interval respectively.
///
/// A rectangle's interval exists only strictly inside its clearance band, and the band ends
/// below are computed exactly as `exclusion_intervals` computes them, so `margin` only widens
/// them. A segment's interval exists only where the query's clearance slab meets the
/// segment's extent on that axis. `edge_label_segment_interval` decides that with a handful
/// of roundings, together under 20 ulps of the largest magnitude `m` involved (about
/// `1.2e-6 * m`). `margin` is `1e-3 * (1 + m)`, so for a query beyond the widened range both
/// slab parameters land clearly on the same side outside `[0, 1]` (by a relative 5e-4, far
/// above one ulp of 1.0) and the interval is `None`. Coordinates stay below 1e30, so nothing
/// overflows.
fn stab_ranges(obstacle: EdgeLabelObstacle, frame: ClearPlateFrame, margin: f32) -> StabRanges {
    let (clearance_x, clearance_y) = (frame.clearance_x, frame.clearance_y);
    match obstacle {
        EdgeLabelObstacle::Bounds(bounds) => (
            (
                bounds.y - clearance_y - margin,
                bounds.y + bounds.height + clearance_y + margin,
            ),
            (
                bounds.x - clearance_x - margin,
                bounds.x + bounds.width + clearance_x + margin,
            ),
        ),
        EdgeLabelObstacle::Segment(from, to) => {
            let (reach_x, reach_y) = (clearance_x + 3.0, clearance_y + 3.0);
            (
                (
                    from.y.min(to.y) - reach_y - margin,
                    from.y.max(to.y) + reach_y + margin,
                ),
                (
                    from.x.min(to.x) - reach_x - margin,
                    from.x.max(to.x) + reach_x + margin,
                ),
            )
        }
    }
}

/// Uniform buckets over the span of the query coordinates; each lists the obstacles whose
/// stab range overlaps it.
struct StabBuckets {
    origin: f32,
    step: f32,
    buckets: Vec<Vec<usize>>,
}

impl StabBuckets {
    /// Buckets over the queries' `y` and the row ranges from [`stab_ranges`], or over their `x`
    /// and the column ranges when `columns` is set. One function serves both axes, so the
    /// wasm build carries one copy.
    fn new(queries: &[LayoutPoint], ranges: &[StabRanges], columns: bool, count: usize) -> Self {
        let coordinate = |query: &LayoutPoint| if columns { query.x } else { query.y };
        let low = queries.iter().map(coordinate).fold(f32::INFINITY, f32::min);
        let high = queries
            .iter()
            .map(coordinate)
            .fold(f32::NEG_INFINITY, f32::max);
        let step = (high - low) / count as f32;
        let count = if step.is_normal() { count } else { 1 };
        let mut index = Self {
            origin: low,
            step,
            buckets: vec![Vec::new(); count],
        };
        for (obstacle, &(row, column)) in ranges.iter().enumerate() {
            let (start, end) = if columns { column } else { row };
            // No query can stab a range that misses the queries' whole span. An inverted range
            // comes from a rectangle with a negative extent, whose clearance band is empty.
            if start > high || end < low || start > end {
                continue;
            }
            let first = index.bucket(start.max(low));
            let last = index.bucket(end.min(high));
            for bucket in &mut index.buckets[first..=last] {
                bucket.push(obstacle);
            }
        }
        index
    }

    /// Monotone in `value`: rounded subtraction, division by a positive step, the saturating
    /// float-to-int cast and the final `min` all preserve order. A range `start <= q <= end`
    /// therefore always files its obstacle under the bucket of every query `q` it contains.
    fn bucket(&self, value: f32) -> usize {
        if self.buckets.len() == 1 {
            return 0;
        }
        (((value - self.origin) / self.step) as usize).min(self.buckets.len() - 1)
    }

    fn candidates(&self, value: f32) -> &[usize] {
        &self.buckets[self.bucket(value)]
    }
}

pub(crate) fn can_refine_graph_label_spacing(ir: &MermaidDiagramIr) -> bool {
    let label_count = (0..ir.edges.len())
        .filter(|&index| ir.graph_edge_caption(index).is_some())
        .count();
    uses_graph_edge_labels(ir.diagram_type)
        && ir.nodes.len() <= 64
        && ir.edges.len() <= 128
        && (2..=32).contains(&label_count)
        && ir.constraints.is_empty()
        && ir.graph.nodes.iter().all(|node| node.subgraphs.is_empty())
}

/// Evaluate the final routes with the graphical surfaces' measured plate footprints. The
/// bounded layout refinement uses this same placer; it does not invent a second collision rule.
/// Decide, from a partial quality score, whether a refine candidate is already rejected. The scan
/// accumulates (detached, worst_gap, area) monotonically: detached only increments, worst_gap is a
/// running max, area is a running max that starts at the layout-bounds area. So the partial score is
/// <= the final score field by field and lexicographically. refine_graph_label_spacing keeps a
/// candidate only if `final.0 < initial.0 && final.2 <= initial.2 * 1.8 && final < best`; each test
/// is monotone in a field, so once it fails for the partial score it fails for the final one, and
/// the candidate can be abandoned without changing which candidate wins. Comparisons decide only on
/// a definite (non-NaN) answer: worst_gap is always finite (a NaN gap never passes `gap > 2.25`);
/// area can start NaN, and a NaN never triggers an early reject -- such a candidate is scored in full
/// and rejected by the normal keep test instead.
/// (detached, worst_gap, area) -- a refine candidate's quality score.
pub(crate) type QualityScore = (usize, f32, f32);

fn candidate_is_rejected(partial: QualityScore, initial: QualityScore, best: QualityScore) -> bool {
    if partial.0 >= initial.0 {
        return true;
    }
    if partial.2 > initial.2 * 1.8 {
        return true;
    }
    partial.0 > best.0
        || (partial.0 == best.0 && partial.1 > best.1)
        || (partial.0 == best.0 && partial.1 == best.1 && partial.2 >= best.2)
}

pub(crate) fn graph_label_attachment_quality(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    base_metrics: &fm_core::FontMetrics,
) -> (usize, f32, f32) {
    // No cutoff: the scan always runs to completion, so this is the original behaviour unchanged.
    graph_label_attachment_quality_impl(ir, layout, base_metrics, None)
        .expect("a scan with no cutoff always produces a score")
}

/// Like [`graph_label_attachment_quality`] but abandons a refine candidate (returns None) as soon as
/// [`candidate_is_rejected`] proves its partial score cannot be kept. Rejected candidates never touch
/// `best`/`best_quality`, so the chosen candidate and every output byte match the full scan.
pub(crate) fn graph_label_attachment_quality_bounded(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    base_metrics: &fm_core::FontMetrics,
    initial: QualityScore,
    best: QualityScore,
) -> Option<QualityScore> {
    graph_label_attachment_quality_impl(ir, layout, base_metrics, Some((initial, best)))
}

fn graph_label_attachment_quality_impl(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    base_metrics: &fm_core::FontMetrics,
    cutoff: Option<(QualityScore, QualityScore)>,
) -> Option<QualityScore> {
    let mut detached = 0;
    let mut worst_gap = 0.0_f32;
    let mut area = layout.bounds.width * layout.bounds.height;
    // The layout alone can exceed the candidate's area budget. Check before preparing
    // the route geometry and painted obstacle envelopes for all six font variants.
    if let Some((initial, best)) = cutoff
        && candidate_is_rejected((detached, worst_gap, area), initial, best)
    {
        return None;
    }
    // Every face scores the same layout, so the placer's obstacles and each connector's
    // prepared route are built once and shared; each face starts from no reserved plates.
    let mut placer = EdgeLabelPlacer::with_font_metrics(ir, layout, 20.0, base_metrics);
    let mut routes: Vec<Option<PreparedRoute>> = Vec::new();
    routes.resize_with(layout.edges.len(), || None);
    // Canvas measures its installed face, which can have wider narrow letters than the
    // proportional estimate. Score fixed-advance faces as well: a smaller plate does not
    // necessarily reuse the same free interval after earlier labels have been placed.
    for (allowance, minimum_line_height, preset, overhang_em) in [
        (1.125, 0.0, base_metrics.config().preset, 0.0),
        (1.15, 0.0, base_metrics.config().preset, 0.0),
        (
            1.15,
            base_metrics.font_size() * 1.2,
            base_metrics.config().preset,
            0.0,
        ),
        (
            0.95,
            base_metrics.font_size() * 1.2,
            fm_core::FontPreset::Monospace,
            0.0,
        ),
        (
            1.0,
            base_metrics.font_size() * 1.2,
            fm_core::FontPreset::Monospace,
            0.0,
        ),
        // GPU glyph atlas cells extend beyond the proportional advance at either end.
        (
            1.0,
            base_metrics.font_size() * 1.2,
            base_metrics.config().preset,
            1.0,
        ),
    ] {
        placer.clear_plates();
        for (path, route) in layout.edges.iter().zip(&mut routes) {
            let Some(edge) = ir.edges.get(path.edge_index) else {
                continue;
            };
            if path.bundled || path.points.len() < 2 || edge.arrow == ArrowType::Invisible {
                continue;
            }
            let Some(caption) = ir.graph_edge_caption(path.edge_index) else {
                continue;
            };
            // Monotone cutoff: drop this candidate before any more placement work once its partial
            // score (which only grows) already fails the keep test (see candidate_is_rejected).
            if let Some((initial, best)) = cutoff
                && candidate_is_rejected((detached, worst_gap, area), initial, best)
            {
                return None;
            }
            let style = edge_label_style(ir, path.edge_index);
            let surface_metrics = fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                preset,
                line_height: 1.2,
                ..base_metrics.config().clone()
            });
            let metrics =
                edge_label_font_metrics(&style, &surface_metrics, base_metrics.font_size() * 0.85);
            let font_size = metrics.font_size();
            let advance = if overhang_em > 0.0 {
                // Match the GPU atlas, which positions separate glyph cells even when
                // native text shaping would fuse a joined emoji into one glyph.
                caption
                    .lines()
                    .map(|line| {
                        line.chars()
                            .filter(|glyph| !glyph.is_control())
                            .map(|glyph| {
                                let mut encoded = [0; 4];
                                metrics.estimate_width(glyph.encode_utf8(&mut encoded))
                            })
                            .sum::<f32>()
                    })
                    .fold(0.0_f32, f32::max)
            } else {
                caption
                    .lines()
                    .map(|line| metrics.estimate_width(line))
                    .fold(0.0_f32, f32::max)
            };
            let width = advance * allowance + font_size * overhang_em + 8.0;
            let height =
                caption.line_count() as f32 * (font_size * 1.2).max(minimum_line_height) + 4.0;
            let route = route.get_or_insert_with(|| placer.prepare(path));
            let center = placer.place_prepared(route, width, height);
            let gap = edge_label_route_distance_squared(
                &route.rendered,
                LayoutRect {
                    x: center.x - width / 2.0,
                    y: center.y - height / 2.0,
                    width,
                    height,
                },
            );
            if gap > 2.25 {
                detached += 1;
                worst_gap = worst_gap.max(gap);
            }
        }
        let bounds = placer.bounds();
        area = area.max(bounds.width * bounds.height);
        if let Some((initial, best)) = cutoff
            && candidate_is_rejected((detached, worst_gap, area), initial, best)
        {
            return None;
        }
    }
    Some((detached, worst_gap, area))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LayoutNodeBox;
    use fm_core::{DiagramType, Span};

    fn frame() -> DiagramLayout {
        DiagramLayout {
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
            stats: Default::default(),
            extensions: Default::default(),
            dirty_regions: Vec::new(),
        }
    }

    #[test]
    fn connected_obstacle_projections_are_merged_before_placement() {
        assert_eq!(
            edge_label_exclusion_interval(vec![(40.0, 60.0), (10.0, 30.0), (20.0, 50.0)], 25.0),
            (10.0, 60.0)
        );
    }

    #[test]
    fn sequential_labels_reserve_their_measured_plates() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let layout = frame();
        let path = LayoutEdgePath {
            edge_index: 0,
            span: Span::default(),
            points: [
                LayoutPoint { x: 0.0, y: 50.0 },
                LayoutPoint { x: 100.0, y: 50.0 },
            ]
            .into_iter()
            .collect(),
            reversed: false,
            is_self_loop: false,
            parallel_offset: 0.0,
            bundle_count: 1,
            bundled: false,
        };
        let mut placer = EdgeLabelPlacer::new(&ir, &layout, 0.0);
        let first = placer.place(&path, 40.0, 20.0);
        let second = placer.place(&path, 40.0, 20.0);
        assert_eq!(first, LayoutPoint { x: 50.0, y: 50.0 });
        assert!(
            (first.x - second.x).abs() >= 42.0 || (first.y - second.y).abs() >= 22.0,
            "measured backing plates must retain a visible gap"
        );
        let mut repeat = EdgeLabelPlacer::new(&ir, &layout, 0.0);
        assert_eq!(repeat.place(&path, 40.0, 20.0), first);
        assert_eq!(repeat.place(&path, 40.0, 20.0), second);
    }

    fn route(points: &[(f32, f32)]) -> LayoutEdgePath {
        LayoutEdgePath {
            edge_index: 0,
            span: Span::default(),
            points: points.iter().map(|&(x, y)| LayoutPoint { x, y }).collect(),
            reversed: false,
            is_self_loop: false,
            parallel_offset: 0.0,
            bundle_count: 1,
            bundled: false,
        }
    }

    #[test]
    fn fully_blocked_segment_preserves_the_sweeps_rounded_endpoint() {
        let anchor = LayoutPoint { x: 0.0, y: 0.0 };
        let obstacles = [EdgeLabelObstacle::Bounds(LayoutRect {
            x: -10.0,
            y: -10.0,
            width: 1_050_000.0,
            height: 30.0,
        })];
        let short = route(&[(0.0, 0.0), (128.0, 0.0)]);
        assert!(closest_clear_route_position(&short, anchor, 2.0, 2.0, &obstacles).is_none());
        let long = route(&[(0.0, 0.0), (1_048_576.0, 0.0)]);
        assert_eq!(
            closest_clear_route_position(&long, anchor, 2.0, 2.0, &obstacles),
            Some(LayoutPoint {
                x: 1_048_576.0,
                y: 0.0
            })
        );
    }

    #[test]
    fn continuous_side_contact_finds_a_slot_between_route_vertices() {
        let path = route(&[(0.0, 50.0), (400.0, 50.0)]);
        let anchor = LayoutPoint { x: 200.0, y: 50.0 };
        let node = LayoutRect {
            x: 120.0,
            y: 10.0,
            width: 190.0,
            height: 35.0,
        };
        let obstacles = [
            EdgeLabelObstacle::Segment(
                LayoutPoint { x: 0.0, y: 60.0 },
                LayoutPoint { x: 400.0, y: 60.0 },
            ),
            EdgeLabelObstacle::Bounds(node),
        ];
        let bounds = LayoutRect {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 100.0,
        };
        assert!(closest_clear_route_position(&path, anchor, 80.0, 20.0, &obstacles).is_none());
        let center =
            closest_clear_touching_route_position(&path, anchor, 80.0, 20.0, &obstacles, bounds)
                .expect("a free interval beside the route must be used before detaching the label");
        assert!(center.x > 70.0 && center.x < 80.0);
        assert_eq!(center.y, 40.0);
        let plate = LayoutRect {
            x: center.x - 40.0,
            y: center.y - 10.0,
            width: 80.0,
            height: 20.0,
        };
        assert!(!overlap(plate, node));
        assert!(plate.y + plate.height < 60.0);
        assert!(edge_label_route_distance_squared(&path, plate) < 0.0001);
        assert_eq!(
            Some(center),
            closest_clear_touching_route_position(&path, anchor, 80.0, 20.0, &obstacles, bounds,)
        );
    }

    #[test]
    fn shared_touching_band_includes_obstacles_outside_the_centered_band() {
        let path = route(&[(30.0, 50.0), (130.0, 50.0)]);
        let anchor = LayoutPoint { x: 80.0, y: 50.0 };
        let obstacles = [EdgeLabelObstacle::Bounds(LayoutRect {
            x: 75.0,
            y: 66.0,
            width: 10.0,
            height: 8.0,
        })];
        let shared = route_band_obstacles(
            &path,
            40.0,
            20.0,
            &obstacles,
            LayoutPoint { x: -20.0, y: -10.0 },
            LayoutPoint { x: 20.0, y: 10.0 },
        );
        for x in [-20.0, 0.0, 20.0] {
            for y in [-10.0, 0.0, 10.0] {
                let offset = LayoutPoint { x, y };
                let result = closest_clear_route_position_in_band(
                    &path, anchor, 40.0, 20.0, &shared, offset,
                );
                assert_eq!(
                    result,
                    closest_clear_route_position_with_offset(
                        &path, anchor, 40.0, 20.0, &obstacles, offset,
                    ),
                );
                if x == 0.0 && y == 10.0 {
                    assert_ne!(
                        result,
                        closest_clear_route_position_with_offset(
                            &path,
                            anchor,
                            40.0,
                            20.0,
                            &[],
                            offset,
                        ),
                        "the obstacle just outside the centered band must move this caption",
                    );
                }
            }
        }
    }

    #[test]
    fn short_connector_uses_a_clear_corner_instead_of_detaching_its_caption() {
        let path = route(&[(0.0, 0.0), (10.0, 0.0)]);
        let anchor = LayoutPoint { x: 5.0, y: 0.0 };
        let left = LayoutRect {
            x: -100.0,
            y: -100.0,
            width: 98.0,
            height: 200.0,
        };
        let bottom = LayoutRect {
            x: -100.0,
            y: 2.0,
            width: 300.0,
            height: 100.0,
        };
        let obstacles = [
            EdgeLabelObstacle::Bounds(left),
            EdgeLabelObstacle::Bounds(bottom),
        ];
        let bounds = LayoutRect {
            x: -100.0,
            y: -100.0,
            width: 300.0,
            height: 202.0,
        };
        assert!(closest_clear_route_position(&path, anchor, 80.0, 20.0, &obstacles).is_none());
        for (x, y) in [(40.0, 0.0), (-40.0, 0.0), (0.0, 10.0), (0.0, -10.0)] {
            assert!(
                closest_clear_route_position_with_offset(
                    &path,
                    anchor,
                    80.0,
                    20.0,
                    &obstacles,
                    LayoutPoint { x, y },
                )
                .is_none(),
                "side-midpoint contact cannot fit in this corner"
            );
        }
        let center =
            closest_clear_touching_route_position(&path, anchor, 80.0, 20.0, &obstacles, bounds)
                .expect("a corner-attached caption fits without adding whitespace");
        let plate = LayoutRect {
            x: center.x - 40.0,
            y: center.y - 10.0,
            width: 80.0,
            height: 20.0,
        };
        assert!(!overlap(plate, left) && !overlap(plate, bottom));
        assert!(plate.x >= 0.0 && plate.y + plate.height <= 0.0);
        assert!(edge_label_route_distance_squared(&path, plate) < 0.0001);
        assert_eq!(
            Some(center),
            closest_clear_touching_route_position(&path, anchor, 80.0, 20.0, &obstacles, bounds,)
        );
    }

    #[test]
    fn route_distance_keeps_the_closest_segment_and_boundary_contacts() {
        let plate = LayoutRect {
            x: 10.0,
            y: 10.0,
            width: 10.0,
            height: 10.0,
        };
        assert_eq!(
            edge_label_route_distance_squared(&route(&[]), plate),
            f32::INFINITY
        );
        // The nearest point is on the last segment, followed by a reversed traversal.
        let points = [
            (0.0, 0.0),
            (0.0, 30.0),
            (30.0, 30.0),
            (30.0, 22.0),
            (15.0, 22.0),
        ];
        let reversed: Vec<_> = points.iter().copied().rev().collect();
        for path in [route(&points), route(&reversed)] {
            assert_eq!(edge_label_route_distance_squared(&path, plate), 4.0);
        }
        // The open-intersection test may reject a tangent. Its geometric distance is still zero.
        let tangent = route(&[(0.0, 10.0), (30.0, 10.0), (50.0, 50.0)]);
        assert_eq!(edge_label_route_distance_squared(&tangent, plate), 0.0);
    }

    #[test]
    fn caption_attachment_distinguishes_a_smoothed_bend_from_its_routing_chord() {
        let mut ir = fm_parser::parse("stateDiagram-v2\nA --> B: closed\n").ir;
        let path = route(&[
            (286.175, 253.0),
            (286.175, 313.0),
            (266.175, 333.0),
            (89.0, 333.0),
            (69.0, 353.0),
            (69.0, 413.0),
        ]);
        // This caption touches the diagonal routing chord, but leaves a visible gap to the
        // emitted cubic. It was accepted by the old spacing score in the cyclic-state repro.
        let plate = LayoutRect {
            x: 81.59875,
            y: 340.40125,
            width: 51.605,
            height: 22.0,
        };
        assert!(edge_label_route_distance_squared(&path, plate) < 0.0001);
        assert!(
            edge_label_route_distance_squared(&rendered_edge_route(&ir, &path), plate).sqrt() > 4.0
        );

        ir.meta.edge_routing = Some(fm_core::MermaidEdgeRoutingHint::Orthogonal);
        assert!(
            edge_label_route_distance_squared(&rendered_edge_route(&ir, &path), plate) < 0.0001
        );
    }

    #[test]
    fn shared_corridor_labels_slide_along_their_connector() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut layout = frame();
        layout.bounds.width = 400.0;
        let path = route(&[(10.0, 50.0), (390.0, 50.0)]);
        let mut placer = EdgeLabelPlacer::new(&ir, &layout, 0.0);
        let mut plates: Vec<LayoutRect> = Vec::new();
        for _ in 0..4 {
            let center = placer.place(&path, 72.0, 20.0);
            let plate = LayoutRect {
                x: center.x - 36.0,
                y: center.y - 10.0,
                width: 72.0,
                height: 20.0,
            };
            assert_eq!(center.y, 50.0, "shared labels must remain on their route");
            assert!(plates.iter().all(|previous| !overlap(*previous, plate)));
            plates.push(plate);
        }
        assert_eq!(
            placer.bounds(),
            layout.bounds,
            "available corridor must not add whitespace"
        );
    }

    #[test]
    fn branch_captions_prefer_distinct_segments_in_every_direction() {
        for direction in 0..4 {
            let orient = |point: LayoutPoint| match direction {
                0 => point,
                1 => LayoutPoint {
                    x: point.x,
                    y: -point.y,
                },
                2 => LayoutPoint {
                    x: point.y,
                    y: point.x,
                },
                _ => LayoutPoint {
                    x: -point.y,
                    y: point.x,
                },
            };
            for incoming in [false, true] {
                let mut source = String::from("flowchart TD\n");
                for index in 0..4 {
                    source.push_str(&if incoming {
                        format!("B{index} -->|Branch {index}| A\n")
                    } else {
                        format!("A -->|Branch {index}| B{index}\n")
                    });
                }
                let ir = fm_parser::parse(&source).ir;
                let mut layout = frame();
                layout.bounds = LayoutRect {
                    x: -1320.0,
                    y: -1320.0,
                    width: 2640.0,
                    height: 2640.0,
                };
                for index in 0..4 {
                    let x = index as f32 * 400.0;
                    let mut path = route(&[(600.0, 0.0), (600.0, 600.0), (x, 600.0), (x, 1000.0)]);
                    path.edge_index = index;
                    for point in &mut path.points {
                        *point = orient(*point);
                    }
                    if incoming {
                        path.points.reverse();
                    }
                    layout.edges.push(path);
                }
                let mut placer = EdgeLabelPlacer::new(&ir, &layout, 0.0);
                let mut repeat = EdgeLabelPlacer::new(&ir, &layout, 0.0);
                let mut plates = Vec::new();
                for path in &layout.edges {
                    let center = placer.place(path, 220.0, 24.0);
                    assert_eq!(center, repeat.place(path, 220.0, 24.0));
                    let plate = LayoutRect {
                        x: center.x - 110.0,
                        y: center.y - 12.0,
                        width: 220.0,
                        height: 24.0,
                    };
                    assert!(edge_label_route_distance_squared(path, plate) < 0.0001);
                    for other in &layout.edges {
                        if other.edge_index != path.edge_index {
                            assert!(
                                edge_label_route_distance_squared(other, plate) >= 1.0,
                                "direction={direction} incoming={incoming}: caption {} also touches branch {}: {plate:?}",
                                path.edge_index,
                                other.edge_index
                            );
                        }
                    }
                    assert!(plates.iter().all(|&previous| !overlap(previous, plate)));
                    plates.push(plate);
                }
                assert_eq!(placer.bounds(), layout.bounds);
            }
        }
    }

    #[test]
    fn distinct_branch_caption_can_touch_its_side_without_hiding_a_shared_trunk() {
        let ir = fm_parser::parse("flowchart TD\nA -->|Left| B\nA -->|Right| C").ir;
        let mut layout = frame();
        layout.bounds.width = 900.0;
        layout.bounds.height = 600.0;
        layout.edges = vec![
            route(&[(0.0, 0.0), (0.0, 200.0), (400.0, 200.0), (400.0, 500.0)]),
            route(&[(0.0, 0.0), (0.0, 200.0), (800.0, 200.0), (800.0, 500.0)]),
        ];
        layout.edges[1].edge_index = 1;
        let obstacle = LayoutRect {
            x: 405.0,
            y: 220.0,
            width: 160.0,
            height: 260.0,
        };
        layout.nodes.push(LayoutNodeBox {
            node_index: 0,
            node_id: String::from("beside-branch"),
            rank: 0,
            order: 0,
            span: Span::default(),
            bounds: obstacle,
        });
        let center = EdgeLabelPlacer::new(&ir, &layout, 0.0).place(&layout.edges[0], 160.0, 20.0);
        let plate = LayoutRect {
            x: center.x - 80.0,
            y: center.y - 10.0,
            width: 160.0,
            height: 20.0,
        };
        assert!((plate.x + plate.width - 400.0).abs() < 0.001);
        assert!(plate.y > 200.0);
        assert!(!overlap(plate, obstacle));
        assert!(edge_label_route_distance_squared(&layout.edges[0], plate) < 0.0001);
        assert!(edge_label_route_distance_squared(&layout.edges[1], plate) >= 1.0);
    }

    #[test]
    fn short_branches_and_coincident_parallel_routes_keep_clear_attached_captions() {
        let ir = fm_parser::parse(
            "flowchart LR\nA -->|First full caption| B\nA -->|Second full caption| B",
        )
        .ir;
        for short_branch in [false, true] {
            for offset in [0.0, 0.8] {
                let mut layout = frame();
                layout.bounds.width = 800.0;
                layout.bounds.height = 200.0;
                for index in 0..2 {
                    let y = 100.0 + index as f32 * offset;
                    let mut path = route(&[(20.0, y), (780.0, y)]);
                    path.edge_index = index;
                    if short_branch {
                        path.points.push(LayoutPoint {
                            x: 780.0,
                            y: y + if index == 0 { 8.0 } else { -8.0 },
                        });
                    }
                    layout.edges.push(path);
                }
                let mut placer = EdgeLabelPlacer::new(&ir, &layout, 0.0);
                let mut repeat = EdgeLabelPlacer::new(&ir, &layout, 0.0);
                let mut plates = Vec::new();
                for path in &layout.edges {
                    let center = placer.place(path, 180.0, 24.0);
                    assert_eq!(center, repeat.place(path, 180.0, 24.0));
                    assert_eq!(center.y, path.points[0].y);
                    let plate = LayoutRect {
                        x: center.x - 90.0,
                        y: center.y - 12.0,
                        width: 180.0,
                        height: 24.0,
                    };
                    assert!(edge_label_route_distance_squared(path, plate) < 0.0001);
                    assert!(plates.iter().all(|&previous| !overlap(previous, plate)));
                    plates.push(plate);
                }
                assert_eq!(placer.bounds(), layout.bounds);
            }
        }
    }

    #[test]
    fn tree_review_captions_identify_their_own_branches() {
        let source = "flowchart TD\n\
            Request[Review request]\n\
            Request -->|Identity and access verification| Access[Access]\n\
            Request -->|Inventory and capacity validation| Stock[Stock]\n\
            Request -->|Payment and fraud assessment| Payment[Payment]\n\
            Request -->|Scheduling and delivery planning| Delivery[Delivery]\n\
            Access --> User[User]\nAccess --> Role[Role]\n\
            Stock --> Item[Item]\nStock --> Capacity[Capacity]\n\
            Payment --> Funds[Funds]\nPayment --> Risk[Risk]\n\
            Delivery --> Date[Date]\nDelivery --> Address[Address]\n";
        for direction in [fm_core::GraphDirection::TB, fm_core::GraphDirection::BT] {
            for algorithm in [crate::LayoutAlgorithm::Auto, crate::LayoutAlgorithm::Tree] {
                let mut ir = fm_parser::parse(source).ir;
                ir.direction = direction;
                let layout = crate::layout_diagram_traced_with_config(
                    &ir,
                    algorithm,
                    crate::LayoutConfig::default(),
                )
                .layout;
                let scene = crate::build_render_scene(&ir, &layout);
                let plates = scene_plates(&scene);
                assert_eq!(plates.len(), 4);
                assert_eq!(scene, crate::build_render_scene(&ir, &layout));
                for (position, &(index, plate)) in plates.iter().enumerate() {
                    let path = layout
                        .edges
                        .iter()
                        .find(|path| path.edge_index == index)
                        .unwrap();
                    assert!(edge_label_route_distance_squared(path, plate) < 0.0001);
                    for other in &layout.edges {
                        if other.edge_index != index {
                            assert!(
                                edge_label_route_distance_squared(other, plate) >= 1.0,
                                "{algorithm:?} {direction:?}: caption {index} also annotates branch {}: {plate:?}",
                                other.edge_index
                            );
                        }
                    }
                    assert!(layout.nodes.iter().all(|node| !overlap(plate, node.bounds)));
                    assert!(
                        plates[position + 1..]
                            .iter()
                            .all(|(_, other)| !overlap(plate, *other))
                    );
                    let rows = scene_edge_rows(&scene, index);
                    assert_eq!(rows.len(), 1);
                    assert_eq!(
                        rows[0].text,
                        ir.graph_edge_caption(index)
                            .unwrap()
                            .lines()
                            .next()
                            .unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn labels_find_free_space_around_a_bend_and_diagonal_crossing() {
        let path = route(&[(0.0, 50.0), (100.0, 50.0), (100.0, 150.0)]);
        let obstacles = [EdgeLabelObstacle::Bounds(LayoutRect {
            x: 0.0,
            y: 30.0,
            width: 120.0,
            height: 40.0,
        })];
        let center = closest_clear_route_position(
            &path,
            LayoutPoint { x: 50.0, y: 50.0 },
            30.0,
            20.0,
            &obstacles,
        )
        .unwrap();
        assert_eq!(center.x, 100.0);
        assert!(center.y >= 82.0);
        let diagonal = [EdgeLabelObstacle::Segment(
            LayoutPoint { x: 0.0, y: 0.0 },
            LayoutPoint { x: 100.0, y: 100.0 },
        )];
        let path = route(&[(0.0, 75.0), (100.0, 75.0)]);
        let center = closest_clear_route_position(
            &path,
            LayoutPoint { x: 10.0, y: 75.0 },
            20.0,
            20.0,
            &diagonal,
        )
        .unwrap();
        assert_eq!(center, LayoutPoint { x: 10.0, y: 75.0 });
    }

    #[test]
    fn a_partial_shared_trunk_keeps_the_foreign_continuation_protected() {
        let path = route(&[(0.0, 50.0), (100.0, 50.0)]);
        let mut obstacles = Vec::new();
        append_foreign_route_obstacles(
            &path,
            LayoutPoint { x: 50.0, y: 50.0 },
            LayoutPoint { x: 150.0, y: 50.0 },
            &mut obstacles,
        );
        assert!(matches!(
            obstacles.as_slice(),
            [EdgeLabelObstacle::Segment(
                LayoutPoint { x: 100.0, y: 50.0 },
                LayoutPoint { x: 150.0, y: 50.0 }
            )]
        ));
    }

    #[test]
    fn painted_shared_corridors_respect_stroke_width_and_keep_distinct_routes() {
        let path = route(&[(0.0, 0.0), (100.0, 0.0)]);
        let mut obstacles = Vec::new();
        append_foreign_route_obstacles_with_tolerance(
            &path,
            LayoutPoint { x: 50.0, y: 0.825 },
            LayoutPoint { x: 150.0, y: 0.825 },
            1.5,
            &mut obstacles,
        );
        assert_eq!(obstacles.len(), 1);
        let EdgeLabelObstacle::Segment(from, to) = obstacles[0] else {
            panic!("expected continuation");
        };
        assert!((from.x - 100.0).abs() < 0.001 && (to.x - 150.0).abs() < 0.001);
        assert!((from.y - 0.825).abs() < 0.001 && (to.y - 0.825).abs() < 0.001);
        for (offset, stroke_width) in [(2.0, 1.5), (0.825, 0.5)] {
            let mut distinct = Vec::new();
            append_foreign_route_obstacles_with_tolerance(
                &path,
                LayoutPoint { x: 0.0, y: offset },
                LayoutPoint {
                    x: 100.0,
                    y: offset,
                },
                stroke_width,
                &mut distinct,
            );
            assert!(
                matches!(distinct.as_slice(), [EdgeLabelObstacle::Segment(from, to)]
                if from.x == 0.0 && to.x == 100.0),
                "distinct ink must remain an obstacle"
            );
        }
        assert!(
            !edge_label_routes_share_corridor(
                LayoutPoint { x: 0.0, y: 0.0 },
                LayoutPoint { x: 100.0, y: 0.0 },
                LayoutPoint { x: 50.0, y: -50.0 },
                LayoutPoint { x: 50.0, y: 50.0 },
                1.5,
            ),
            "a crossing is never a shared trunk"
        );
    }

    #[test]
    fn raster_reservations_replace_continuous_proposals_and_expand_bounds() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let layout = frame();
        let path = route(&[(0.0, 50.0), (100.0, 50.0)]);
        let mut placer = EdgeLabelPlacer::new(&ir, &layout, 0.0);
        placer.place(&path, 40.0, 20.0);
        let snapped = LayoutRect {
            x: 120.0,
            y: 40.0,
            width: 40.0,
            height: 20.0,
        };
        placer.update_last_placement(Some(snapped));
        assert_eq!(placer.bounds().width, 160.0);
        assert_eq!(
            placer.place(&path, 40.0, 20.0),
            LayoutPoint { x: 50.0, y: 50.0 }
        );
        placer.update_last_placement(None);
        placer.update_last_placement(None);
        assert_eq!(placer.bounds(), layout.bounds);
    }

    fn overlap(a: LayoutRect, b: LayoutRect) -> bool {
        a.x < b.x + b.width - 0.01
            && b.x < a.x + a.width - 0.01
            && a.y < b.y + b.height - 0.01
            && b.y < a.y + a.height - 0.01
    }

    #[test]
    fn large_class_multiplicities_keep_their_painted_area_on_both_surfaces() {
        let source = "classDiagram\n A \"one or more\" --> B : caption\n";
        let ir = fm_parser::parse(source).ir;
        let text = ir.edges[0].source_cardinality().unwrap();
        assert_eq!(text, "one or more");
        let metrics = fm_core::FontMetrics::monospace(40.0);
        let width = metrics.estimate_width(text);
        for (from, to, direction) in [(100.0, 390.0, 1.0), (390.0, 100.0, -1.0)] {
            let mut layout = frame();
            layout.bounds.width = 600.0;
            layout.bounds.height = 240.0;
            layout.edges.push(route(&[(from, 100.0), (to, 100.0)]));
            let svg_width = width * 0.7;
            let svg = LayoutRect {
                x: if direction > 0.0 {
                    from + 14.0
                } else {
                    from - 14.0 - svg_width
                },
                y: 94.0 - 28.0,
                width: svg_width,
                height: 34.0,
            };
            let canvas = LayoutRect {
                x: from + direction * 48.0 - width * 0.85 / 2.0,
                y: 83.0,
                width: width * 0.85,
                height: 34.0,
            };
            let mut placer = EdgeLabelPlacer::with_font_metrics(&ir, &layout, 0.0, &metrics);
            for ink in [svg, canvas] {
                assert!(placer.routes.iter().any(|(_, obstacle)| {
                    let EdgeLabelObstacle::Bounds(bounds) = obstacle else {
                        return false;
                    };
                    bounds.x <= ink.x
                        && bounds.y <= ink.y
                        && bounds.x + bounds.width >= ink.x + ink.width
                        && bounds.y + bounds.height >= ink.y + ink.height
                }));
            }

            // The ordinary midpoint puts the caption on top of the directional SVG text.
            let midpoint_plate = LayoutRect {
                x: 225.0,
                y: 90.0,
                width: 40.0,
                height: 20.0,
            };
            assert!(overlap(svg, midpoint_plate));
            let _center = placer.place(&layout.edges[0], 40.0, 20.0);
            let plate = placer.plates[0];
            assert!(!overlap(plate, svg) && !overlap(plate, canvas));
        }
    }

    #[test]
    fn labels_avoid_cluster_headings_without_excluding_the_container_interior() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut layout = frame();
        layout.bounds.width = 400.0;
        layout.bounds.height = 200.0;
        layout.clusters.push(crate::LayoutClusterBox {
            cluster_index: 0,
            span: Span::default(),
            title: Some(String::from("Payment processing")),
            color: None,
            bounds: layout.bounds,
        });
        let caption = LayoutRect {
            x: 8.0,
            y: 4.0,
            width: 120.0,
            height: 18.0,
        };
        let path = route(&[(0.0, 15.0), (200.0, 15.0)]);
        let old_center = edge_label_position(&path);
        assert!(overlap(
            caption,
            LayoutRect {
                x: old_center.x - 20.0,
                y: old_center.y - 10.0,
                width: 40.0,
                height: 20.0,
            }
        ));
        let mut placer = EdgeLabelPlacer::new(&ir, &layout, 0.0);
        let center = placer.place(&path, 40.0, 20.0);
        let plate = LayoutRect {
            x: center.x - 20.0,
            y: center.y - 10.0,
            width: 40.0,
            height: 20.0,
        };
        assert!(!overlap(caption, plate), "edge label obscures the heading");
        assert!(edge_label_route_distance_squared(&path, plate) < 0.01);
        assert_eq!(
            EdgeLabelPlacer::new(&ir, &layout, 0.0).place(&path, 40.0, 20.0),
            center
        );
        let internal_path = route(&[(40.0, 100.0), (160.0, 100.0)]);
        assert_eq!(
            placer.place(&internal_path, 40.0, 20.0),
            LayoutPoint { x: 100.0, y: 100.0 },
            "only the caption blocks labels, not the whole subgraph"
        );
        // Component packing resolves labels against local copies; their captions must not
        // disappear from the obstacle set when the component is isolated for measurement.
        let mut local = placer.for_component(&layout);
        assert_eq!(local.place(&path, 40.0, 20.0), center);
    }

    #[test]
    fn caption_obstacles_survive_the_neighborhood_fallback_and_expand_the_frame() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut layout = frame();
        layout.clusters.push(crate::LayoutClusterBox {
            cluster_index: 0,
            span: Span::default(),
            title: Some(String::from("Payment processing\nExternal providers")),
            color: None,
            bounds: layout.bounds,
        });
        // The space below the heading must actually be occupied; otherwise a clear interior
        // plate satisfies the placement contract without expanding the frame at all.
        let interior = LayoutRect {
            x: 0.0,
            y: 40.0,
            width: 100.0,
            height: 60.0,
        };
        layout.nodes.push(LayoutNodeBox {
            node_index: 0,
            node_id: String::from("interior"),
            rank: 0,
            order: 0,
            span: Span::default(),
            bounds: interior,
        });
        let path = route(&[(40.0, 12.0), (60.0, 12.0)]);
        let mut placer = EdgeLabelPlacer::new(&ir, &layout, 0.0);
        let center = placer.place(&path, 80.0, 24.0);
        let plate = LayoutRect {
            x: center.x - 40.0,
            y: center.y - 12.0,
            width: 80.0,
            height: 24.0,
        };
        let ink = LayoutRect {
            x: 8.0,
            y: 4.0,
            width: 120.0,
            height: 34.0,
        };
        assert!(!overlap(ink, plate), "fallback lost the heading obstacle");
        assert!(
            !overlap(interior, plate),
            "fallback lost the interior obstacle"
        );
        assert!(
            plate.x < 0.0 || plate.y < 0.0,
            "a blocked route must find clear space beyond the original frame"
        );
        let bounds = placer.bounds();
        assert!(bounds.x <= plate.x && bounds.y <= plate.y);
        assert!(bounds.x + bounds.width >= plate.x + plate.width);
        assert!(bounds.y + bounds.height >= plate.y + plate.height);
    }

    #[test]
    fn multiline_and_styled_cluster_captions_use_the_surface_font_metrics() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut layout = frame();
        layout.clusters.push(crate::LayoutClusterBox {
            cluster_index: 0,
            span: Span::default(),
            title: Some(String::from("Payments\nRisk review")),
            color: None,
            bounds: layout.bounds,
        });
        let normal = fm_core::FontMetrics::default_metrics();
        let large = fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
            font_size: 30.0,
            ..Default::default()
        });
        let small_bounds = graph_cluster_caption_bounds(&ir, &layout.clusters, &normal)[0];
        let large_bounds = graph_cluster_caption_bounds(&ir, &layout.clusters, &large)[0];
        assert!(large_bounds.width > small_bounds.width * 1.8);
        assert!(large_bounds.height > small_bounds.height * 1.8);
        ir.style_refs.push(fm_core::IrStyleRef {
            target: IrStyleTarget::Cluster(0),
            style: String::from("font-size:40px"),
            span: Span::default(),
        });
        let styled = graph_cluster_caption_bounds(&ir, &layout.clusters, &normal);
        // Every surface now moves the baseline with an authored font size. Protect both
        // complete rows inside the header instead of reserving text above the frame.
        assert_eq!(styled.len(), 2);
        assert!(styled[0].y >= 0.0);
        assert!(styled[0].y + styled[0].height >= 54.0);
        assert!(styled[1].y >= styled[0].y + styled[0].height);
        assert!(styled[1].y + styled[1].height >= 110.0);
        assert!(styled[0].width > large_bounds.width);
        ir.clusters.push(fm_core::IrCluster {
            c4_boundary_type: Some(String::from("SYSTEM")),
            ..Default::default()
        });
        let with_type = graph_cluster_caption_bounds(&ir, &layout.clusters, &normal);
        assert_eq!(with_type.len(), 3);
        // The type follows the second title row; it no longer overlaps that row because
        // of a hard-coded single-line title baseline.
        assert!(with_type[2].y > with_type[1].y);
        assert!(with_type[2].y + with_type[2].height >= 160.0);
        assert!(with_type[2].width >= normal.estimate_preserved_width("[SYSTEM]", 40.0, 0.0));
        layout.clusters[0].title = Some(String::from("   "));
        ir.clusters.clear();
        assert!(graph_cluster_caption_bounds(&ir, &layout.clusters, &normal).is_empty());
    }

    fn assert_cluster_captions_are_clear(
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        metrics: &fm_core::FontMetrics,
    ) {
        let captions = graph_cluster_caption_bounds(ir, &layout.clusters, metrics);
        assert!(!captions.is_empty());
        for (edge, obstacle) in graph_edge_label_route_obstacles(ir, layout, metrics) {
            for &caption in &captions {
                let collides = match obstacle {
                    EdgeLabelObstacle::Bounds(bounds) => overlap(bounds, caption),
                    EdgeLabelObstacle::Segment(from, to) => {
                        crate::cga_routing::segment_intersects_obstacles(from, to, &[caption], 1.0)
                    }
                };
                assert!(
                    !collides,
                    "edge {edge} or its arrowhead crosses a heading: {obstacle:?}, {caption:?}"
                );
            }
        }
        // Check the shared painter too: a spline or rounded elbow may occupy space between
        // route waypoints. Sample each actual curve, including the final tangent at its port.
        for path in &layout.edges {
            let mut commands = Vec::new();
            let _ = crate::edge_paths::emit_diagram_edge_path(
                ir,
                path.edge_index,
                &path.points,
                |cmd| {
                    commands.push(cmd);
                },
            );
            let mut from = LayoutPoint { x: 0.0, y: 0.0 };
            for command in commands {
                if let crate::PathCmd::MoveTo { x, y } = command {
                    from = LayoutPoint { x, y };
                    continue;
                }
                let origin = from;
                for step in 1..=32 {
                    let t = step as f32 / 32.0;
                    let u = 1.0 - t;
                    let to = match command {
                        crate::PathCmd::LineTo { x, y } => LayoutPoint {
                            x: u * origin.x + t * x,
                            y: u * origin.y + t * y,
                        },
                        crate::PathCmd::QuadTo { cx, cy, x, y } => LayoutPoint {
                            x: u * u * origin.x + 2.0 * u * t * cx + t * t * x,
                            y: u * u * origin.y + 2.0 * u * t * cy + t * t * y,
                        },
                        crate::PathCmd::CubicTo {
                            c1x,
                            c1y,
                            c2x,
                            c2y,
                            x,
                            y,
                        } => LayoutPoint {
                            x: u.powi(3) * origin.x
                                + 3.0 * u * u * t * c1x
                                + 3.0 * u * t * t * c2x
                                + t.powi(3) * x,
                            y: u.powi(3) * origin.y
                                + 3.0 * u * u * t * c1y
                                + 3.0 * u * t * t * c2y
                                + t.powi(3) * y,
                        },
                        _ => panic!("unexpected connector command: {command:?}"),
                    };
                    assert!(
                        !crate::cga_routing::segment_intersects_obstacles(from, to, &captions, 0.5),
                        "painted edge {} crosses heading text: {from:?} -> {to:?}",
                        path.edge_index
                    );
                    from = to;
                }
            }
        }
    }

    #[test]
    fn nested_cluster_connectors_clear_captions_and_arrowheads() {
        for direction in ["TB", "BT", "LR", "RL"] {
            for title in ["Persistence layer", "Persistence layer<br/>Durable data"] {
                for arrow in ["-->", "==>"] {
                    let source = format!(
                        "flowchart LR\n\
                     subgraph platform[Commerce platform]\n\
                       direction LR\n\
                       subgraph gateway[Public gateway]\n\
                         Web[Web storefront] --> API[Edge API]\n\
                       end\n\
                       subgraph services[Application services]\n\
                         direction {direction}\n\
                         Orders[Order service] --> Payments[Payment service]\n\
                         subgraph persistence[{title}]\n\
                           Ledger[(Ledger database)]\n\
                           Cache[(Session cache)]\n\
                         end\n\
                         Orders {arrow} Ledger\n\
                         Payments {arrow} Cache\n\
                       end\n\
                       API --> Orders\n\
                     end\n"
                    );
                    let ir = fm_parser::parse(&source).ir;
                    assert_eq!(ir.nodes.len(), 6);
                    assert_eq!(ir.edges.len(), 5);
                    assert_eq!(ir.clusters.len(), 4);
                    for metrics in [
                        fm_core::FontMetrics::default_metrics(),
                        fm_core::FontMetrics::monospace(24.0),
                    ] {
                        for routing in [crate::EdgeRouting::Orthogonal, crate::EdgeRouting::Spline]
                        {
                            let config = crate::LayoutConfig {
                                font_metrics: Some(metrics.clone()),
                                edge_routing: routing,
                                ..Default::default()
                            };
                            let layout = crate::layout_diagram_with_config(&ir, config.clone());
                            assert_eq!(layout.nodes.len(), ir.nodes.len());
                            assert_eq!(layout.edges.len(), ir.edges.len());
                            assert_cluster_captions_are_clear(&ir, &layout, &metrics);
                            assert_eq!(layout, crate::layout_diagram_with_config(&ir, config));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn cluster_heading_obstacles_preserve_named_boundary_ports() {
        for direction in ["TB", "BT", "LR", "RL"] {
            let source = format!(
                "flowchart {direction}\n\
                 subgraph platform[Platform]\n\
                   subgraph storage[Storage]\n\
                     Cache[Cache] --> Ledger[Ledger]\n\
                   end\n\
                 end\n\
                 Gateway[Gateway] --> storage\n\
                 storage --> Client[Client]\n"
            );
            let ir = fm_parser::parse(&source).ir;
            let metrics = fm_core::FontMetrics::default_metrics();
            let layout = crate::layout_diagram(&ir);
            assert_eq!(layout.edges.len(), 3);
            assert_cluster_captions_are_clear(&ir, &layout, &metrics);
            let mut boundary_ports = 0;
            for path in &layout.edges {
                let edge = &ir.edges[path.edge_index];
                let (source, target) = edge.named_subgraphs();
                for (subgraph, port) in [
                    (source, path.points.first().unwrap()),
                    (target, path.points.last().unwrap()),
                ] {
                    let Some(cluster_id) = subgraph
                        .and_then(|id| ir.graph.subgraph(id))
                        .and_then(|subgraph| subgraph.cluster)
                    else {
                        continue;
                    };
                    let bounds = layout
                        .clusters
                        .iter()
                        .find(|cluster| cluster.cluster_index == cluster_id.0)
                        .unwrap()
                        .bounds;
                    assert!(port.x >= bounds.x - 0.01 && port.x <= bounds.x + bounds.width + 0.01);
                    assert!(port.y >= bounds.y - 0.01 && port.y <= bounds.y + bounds.height + 0.01);
                    assert!(
                        (port.x - bounds.x).abs() < 0.01
                            || (port.x - bounds.x - bounds.width).abs() < 0.01
                            || (port.y - bounds.y).abs() < 0.01
                            || (port.y - bounds.y - bounds.height).abs() < 0.01,
                        "a heading detour moved a named boundary port: {port:?}, {bounds:?}"
                    );
                    boundary_ports += 1;
                }
            }
            assert_eq!(boundary_ports, 2);
        }
    }

    #[test]
    fn requirement_relationships_receive_collision_free_scene_plates_and_bounds() {
        let source = "requirementDiagram\nrequirement auth {\nid: R1\ntext: Authenticate each request\nrisk: High\nverifymethod: Test\n}\nrequirement audit {\nid: R2\ntext: Keep a complete audit record\nrisk: Medium\nverifymethod: Test\n}\nelement gateway {\ntype: service\n}\ngateway - satisfies -> auth\ngateway - satisfies -> audit\naudit - traces -> auth\n";
        let ir = fm_parser::parse(source).ir;
        assert_eq!(ir.diagram_type, DiagramType::Requirement);
        assert_eq!(ir.edges.len(), 3);
        let layout = crate::layout_diagram(&ir);
        let scene = crate::build_render_scene(&ir, &layout);
        let plates = scene_plates(&scene);
        assert_eq!(
            plates.len(),
            3,
            "requirement captions skipped shared placement"
        );
        for (position, (_, plate)) in plates.iter().enumerate() {
            assert!(
                layout
                    .nodes
                    .iter()
                    .all(|node| !overlap(*plate, node.bounds))
            );
            assert!(
                plates[position + 1..]
                    .iter()
                    .all(|(_, other)| !overlap(*plate, *other))
            );
            assert!(plate.x >= scene.bounds.x - 0.01 && plate.y >= scene.bounds.y - 0.01);
            assert!(plate.x + plate.width <= scene.bounds.x + scene.bounds.width + 0.01);
            assert!(plate.y + plate.height <= scene.bounds.y + scene.bounds.height + 0.01);
        }
        assert_eq!(
            scene,
            crate::build_render_scene(&ir, &crate::layout_diagram(&ir))
        );
    }

    const ISSUE_16: &str = "stateDiagram-v2\n[*] --> Idle\nIdle --> Starting: Space down / tap\nStarting --> Idle: closed\nStarting --> Recording: opened\nStarting --> Releasing: Space up, focus lost\nRecording --> Idle: closed\nRecording --> Stopping: Space up, focus lost / tap\nReleasing --> Idle: closed\nReleasing --> Stopping: opened / tap\nStopping --> Settling: closed\nSettling --> Idle: quiet 1 s\nSettling --> Stopping: opened / tap\n";

    fn scene_plates(scene: &crate::RenderScene) -> Vec<(usize, LayoutRect)> {
        let layer = scene
            .root
            .children
            .iter()
            .find_map(|item| match item {
                crate::RenderItem::Group(group) if group.id.as_deref() == Some("labels") => {
                    Some(group)
                }
                _ => None,
            })
            .unwrap();
        layer
            .children
            .iter()
            .filter_map(|item| {
                let crate::RenderItem::Path(path) = item else {
                    return None;
                };
                let crate::RenderSource::Edge(index) = path.source else {
                    return None;
                };
                let points: Vec<_> = path
                    .commands
                    .iter()
                    .filter_map(|command| match *command {
                        crate::PathCmd::MoveTo { x, y }
                        | crate::PathCmd::LineTo { x, y }
                        | crate::PathCmd::QuadTo { x, y, .. } => Some((x, y)),
                        _ => None,
                    })
                    .collect();
                let x = points.iter().map(|p| p.0).fold(f32::INFINITY, f32::min);
                let y = points.iter().map(|p| p.1).fold(f32::INFINITY, f32::min);
                Some((
                    index,
                    LayoutRect {
                        x,
                        y,
                        width: points.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max) - x,
                        height: points.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max) - y,
                    },
                ))
            })
            .collect()
    }

    fn scene_edge_rows(scene: &crate::RenderScene, index: usize) -> Vec<&crate::RenderText> {
        scene
            .root
            .children
            .iter()
            .flat_map(|item| match item {
                crate::RenderItem::Group(group) if group.id.as_deref() == Some("labels") => {
                    group.children.as_slice()
                }
                _ => &[],
            })
            .filter_map(|item| match item {
                crate::RenderItem::Text(text)
                    if text.source == crate::RenderSource::Edge(index) =>
                {
                    Some(text)
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_c4_family_places_complete_relationship_captions_without_collisions() {
        for family in [
            "C4Context",
            "C4Container",
            "C4Component",
            "C4Dynamic",
            "C4Deployment",
        ] {
            let source = format!(
                "{family}\nPerson(operator, \"Operator\")\nSystem(api, \"API\")\nSystem(ledger, \"Ledger\")\nRel(operator, api, \"Signs in\", \"OpenID Connect and OAuth 2.0\")\nRel(api, ledger, \"Records\", \"HTTPS\")\nRel(ledger, api, \"Acknowledges\", \"JSON\")\n"
            );
            for direction in [fm_core::GraphDirection::TB, fm_core::GraphDirection::LR] {
                let mut ir = fm_parser::parse(&source).ir;
                assert_eq!(ir.edges.len(), 3, "{family} fixture lost relationships");
                ir.direction = direction;
                ir.meta.direction = direction;
                // A relationship with only technology still has visible content to preserve.
                ir.edges[2].label = None;
                let layout = crate::layout_diagram(&ir);
                let scene = crate::build_render_scene(&ir, &layout);
                let plates = scene_plates(&scene);
                assert_eq!(
                    plates.len(),
                    3,
                    "{family} bypassed shared caption placement"
                );
                let first = scene_edge_rows(&scene, 0);
                assert_eq!(first.len(), 2);
                assert_eq!(
                    first[0].text,
                    if family == "C4Dynamic" {
                        "1: Signs in"
                    } else {
                        "Signs in"
                    }
                );
                assert_eq!(first[1].text, "[OpenID Connect and OAuth 2.0]");
                assert!(first[1].y > first[0].y + first[0].font_size);
                assert!(
                    scene_edge_rows(&scene, 2)
                        .iter()
                        .any(|row| row.text == "[JSON]")
                );
                for (position, (edge_index, plate)) in plates.iter().enumerate() {
                    assert!(
                        layout
                            .nodes
                            .iter()
                            .all(|node| !overlap(*plate, node.bounds))
                    );
                    assert!(
                        plates[position + 1..]
                            .iter()
                            .all(|(_, other)| !overlap(*plate, *other))
                    );
                    for row in scene_edge_rows(&scene, *edge_index) {
                        assert!(row.y - row.font_size / 2.0 >= plate.y - 0.01);
                        assert!(row.y + row.font_size / 2.0 <= plate.y + plate.height + 0.01);
                    }
                    assert!(plate.x >= scene.bounds.x - 0.01 && plate.y >= scene.bounds.y - 0.01);
                    assert!(plate.x + plate.width <= scene.bounds.x + scene.bounds.width + 0.01);
                    assert!(plate.y + plate.height <= scene.bounds.y + scene.bounds.height + 0.01);
                }
                assert_eq!(
                    scene,
                    crate::build_render_scene(&ir, &crate::layout_diagram(&ir))
                );
            }
        }
    }

    #[test]
    fn packing_reserves_technology_only_captions_before_arranging_components() {
        let mut source = String::from("C4Container\n");
        for index in 0..8 {
            source.push_str(&format!(
                "System(A{index}, \"Producer {index}\")\nSystem(B{index}, \"Consumer {index}\")\nRel(A{index}, B{index}, \"Publishes\", \"Encrypted customer event synchronization transport\")\n"
            ));
        }
        let mut ir = fm_parser::parse(&source).ir;
        assert_eq!(ir.edges.len(), 8);
        for edge in &mut ir.edges {
            edge.label = None;
        }
        let traced = crate::layout_diagram_traced(&ir);
        assert!(
            traced
                .trace
                .snapshots
                .iter()
                .any(|stage| stage.stage == "component_packing")
        );
        let layout = &traced.layout;
        let scene = crate::build_render_scene(&ir, layout);
        let plates = scene_plates(&scene);
        assert_eq!(plates.len(), 8);
        for (position, (_, plate)) in plates.iter().enumerate() {
            assert!(
                layout
                    .nodes
                    .iter()
                    .all(|node| !overlap(*plate, node.bounds))
            );
            assert!(
                plates[position + 1..]
                    .iter()
                    .all(|(_, other)| !overlap(*plate, *other))
            );
            assert!(plate.x >= layout.bounds.x - 0.01 && plate.y >= layout.bounds.y - 0.01);
            assert!(plate.x + plate.width <= layout.bounds.x + layout.bounds.width + 0.01);
            assert!(plate.y + plate.height <= layout.bounds.y + layout.bounds.height + 0.01);
        }
    }

    #[test]
    fn issue_16_scene_labels_are_readable_attached_and_deterministic() {
        for direction in [fm_core::GraphDirection::TB, fm_core::GraphDirection::LR] {
            for routing in [crate::EdgeRouting::Orthogonal, crate::EdgeRouting::Spline] {
                for algorithm in [
                    crate::LayoutAlgorithm::Auto,
                    crate::LayoutAlgorithm::Sugiyama,
                ] {
                    let mut ir = fm_parser::parse(ISSUE_16).ir;
                    ir.direction = direction;
                    let config = crate::LayoutConfig {
                        edge_routing: routing,
                        ..Default::default()
                    };
                    let layout =
                        crate::layout_diagram_traced_with_config(&ir, algorithm, config.clone())
                            .layout;
                    let scene = crate::build_render_scene(&ir, &layout);
                    let repeat =
                        crate::layout_diagram_traced_with_config(&ir, algorithm, config).layout;
                    assert_eq!(layout, repeat);
                    assert_eq!(scene, crate::build_render_scene(&ir, &repeat));
                    let plates = scene_plates(&scene);
                    assert_eq!(layout.edges.len(), 12);
                    assert_eq!(plates.len(), 11);
                    let mut pairs = 0;
                    for (position, (index, plate)) in plates.iter().enumerate() {
                        for (_, other) in &plates[position + 1..] {
                            pairs += 1;
                            assert!(
                                !overlap(*plate, *other),
                                "{algorithm:?} {direction:?} {routing:?}: {plate:?} overlaps {other:?}"
                            );
                        }
                        assert!(
                            layout
                                .nodes
                                .iter()
                                .all(|node| !overlap(*plate, node.bounds)),
                            "label {index} hides a node"
                        );
                        assert!(
                            plate.x >= scene.bounds.x - 0.01 && plate.y >= scene.bounds.y - 0.01
                        );
                        assert!(
                            plate.x + plate.width <= scene.bounds.x + scene.bounds.width + 0.01
                        );
                        assert!(
                            plate.y + plate.height <= scene.bounds.y + scene.bounds.height + 0.01
                        );
                        let path = layout
                            .edges
                            .iter()
                            .find(|path| path.edge_index == *index)
                            .unwrap();
                        let gap = edge_label_route_distance_squared(
                            &rendered_edge_route(&ir, path),
                            *plate,
                        )
                        .sqrt();
                        assert!(
                            gap <= 2.0,
                            "{algorithm:?} {direction:?} {routing:?} label {index} detached by {gap}px"
                        );
                    }
                    assert_eq!(pairs, 55);
                    assert!(
                        scene.bounds.width * scene.bounds.height < 450_000.0,
                        "readability must not require excessive whitespace"
                    );
                }
            }
        }
    }

    #[test]
    fn scene_uses_authored_font_multiline_bounds_and_skips_invisible_labels() {
        let mut ir=fm_parser::parse("flowchart LR\nA -->|label| B\nA -->|hidden| C\nlinkStyle 0 font-size:24px,color:#663399\n").ir;
        let label = ir.edges[0].label.unwrap();
        ir.labels[label.0].text = String::from("a long first line\nsecond row");
        ir.edges[1].arrow = ArrowType::Invisible;
        let layout = crate::layout_diagram(&ir);
        let scene = crate::build_render_scene(&ir, &layout);
        let plates = scene_plates(&scene);
        assert_eq!(plates.len(), 1);
        assert!(plates[0].1.height >= 61.5);
        let label_layer = scene
            .root
            .children
            .iter()
            .find_map(|item| match item {
                crate::RenderItem::Group(group) if group.id.as_deref() == Some("labels") => {
                    Some(group)
                }
                _ => None,
            })
            .unwrap();
        let rows: Vec<_> = label_layer
            .children
            .iter()
            .filter_map(|item| match item {
                crate::RenderItem::Text(text)
                    if matches!(text.source, crate::RenderSource::Edge(_)) =>
                {
                    Some(text)
                }
                _ => None,
            })
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|text| text.font_size == 24.0
            && text.fill
                == crate::FillStyle::Solid {
                    color: String::from("#663399"),
                    opacity: 1.0
                }));
        assert!((rows[1].y - rows[0].y - 28.8).abs() < 0.01);
    }

    #[test]
    fn diagonal_routes_only_exclude_their_actual_corridor() {
        let layout = frame();
        let routes = [EdgeLabelObstacle::Segment(
            LayoutPoint { x: 0.0, y: 0.0 },
            LayoutPoint { x: 100.0, y: 100.0 },
        )];
        let clear = LayoutPoint { x: 10.0, y: 90.0 };
        assert_eq!(
            clear_edge_label_position(clear, 20.0, 20.0, &layout, 24.0, &[], &routes),
            clear
        );
        let crossing = LayoutPoint { x: 50.0, y: 50.0 };
        let moved = clear_edge_label_position(crossing, 20.0, 20.0, &layout, 24.0, &[], &routes);
        assert!((moved.x - moved.y).abs() >= 29.99);
    }

    #[test]
    fn occupied_frame_returns_a_clear_plate_outside_it() {
        let mut layout = frame();
        layout.nodes.push(LayoutNodeBox {
            node_index: 0,
            node_id: String::from("obstacle"),
            rank: 0,
            order: 0,
            span: Span::default(),
            bounds: layout.bounds,
        });
        let center = clear_edge_label_position(
            LayoutPoint { x: 50.0, y: 65.0 },
            20.0,
            20.0,
            &layout,
            0.0,
            &[],
            &[],
        );
        assert_eq!(center, LayoutPoint { x: 50.0, y: 112.0 });
        assert_eq!(center.y - 10.0 - layout.bounds.height, 2.0);
    }

    #[test]
    fn partial_shared_trunks_are_distinct_from_crossings_and_disjoint_lines() {
        let a = LayoutPoint { x: 0.0, y: 50.0 };
        let b = LayoutPoint { x: 100.0, y: 50.0 };
        assert!(edge_label_routes_share_line(
            a,
            b,
            LayoutPoint { x: 50.0, y: 50.0 },
            LayoutPoint { x: 150.0, y: 50.0 }
        ));
        assert!(!edge_label_routes_share_line(
            a,
            b,
            LayoutPoint { x: 50.0, y: 0.0 },
            LayoutPoint { x: 50.0, y: 100.0 }
        ));
        assert!(!edge_label_routes_share_line(
            a,
            b,
            LayoutPoint { x: 100.0, y: 50.0 },
            LayoutPoint { x: 150.0, y: 50.0 }
        ));
    }

    /// A generated 36-node flowchart with 23 captions and no node spacing. Most captions find
    /// no clear slot on their own connector, so placement falls back to the neighborhood
    /// search, and the spacing refine repeats every placement for 55 candidate layouts. Its
    /// native render took about 7.4 s, most of it in that search's obstacle scans.
    const CONGESTED_CAPTIONS: &str = r#"%%{init: {"flowchart":{"nodeSpacing":0,"rankSpacing":50}}}%%
flowchart BT
  n0{fail very long edge caption here}
  n1[x retry async queue queue very long edge caption here ok]
  n2([sync queue])
  n3([gamma 日本 user fail cache])
  n4([delta])
  n5(delta load)
  n6([very long edge caption here])
  n7([alpha x])
  n8[[load]]
  n9[/ok/]
  n10[very long edge caption here db load a b]
  n11{日本 load}
  n12[/日本 delta/]
  n13[/db async/]
  n14[retry 日本]
  n15[delta Ünïcode load gamma]
  n16[[load cache user very long edge caption here ok]]
  n17([x])
  n18{{queue queue load delta delta}}
  n19([very long edge caption here load])
  n20([retry])
  n21{beta queue}
  n22[/delta sync/]
  n23[very long edge caption here]
  n24{queue x cache x alpha sync}
  n25[[alpha]]
  n26{{Ünïcode}}
  n27(queue)
  n28[cache]
  n29[/Ünïcode retry/]
  n30{{beta}}
  n31([queue])
  n32[[alpha Ünïcode gamma fail]]
  n33[/user x/]
  n34([load])
  n35((very long edge caption here retry queue ok delta gamma))
  n0 -.-> n3
  n1 ==>|load Ünïcode| n4
  n0 -.->|load| n6
  n4 -.-> n7
  n2 --o n8
  n1 --x n10
  n5 -->|x| n11
  n0 --x n12
  n8 <-->|delta x| n14
  n0 --x|load delta| n15
  n1 --> n16
  n2 --- n17
  n6 ---|日本 x| n18
  n7 -.-> n19
  n14 -.-> n20
  n6 <--> n21
  n10 ==>|Ünïcode Ünïcode retry| n22
  n20 -->|Ünïcode cache| n23
  n1 <--> n25
  n23 <-->|sync user 日本 user| n26
  n3 -.-> n27
  n13 <--> n28
  n17 <-->|load 日本 async fail alpha queue| n29
  n24 ---|save| n30
  n28 ==> n31
  n8 --o n32
  n22 -.->|user queue fail| n34
  n14 -.->|Ünïcode| n35
  n30 -->|db beta alpha| n17
  n5 ---|very long edge caption here| n8
  n14 --o|user x| n6
  n22 ---|retry Ünïcode Ünïcode x| n26
  n0 <-->|fail sync| n4
  n35 <--> n8
  n31 <--> n21
  n1 --x|async alpha gamma a b| n12
  n25 --o|x x| n16
  n10 --- n26
"#;

    fn obstacle_evaluations() -> u64 {
        OBSTACLE_EVALUATIONS.with(std::cell::Cell::get)
    }

    fn with_linear_clear_position<T>(run: impl FnOnce() -> T) -> T {
        LINEAR_CLEAR_POSITION.with(|linear| linear.set(true));
        let result = run();
        LINEAR_CLEAR_POSITION.with(|linear| linear.set(false));
        result
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn indexed_row_defers_sorting_until_a_query_is_blocked() {
        let plate = ClearPlateFrame::new(frame().bounds, 0.0, 4.0, 4.0);
        let queries = [
            LayoutPoint { x: 15.0, y: 25.0 },
            LayoutPoint { x: 35.0, y: 25.0 },
        ];
        let obstacles = vec![EdgeLabelObstacle::Bounds(LayoutRect {
            x: 30.0,
            y: 20.0,
            width: 10.0,
            height: 10.0,
        })];
        let mut index = ClearPositionIndex::new(plate, obstacles, &queries).unwrap();
        assert_eq!(index.clear_position(queries[0]), queries[0]);
        assert!(
            index.row_cache[&queries[0].y.to_bits()]
                .components
                .is_none()
        );
        assert_ne!(index.clear_position(queries[1]), queries[1]);
        assert!(
            index.row_cache[&queries[1].y.to_bits()]
                .components
                .is_some()
        );
    }

    #[test]
    fn packed_interval_sweep_preserves_endpoint_bits_and_open_boundaries() {
        let mut state = 0x52e7_d814_9a3c_be0d;
        let endpoint_bits = [
            0xffc0_0001,
            f32::NEG_INFINITY.to_bits(),
            (-1.0_f32).to_bits(),
            (-0.0_f32).to_bits(),
            0,
            1,
            1.0_f32.to_bits(),
            f32::INFINITY.to_bits(),
            0x7fc0_0001,
        ];
        let mut pairs = Vec::new();
        for &a in &endpoint_bits {
            for &b in &endpoint_bits {
                pairs.push((f32::from_bits(a), f32::from_bits(b)));
            }
        }
        for _ in 0..512 {
            pairs.push((
                f32::from_bits(xorshift(&mut state) as u32),
                f32::from_bits(xorshift(&mut state) as u32),
            ));
        }
        let mut keys: Vec<_> = pairs.iter().copied().map(interval_sort_key).collect();
        pairs.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        keys.sort_unstable();
        for ((a, b), key) in pairs.into_iter().zip(keys) {
            let (start, end) = interval_from_sort_key(key);
            assert_eq!((start.to_bits(), end.to_bits()), (a.to_bits(), b.to_bits()));
        }

        // Each query compares the indexed row with the independent interval sweep.
        let touching = [(-0.0_f32, 2.0), (-2.0, 0.0), (3.0, 5.0), (2.0, 4.0)];
        let mut keys: Vec<_> = touching.into_iter().map(interval_sort_key).collect();
        let components = merged_components(&mut keys);
        for x in [-3.0, -2.0, -1.0, -0.0, 0.0, 1.0, 2.0, 3.0, 5.0] {
            let (a, b) = component_containing(&components, x);
            let (start, end) = edge_label_exclusion_interval(touching.to_vec(), x);
            assert_eq!((a.to_bits(), b.to_bits()), (start.to_bits(), end.to_bits()));
        }
    }

    #[test]
    fn clear_position_index_matches_the_linear_scan() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        // Half-pixel coordinates land queries exactly on clearance-band edges, segment ends and
        // bucket boundaries far more often than continuous values would.
        let mut coordinate = |span: u64| (xorshift(&mut state) % (span * 2)) as f32 / 2.0;
        let (mut linear_work, mut indexed_work) = (0, 0);
        for case in 0..300 {
            let mut layout = frame();
            layout.bounds = LayoutRect {
                x: coordinate(40) - 20.0,
                y: coordinate(40) - 20.0,
                width: 20.0 + coordinate(300),
                height: 20.0 + coordinate(300),
            };
            let (width, height) = (4.0 + coordinate(80), 4.0 + coordinate(40));
            let padding = if coordinate(2) < 1.0 { 0.0 } else { 20.0 };
            let obstacle_count = coordinate(40) as usize;
            let mut obstacles = Vec::new();
            for kind in 0..obstacle_count {
                let (x, y) = (coordinate(180) - 40.0, coordinate(180) - 40.0);
                let length = coordinate(60);
                obstacles.push(match kind % 5 {
                    0 => EdgeLabelObstacle::Bounds(LayoutRect {
                        x,
                        y,
                        width: length,
                        height: coordinate(30),
                    }),
                    // A negative extent leaves an empty clearance band on that axis.
                    4 => EdgeLabelObstacle::Bounds(LayoutRect {
                        x,
                        y,
                        width: length - 30.0,
                        height: coordinate(30) - 25.0,
                    }),
                    1 => EdgeLabelObstacle::Segment(
                        LayoutPoint { x, y },
                        LayoutPoint { x: x + length, y },
                    ),
                    2 => EdgeLabelObstacle::Segment(
                        LayoutPoint { x, y },
                        LayoutPoint { x, y: y - length },
                    ),
                    _ => EdgeLabelObstacle::Segment(
                        LayoutPoint { x, y },
                        LayoutPoint {
                            x: x + length,
                            y: y + coordinate(60) - 30.0,
                        },
                    ),
                });
            }
            // Like the neighborhood search, ask about each origin and four plate offsets, which
            // share rows and columns; the index reuses those across queries.
            let queries: Vec<_> = (0..1 + coordinate(12) as usize)
                .flat_map(|_| {
                    let (x, y) = (coordinate(220) - 60.0, coordinate(220) - 60.0);
                    [
                        (0.0, 0.0),
                        (width / 2.0, 0.0),
                        (-width / 2.0, 0.0),
                        (0.0, height / 2.0),
                        (0.0, -height / 2.0),
                    ]
                    .map(|(dx, dy)| LayoutPoint {
                        x: x + dx,
                        y: y + dy,
                    })
                })
                .collect();
            let plate = ClearPlateFrame::new(layout.bounds, padding, width, height);
            let projected: Vec<_> = queries.iter().map(|&query| plate.project(query)).collect();
            let mut index = ClearPositionIndex::new(plate, obstacles.clone(), &projected)
                .expect("finite coordinates are indexed");
            for &query in &queries {
                let before = obstacle_evaluations();
                let linear = clear_edge_label_position_ignoring_nodes(
                    query,
                    width,
                    height,
                    &layout,
                    padding,
                    &[],
                    &obstacles,
                    &[],
                );
                let between = obstacle_evaluations();
                let indexed = index.clear_position(query);
                linear_work += between - before;
                indexed_work += obstacle_evaluations() - between;
                assert_eq!(
                    (linear.x.to_bits(), linear.y.to_bits()),
                    (indexed.x.to_bits(), indexed.y.to_bits()),
                    "case {case}: query {query:?}, plate {width}x{height}, padding {padding}"
                );
            }
        }
        assert!(
            indexed_work * 2 < linear_work,
            "the index must skip obstacles: {indexed_work} indexed vs {linear_work} linear evaluations"
        );
    }

    #[test]
    fn unindexable_searches_keep_the_linear_scan() {
        let plate = ClearPlateFrame::new(frame().bounds, 0.0, 20.0, 10.0);
        let queries = [LayoutPoint { x: 50.0, y: 50.0 }];
        let segment = |y: f32| {
            EdgeLabelObstacle::Segment(LayoutPoint { x: 0.0, y }, LayoutPoint { x: 100.0, y })
        };
        assert!(ClearPositionIndex::new(plate, vec![segment(50.0)], &queries).is_some());
        for y in [f32::NAN, f32::INFINITY, 2.0e30] {
            assert!(ClearPositionIndex::new(plate, vec![segment(y)], &queries).is_none());
        }
        let inverted = ClearPlateFrame::new(frame().bounds, 0.0, -20.0, 10.0);
        assert!(ClearPositionIndex::new(inverted, vec![segment(50.0)], &queries).is_none());
        assert!(ClearPositionIndex::new(plate, vec![segment(50.0)], &[]).is_none());
    }

    #[test]
    fn congested_caption_placement_is_unchanged_by_the_index() {
        let ir = fm_parser::parse(CONGESTED_CAPTIONS).ir;
        let layout = crate::layout_diagram_traced(&ir).layout;
        let metrics = fm_core::FontMetrics::default_metrics();
        let place_all = || {
            let mut placer = EdgeLabelPlacer::with_font_metrics(&ir, &layout, 20.0, &metrics);
            layout
                .edges
                .iter()
                .filter(|path| ir.graph_edge_caption(path.edge_index).is_some())
                .map(|path| {
                    let center = placer.place(path, 160.0, 22.0);
                    (center.x.to_bits(), center.y.to_bits())
                })
                .collect::<Vec<_>>()
        };
        let start = obstacle_evaluations();
        let linear = with_linear_clear_position(place_all);
        let linear_quality =
            with_linear_clear_position(|| graph_label_attachment_quality(&ir, &layout, &metrics));
        let middle = obstacle_evaluations();
        let indexed = place_all();
        let indexed_quality = graph_label_attachment_quality(&ir, &layout, &metrics);
        let end = obstacle_evaluations();
        assert!(
            middle - start > 0,
            "wide plates must reach the neighborhood search"
        );
        assert_eq!(linear, indexed);
        assert_eq!(
            (
                linear_quality.0,
                linear_quality.1.to_bits(),
                linear_quality.2.to_bits()
            ),
            (
                indexed_quality.0,
                indexed_quality.1.to_bits(),
                indexed_quality.2.to_bits()
            )
        );
        assert!(
            (end - middle) * 4 < middle - start,
            "the index must skip most obstacles: {} indexed vs {} linear evaluations",
            end - middle,
            middle - start
        );
    }

    #[test]
    fn congested_caption_refine_does_bounded_obstacle_work() {
        let ir = fm_parser::parse(CONGESTED_CAPTIONS).ir;
        assert!(can_refine_graph_label_spacing(&ir));
        let start = obstacle_evaluations();
        let traced = crate::layout_diagram_traced(&ir);
        let evaluations = obstacle_evaluations() - start;
        assert!(
            evaluations > 0,
            "the refine must reach the neighborhood search on this diagram"
        );
        // Every interval the neighborhood searches evaluate is counted. The linear scan made
        // 967 million evaluations here and the index about 57 million.
        assert!(
            evaluations < 100_000_000,
            "label refine did {evaluations} obstacle evaluations"
        );
        assert!(!traced.layout.edges.is_empty());
    }
}
