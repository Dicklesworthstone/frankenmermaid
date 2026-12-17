//! Versioned, executable geometry corpus schema, extractor, and verifier (#23).
//!
//! Provides one canonical source of expected semantic structure and normalized
//! geometry (nodes, groups, edge routes, markers, label spans, bounds) driven
//! from a single parse and layout per case, exportable cleanly as JSON so
//! independent fallback renderers (such as `franken_markdown`) can consume it
//! without depending on `fm-parser`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use fm_core::{DiagramType, GraphDirection, MermaidDiagramIr, NodeShape};
use serde::{Deserialize, Serialize};

use crate::display_list::{
    BudgetResource, CoordinateSystem, DisplayCommand, DisplayList, DisplayListBudget,
    DisplayListError, DisplayMarkerKind, DisplaySource, TextMetricsInput,
};
use crate::{DiagramLayout, edge_marker_kinds};

/// Current schema version of [`GeometryCorpus`].
pub const GEOMETRY_CORPUS_SCHEMA_VERSION: u32 = 1;

/// Default coordinate tolerance (logical px) when checking quantized expectations.
pub const DEFAULT_GEOMETRY_TOLERANCE: f32 = 0.05;

/// High-level test category for each corpus fixture case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorpusCaseCategory {
    Grouping,
    ClippedLabels,
    StableOrdering,
    DisconnectedComponents,
    RtlLabels,
    Cyclic,
    MarkersAndStyles,
    Sequence,
    State,
    Er,
    UnsupportedInFallback,
    Malformed,
    Oversized,
}

/// Origin-normalized 2D point rounded to 2 decimal places for stable fixture storage.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormalizedPoint {
    pub x: f32,
    pub y: f32,
}

impl NormalizedPoint {
    #[must_use]
    pub fn from_raw(x: f32, y: f32, origin_x: f32, origin_y: f32) -> Self {
        Self {
            x: round2(x - origin_x),
            y: round2(y - origin_y),
        }
    }
}

/// Origin-normalized axis-aligned rectangle rounded to 2 decimal places.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct NormalizedRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl NormalizedRect {
    #[must_use]
    pub fn from_raw(x: f32, y: f32, width: f32, height: f32, origin_x: f32, origin_y: f32) -> Self {
        Self {
            x: round2(x - origin_x),
            y: round2(y - origin_y),
            width: round2(width),
            height: round2(height),
        }
    }

    #[must_use]
    pub fn contains_rect(&self, inner: &Self, epsilon: f32) -> bool {
        inner.x + epsilon >= self.x
            && inner.y + epsilon >= self.y
            && inner.x + inner.width <= self.x + self.width + epsilon
            && inner.y + inner.height <= self.y + self.height + epsilon
    }
}

/// Expected normalized node geometry and metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedNodeGeometry {
    pub node_index: usize,
    pub id: String,
    pub label: String,
    pub shape: NodeShape,
    pub rank: usize,
    pub order: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_index: Option<usize>,
    pub bounds: NormalizedRect,
    pub rtl_label: bool,
}

/// Expected normalized cluster/group geometry and membership.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedGroupGeometry {
    pub cluster_index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub member_node_ids: Vec<String>,
    pub bounds: NormalizedRect,
}

/// Expected normalized edge route, markers, and label metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedEdgeGeometry {
    pub edge_index: usize,
    pub from_id: String,
    pub to_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub marker_start: DisplayMarkerKind,
    pub marker_end: DisplayMarkerKind,
    pub reversed: bool,
    pub route: Vec<NormalizedPoint>,
}

/// Expected normalized text label span emitted by the canonical display list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedLabelSpan {
    pub source_kind: String,
    pub text: String,
    pub bounds: NormalizedRect,
    pub rtl: bool,
}

/// Expected semantic structure and normalized geometry for a valid corpus case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpectedCaseGeometry {
    pub diagram_type: DiagramType,
    pub direction: GraphDirection,
    pub raw_origin: NormalizedPoint,
    pub bounds: NormalizedRect,
    pub nodes: Vec<ExpectedNodeGeometry>,
    pub groups: Vec<ExpectedGroupGeometry>,
    pub edges: Vec<ExpectedEdgeGeometry>,
    pub label_spans: Vec<ExpectedLabelSpan>,
    pub component_count: usize,
    pub has_cycle: bool,
    pub display_list_digest: String,
}

/// Expected failure classification for malformed or over-budget cases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorpusRejectionKind {
    MalformedInput,
    BudgetExceeded,
    InvalidGeometry,
}

/// Expected bounded rejection metadata for negative corpus cases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedRejection {
    pub kind: CorpusRejectionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_resource: Option<BudgetResource>,
}

/// Expected outcome for one corpus case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CorpusExpectedOutcome {
    Valid { geometry: ExpectedCaseGeometry },
    Rejected { rejection: ExpectedRejection },
}

/// One executable case in [`GeometryCorpus`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeometryCorpusCase {
    pub id: String,
    pub title: String,
    pub category: CorpusCaseCategory,
    pub language: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_override: Option<DisplayListBudget>,
    pub expected: CorpusExpectedOutcome,
}

/// Versioned executable geometry corpus exportable to canonical and fallback renderers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeometryCorpus {
    pub schema_version: u32,
    pub coordinate_system: CoordinateSystem,
    pub pinned_metrics: TextMetricsInput,
    pub pinned_budget: DisplayListBudget,
    pub cases: Vec<GeometryCorpusCase>,
}

impl GeometryCorpus {
    /// Compute deterministic FNV-1a 64-bit hex digest over canonical serialized JSON.
    #[must_use]
    pub fn digest_fnv1a64(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        fm_core::fnv1a_hex(json.as_bytes())
    }
}

/// Exact first divergence detected when comparing observed geometry against reviewed expectations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeometryDivergence {
    pub case_id: String,
    pub field: String,
    pub expected: String,
    pub observed: String,
}

impl fmt::Display for GeometryDivergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "geometry divergence in case `{}` at `{}`: expected {}, observed {}",
            self.case_id, self.field, self.expected, self.observed
        )
    }
}

impl std::error::Error for GeometryDivergence {}

/// Static definition of a canonical corpus input case (before layout extraction).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusCaseInput {
    pub id: &'static str,
    pub title: &'static str,
    pub category: CorpusCaseCategory,
    pub language: &'static str,
    pub source: String,
    pub budget_override: Option<DisplayListBudget>,
    pub expected_rejection: Option<ExpectedRejection>,
}

/// Pinned resource budget shared across corpus cases (matches fallback node cap of 256).
#[must_use]
pub fn pinned_corpus_budget() -> DisplayListBudget {
    DisplayListBudget {
        max_nodes: 256,
        max_edges: 1_024,
        max_clusters: 64,
        max_commands: 16_384,
        max_path_commands: 65_536,
        max_text_bytes: 262_144,
        max_nesting_depth: 32,
        max_diagnostics: 256,
    }
}

/// Return the canonical set of corpus cases covering all required geometry, text, and failure classes.
#[must_use]
pub fn canonical_corpus_definitions() -> Vec<CorpusCaseInput> {
    let mut oversized_nodes_src = String::from("flowchart LR\n");
    for idx in 0..260_usize {
        oversized_nodes_src.push_str(&format!(
            "  N{idx}[Node {idx}] --> N{}[Node {}]\n",
            idx + 1,
            idx + 1
        ));
    }

    vec![
        CorpusCaseInput {
            id: "flowchart_grouping_nested",
            title: "Flowchart with named subgraph grouping and cross-boundary edge",
            category: CorpusCaseCategory::Grouping,
            language: "mermaid",
            source: "\
flowchart LR
  subgraph Backend[Backend Tier]
    A[API] -->|query| B[(DB)]
  end
  C[Client] -->|HTTPS| A
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "flowchart_clipped_labels",
            title: "Flowchart with long node and edge labels exercising clipping bounds",
            category: CorpusCaseCategory::ClippedLabels,
            language: "mermaid",
            source: "\
flowchart LR
  A[LongDeterministicNodeCaptionExceedingCompactViewportWidth] -->|LongDeterministicEdgeCaptionForClipCheck| B[End]
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "flowchart_stable_ordering",
            title: "Diamond DAG verifying deterministic rank and within-rank ordering",
            category: CorpusCaseCategory::StableOrdering,
            language: "mermaid",
            source: "\
flowchart TD
  N1[First] --> N2[Second]
  N1 --> N3[Third]
  N2 --> N4[Fourth]
  N3 --> N4
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "flowchart_disconnected_components",
            title: "Flowchart with three disconnected components including an isolated node",
            category: CorpusCaseCategory::DisconnectedComponents,
            language: "mermaid",
            source: "\
flowchart LR
  A1[Alpha One] --> A2[Alpha Two]
  B1[Beta One] --> B2[Beta Two]
  ISO[Isolated Node]
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "flowchart_rtl_labels",
            title: "Flowchart carrying right-to-left Arabic and Hebrew labels",
            category: CorpusCaseCategory::RtlLabels,
            language: "mermaid",
            source: "\
flowchart LR
  AR[مرحبا بالعالم] -->|رسالة| HE[שלום עולם]
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "flowchart_cyclic_feedback",
            title: "Cyclic flowchart with bounded feedback routing",
            category: CorpusCaseCategory::Cyclic,
            language: "mermaid",
            source: "\
flowchart LR
  A[Init] --> B[Validate]
  B -->|retry| A
  B -->|ok| C[Commit]
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "flowchart_markers_and_styles",
            title: "Flowchart with duplex arrows, circle endpoint, classDef, style, and linkStyle",
            category: CorpusCaseCategory::MarkersAndStyles,
            language: "mermaid",
            source: "\
flowchart LR
  A[Source] <-->|duplex| B[Sink]
  A --o C[Tap]
  classDef hot fill:#fde68a,stroke:#b45309,color:#1f2937
  class B hot
  linkStyle 0 stroke:#0f766e
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "sequence_basic",
            title: "Two-participant sequence diagram with solid and dashed messages",
            category: CorpusCaseCategory::Sequence,
            language: "mermaid",
            source: "\
sequenceDiagram
  Alice->>Bob: Ping
  Bob-->>Alice: Pong
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "state_composite",
            title: "Composite state diagram with start/end markers and nested transitions",
            category: CorpusCaseCategory::State,
            language: "mermaid",
            source: "\
stateDiagram-v2
  [*] --> Active
  state Active {
    Idle --> Running : start
  }
  Active --> [*]
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "er_cardinality",
            title: "Entity-relationship diagram with crow's-foot cardinality markers",
            category: CorpusCaseCategory::Er,
            language: "mermaid",
            source: "\
erDiagram
  CUSTOMER ||--o{ ORDER : places
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "kanban_unsupported_in_fallback",
            title: "Kanban board supported canonically and unsupported in Markdown fallback",
            category: CorpusCaseCategory::UnsupportedInFallback,
            language: "mermaid",
            source: "\
kanban
  todo[Todo]
    t1[Ship Corpus]
  done[Done]
    t2[Verify]
"
            .to_owned(),
            budget_override: None,
            expected_rejection: None,
        },
        CorpusCaseInput {
            id: "malformed_broken_init",
            title: "Malformed init directive rejected atomically without partial output",
            category: CorpusCaseCategory::Malformed,
            language: "mermaid",
            source: "\
%%{init: {broken json}%%
flowchart LR
  A --> B
"
            .to_owned(),
            budget_override: None,
            expected_rejection: Some(ExpectedRejection {
                kind: CorpusRejectionKind::MalformedInput,
                budget_resource: None,
            }),
        },
        CorpusCaseInput {
            id: "malformed_empty_flowchart",
            title: "Empty flowchart header rejected atomically without partial output",
            category: CorpusCaseCategory::Malformed,
            language: "mermaid",
            source: "flowchart LR\n".to_owned(),
            budget_override: None,
            expected_rejection: Some(ExpectedRejection {
                kind: CorpusRejectionKind::MalformedInput,
                budget_resource: None,
            }),
        },
        CorpusCaseInput {
            id: "oversized_node_budget",
            title: "261-node chain exceeding the pinned 256-node budget",
            category: CorpusCaseCategory::Oversized,
            language: "mermaid",
            source: oversized_nodes_src,
            budget_override: None,
            expected_rejection: Some(ExpectedRejection {
                kind: CorpusRejectionKind::BudgetExceeded,
                budget_resource: Some(BudgetResource::Nodes),
            }),
        },
        CorpusCaseInput {
            id: "oversized_command_budget",
            title: "Valid graph exceeding a tight 8-command display-list output budget",
            category: CorpusCaseCategory::Oversized,
            language: "mermaid",
            source: "\
flowchart LR
  A[One] --> B[Two]
  B --> C[Three]
  C --> D[Four]
"
            .to_owned(),
            budget_override: Some(DisplayListBudget {
                max_commands: 8,
                ..pinned_corpus_budget()
            }),
            expected_rejection: Some(ExpectedRejection {
                kind: CorpusRejectionKind::BudgetExceeded,
                budget_resource: Some(BudgetResource::Commands),
            }),
        },
    ]
}

/// Extract normalized semantic structure and geometry from one canonical `(ir, layout, list)` pass.
#[must_use]
pub fn extract_normalized_geometry(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    list: &DisplayList,
) -> ExpectedCaseGeometry {
    let origin_x = layout.bounds.x;
    let origin_y = layout.bounds.y;

    let mut node_group: BTreeMap<usize, usize> = BTreeMap::new();
    for (cluster_idx, cluster) in ir.clusters.iter().enumerate() {
        for member in &cluster.members {
            node_group.entry(member.0).or_insert(cluster_idx);
        }
    }

    let nodes: Vec<ExpectedNodeGeometry> = layout
        .nodes
        .iter()
        .map(|node_box| {
            let ir_node = ir.nodes.get(node_box.node_index);
            let label = ir_node
                .and_then(|n| n.label)
                .and_then(|id| ir.labels.get(id.0))
                .map_or_else(|| node_box.node_id.clone(), |l| l.text.clone());
            let shape = ir_node.map_or(NodeShape::Rect, |n| n.shape);
            ExpectedNodeGeometry {
                node_index: node_box.node_index,
                id: node_box.node_id.clone(),
                rtl_label: contains_rtl_codepoint(&label),
                label,
                shape,
                rank: node_box.rank,
                order: node_box.order,
                group_index: node_group.get(&node_box.node_index).copied(),
                bounds: NormalizedRect::from_raw(
                    node_box.bounds.x,
                    node_box.bounds.y,
                    node_box.bounds.width,
                    node_box.bounds.height,
                    origin_x,
                    origin_y,
                ),
            }
        })
        .collect();

    let groups: Vec<ExpectedGroupGeometry> = layout
        .clusters
        .iter()
        .map(|cluster_box| {
            let ir_cluster = ir.clusters.get(cluster_box.cluster_index);
            let title = cluster_box.title.clone().or_else(|| {
                ir_cluster
                    .and_then(|c| c.title)
                    .and_then(|id| ir.labels.get(id.0))
                    .map(|l| l.text.clone())
            });
            let member_node_ids = ir_cluster
                .map(|c| {
                    c.members
                        .iter()
                        .filter_map(|id| ir.nodes.get(id.0).map(|n| n.id.clone()))
                        .collect()
                })
                .unwrap_or_default();
            ExpectedGroupGeometry {
                cluster_index: cluster_box.cluster_index,
                title,
                member_node_ids,
                bounds: NormalizedRect::from_raw(
                    cluster_box.bounds.x,
                    cluster_box.bounds.y,
                    cluster_box.bounds.width,
                    cluster_box.bounds.height,
                    origin_x,
                    origin_y,
                ),
            }
        })
        .collect();

    let edges: Vec<ExpectedEdgeGeometry> = layout
        .edges
        .iter()
        .map(|edge_path| {
            let ir_edge = ir.edges.get(edge_path.edge_index);
            let from_id = ir_edge
                .and_then(|e| ir.resolve_endpoint_node(e.from))
                .and_then(|id| ir.nodes.get(id.0))
                .map_or_else(String::new, |n| n.id.clone());
            let to_id = ir_edge
                .and_then(|e| ir.resolve_endpoint_node(e.to))
                .and_then(|id| ir.nodes.get(id.0))
                .map_or_else(String::new, |n| n.id.clone());
            let label = ir_edge
                .and_then(|e| e.label)
                .and_then(|id| ir.labels.get(id.0))
                .map(|l| l.text.clone());
            let (marker_start, marker_end) = ir_edge
                .map(|e| edge_marker_kinds(e, edge_path.reversed))
                .map_or(
                    (DisplayMarkerKind::None, DisplayMarkerKind::None),
                    |(s, e)| (s.into(), e.into()),
                );
            let route = edge_path
                .points
                .iter()
                .map(|pt| NormalizedPoint::from_raw(pt.x, pt.y, origin_x, origin_y))
                .collect();
            ExpectedEdgeGeometry {
                edge_index: edge_path.edge_index,
                from_id,
                to_id,
                label,
                marker_start,
                marker_end,
                reversed: edge_path.reversed,
                route,
            }
        })
        .collect();

    let label_spans: Vec<ExpectedLabelSpan> = list
        .text_items()
        .filter_map(|item| match &item.command {
            DisplayCommand::DrawText {
                source,
                text,
                bounds,
                ..
            } => {
                let source_kind = match source {
                    DisplaySource::Diagram => String::from("diagram"),
                    DisplaySource::Node { id, index, .. } => {
                        format!("node:{}", id.as_deref().unwrap_or(&index.to_string()))
                    }
                    DisplaySource::Edge { index } => format!("edge:{index}"),
                    DisplaySource::Cluster { index, .. } => format!("cluster:{index}"),
                };
                Some(ExpectedLabelSpan {
                    source_kind,
                    rtl: contains_rtl_codepoint(text),
                    text: text.clone(),
                    bounds: NormalizedRect::from_raw(
                        bounds.x,
                        bounds.y,
                        bounds.width,
                        bounds.height,
                        origin_x,
                        origin_y,
                    ),
                })
            }
            _ => None,
        })
        .collect();

    ExpectedCaseGeometry {
        diagram_type: ir.diagram_type,
        direction: ir.direction,
        raw_origin: NormalizedPoint {
            x: round2(origin_x),
            y: round2(origin_y),
        },
        bounds: NormalizedRect::from_raw(
            layout.bounds.x,
            layout.bounds.y,
            layout.bounds.width,
            layout.bounds.height,
            origin_x,
            origin_y,
        ),
        nodes,
        groups,
        edges,
        label_spans,
        component_count: count_connected_components(ir, layout),
        has_cycle: layout.stats.cycle_count > 0
            || layout.stats.reversed_edges > 0
            || layout.edges.iter().any(|e| e.reversed),
        display_list_digest: list.digest_fnv1a64(),
    }
}

/// Compare observed normalized geometry against reviewed independent expectations.
///
/// Any drift in structure, ordering, bounds, routes, markers, label spans, or display-list digest
/// fails immediately with the exact first [`GeometryDivergence`].
pub fn verify_case_geometry(
    case_id: &str,
    expected: &ExpectedCaseGeometry,
    observed: &ExpectedCaseGeometry,
    tolerance: f32,
) -> Result<(), GeometryDivergence> {
    if expected.diagram_type != observed.diagram_type {
        return Err(div(
            case_id,
            "diagram_type",
            format!("{:?}", expected.diagram_type),
            format!("{:?}", observed.diagram_type),
        ));
    }
    if expected.direction != observed.direction {
        return Err(div(
            case_id,
            "direction",
            format!("{:?}", expected.direction),
            format!("{:?}", observed.direction),
        ));
    }
    compare_rect(
        case_id,
        "bounds",
        &expected.bounds,
        &observed.bounds,
        tolerance,
    )?;
    if expected.component_count != observed.component_count {
        return Err(div(
            case_id,
            "component_count",
            expected.component_count.to_string(),
            observed.component_count.to_string(),
        ));
    }
    if expected.has_cycle != observed.has_cycle {
        return Err(div(
            case_id,
            "has_cycle",
            expected.has_cycle.to_string(),
            observed.has_cycle.to_string(),
        ));
    }
    if expected.nodes.len() != observed.nodes.len() {
        return Err(div(
            case_id,
            "nodes.len",
            expected.nodes.len().to_string(),
            observed.nodes.len().to_string(),
        ));
    }
    for (idx, (exp, obs)) in expected.nodes.iter().zip(&observed.nodes).enumerate() {
        if exp.id != obs.id {
            return Err(div(
                case_id,
                &format!("nodes[{idx}].id"),
                exp.id.clone(),
                obs.id.clone(),
            ));
        }
        if exp.label != obs.label {
            return Err(div(
                case_id,
                &format!("nodes[{idx}].label"),
                exp.label.clone(),
                obs.label.clone(),
            ));
        }
        if exp.rtl_label != obs.rtl_label {
            return Err(div(
                case_id,
                &format!("nodes[{idx}].rtl_label"),
                exp.rtl_label.to_string(),
                obs.rtl_label.to_string(),
            ));
        }
        if exp.shape != obs.shape {
            return Err(div(
                case_id,
                &format!("nodes[{idx}].shape"),
                format!("{:?}", exp.shape),
                format!("{:?}", obs.shape),
            ));
        }
        if exp.rank != obs.rank || exp.order != obs.order {
            return Err(div(
                case_id,
                &format!("nodes[{idx}].rank_order"),
                format!("({},{})", exp.rank, exp.order),
                format!("({},{})", obs.rank, obs.order),
            ));
        }
        if exp.group_index != obs.group_index {
            return Err(div(
                case_id,
                &format!("nodes[{idx}].group_index"),
                format!("{:?}", exp.group_index),
                format!("{:?}", obs.group_index),
            ));
        }
        compare_rect(
            case_id,
            &format!("nodes[{idx}].bounds"),
            &exp.bounds,
            &obs.bounds,
            tolerance,
        )?;
    }

    if expected.groups.len() != observed.groups.len() {
        return Err(div(
            case_id,
            "groups.len",
            expected.groups.len().to_string(),
            observed.groups.len().to_string(),
        ));
    }
    for (idx, (exp, obs)) in expected.groups.iter().zip(&observed.groups).enumerate() {
        if exp.title != obs.title {
            return Err(div(
                case_id,
                &format!("groups[{idx}].title"),
                format!("{:?}", exp.title),
                format!("{:?}", obs.title),
            ));
        }
        if exp.member_node_ids != obs.member_node_ids {
            return Err(div(
                case_id,
                &format!("groups[{idx}].member_node_ids"),
                format!("{:?}", exp.member_node_ids),
                format!("{:?}", obs.member_node_ids),
            ));
        }
        compare_rect(
            case_id,
            &format!("groups[{idx}].bounds"),
            &exp.bounds,
            &obs.bounds,
            tolerance,
        )?;
    }

    if expected.edges.len() != observed.edges.len() {
        return Err(div(
            case_id,
            "edges.len",
            expected.edges.len().to_string(),
            observed.edges.len().to_string(),
        ));
    }
    for (idx, (exp, obs)) in expected.edges.iter().zip(&observed.edges).enumerate() {
        if exp.from_id != obs.from_id || exp.to_id != obs.to_id {
            return Err(div(
                case_id,
                &format!("edges[{idx}].endpoints"),
                format!("{}->{}", exp.from_id, exp.to_id),
                format!("{}->{}", obs.from_id, obs.to_id),
            ));
        }
        if exp.label != obs.label {
            return Err(div(
                case_id,
                &format!("edges[{idx}].label"),
                format!("{:?}", exp.label),
                format!("{:?}", obs.label),
            ));
        }
        if exp.marker_start != obs.marker_start || exp.marker_end != obs.marker_end {
            return Err(div(
                case_id,
                &format!("edges[{idx}].markers"),
                format!("({:?},{:?})", exp.marker_start, exp.marker_end),
                format!("({:?},{:?})", obs.marker_start, obs.marker_end),
            ));
        }
        if exp.reversed != obs.reversed {
            return Err(div(
                case_id,
                &format!("edges[{idx}].reversed"),
                exp.reversed.to_string(),
                obs.reversed.to_string(),
            ));
        }
        if exp.route.len() != obs.route.len() {
            return Err(div(
                case_id,
                &format!("edges[{idx}].route.len"),
                exp.route.len().to_string(),
                obs.route.len().to_string(),
            ));
        }
        for (pt_idx, (ep, op)) in exp.route.iter().zip(&obs.route).enumerate() {
            if (ep.x - op.x).abs() > tolerance || (ep.y - op.y).abs() > tolerance {
                return Err(div(
                    case_id,
                    &format!("edges[{idx}].route[{pt_idx}]"),
                    format!("({:.2},{:.2})", ep.x, ep.y),
                    format!("({:.2},{:.2})", op.x, op.y),
                ));
            }
        }
    }

    if expected.label_spans.len() != observed.label_spans.len() {
        return Err(div(
            case_id,
            "label_spans.len",
            expected.label_spans.len().to_string(),
            observed.label_spans.len().to_string(),
        ));
    }
    for (idx, (exp, obs)) in expected
        .label_spans
        .iter()
        .zip(&observed.label_spans)
        .enumerate()
    {
        if exp.source_kind != obs.source_kind || exp.text != obs.text || exp.rtl != obs.rtl {
            return Err(div(
                case_id,
                &format!("label_spans[{idx}]"),
                format!("{}::{:?}(rtl={})", exp.source_kind, exp.text, exp.rtl),
                format!("{}::{:?}(rtl={})", obs.source_kind, obs.text, obs.rtl),
            ));
        }
        compare_rect(
            case_id,
            &format!("label_spans[{idx}].bounds"),
            &exp.bounds,
            &obs.bounds,
            tolerance,
        )?;
    }

    if expected.display_list_digest != observed.display_list_digest {
        return Err(div(
            case_id,
            "display_list_digest",
            expected.display_list_digest.clone(),
            observed.display_list_digest.clone(),
        ));
    }

    Ok(())
}

/// Verify that a negative corpus case fails atomically with the reviewed rejection class.
pub fn verify_rejection(
    case_id: &str,
    expected: &ExpectedRejection,
    observed: Result<&DisplayList, &DisplayListError>,
) -> Result<(), GeometryDivergence> {
    match observed {
        Ok(list) => Err(div(
            case_id,
            "outcome",
            format!("Rejected({:?})", expected.kind),
            format!("Valid(commands={})", list.stats.command_count),
        )),
        Err(err) => {
            let (obs_kind, obs_resource) = match err {
                DisplayListError::MalformedInput { .. } => {
                    (CorpusRejectionKind::MalformedInput, None)
                }
                DisplayListError::BudgetExceeded { resource, .. } => {
                    (CorpusRejectionKind::BudgetExceeded, Some(*resource))
                }
                DisplayListError::InvalidGeometry { .. }
                | DisplayListError::InvalidConfig { .. } => {
                    (CorpusRejectionKind::InvalidGeometry, None)
                }
            };
            if obs_kind != expected.kind {
                return Err(div(
                    case_id,
                    "rejection.kind",
                    format!("{:?}", expected.kind),
                    format!("{obs_kind:?}"),
                ));
            }
            if expected.budget_resource.is_some() && expected.budget_resource != obs_resource {
                return Err(div(
                    case_id,
                    "rejection.budget_resource",
                    format!("{:?}", expected.budget_resource),
                    format!("{obs_resource:?}"),
                ));
            }
            Ok(())
        }
    }
}

/// Returns `true` if `text` contains any Hebrew, Arabic, Syriac, or Thaana RTL scalar.
#[must_use]
pub fn contains_rtl_codepoint(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x0590..=0x05FF | 0x0600..=0x06FF | 0x0700..=0x077F | 0x0780..=0x07BF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF
        )
    })
}

fn count_connected_components(ir: &MermaidDiagramIr, layout: &DiagramLayout) -> usize {
    let nodes: BTreeSet<usize> = layout.nodes.iter().map(|n| n.node_index).collect();
    if nodes.is_empty() {
        return 0;
    }
    let mut adj: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &idx in &nodes {
        adj.entry(idx).or_default();
    }
    for edge in &ir.edges {
        if let (Some(u), Some(v)) = (
            ir.resolve_endpoint_node(edge.from),
            ir.resolve_endpoint_node(edge.to),
        ) && nodes.contains(&u.0)
            && nodes.contains(&v.0)
        {
            adj.entry(u.0).or_default().push(v.0);
            adj.entry(v.0).or_default().push(u.0);
        }
    }
    let mut visited = BTreeSet::new();
    let mut components = 0_usize;
    for &start in &nodes {
        if !visited.insert(start) {
            continue;
        }
        components += 1;
        let mut queue = VecDeque::from([start]);
        while let Some(cur) = queue.pop_front() {
            if let Some(neighbors) = adj.get(&cur) {
                for &next in neighbors {
                    if visited.insert(next) {
                        queue.push_back(next);
                    }
                }
            }
        }
    }
    components
}

fn compare_rect(
    case_id: &str,
    field: &str,
    expected: &NormalizedRect,
    observed: &NormalizedRect,
    tolerance: f32,
) -> Result<(), GeometryDivergence> {
    if (expected.x - observed.x).abs() > tolerance
        || (expected.y - observed.y).abs() > tolerance
        || (expected.width - observed.width).abs() > tolerance
        || (expected.height - observed.height).abs() > tolerance
    {
        return Err(div(
            case_id,
            field,
            format!(
                "({:.2},{:.2},{:.2},{:.2})",
                expected.x, expected.y, expected.width, expected.height
            ),
            format!(
                "({:.2},{:.2},{:.2},{:.2})",
                observed.x, observed.y, observed.width, observed.height
            ),
        ));
    }
    Ok(())
}

fn div(case_id: &str, field: &str, expected: String, observed: String) -> GeometryDivergence {
    GeometryDivergence {
        case_id: case_id.to_owned(),
        field: field.to_owned(),
        expected,
        observed,
    }
}

#[inline]
fn round2(value: f32) -> f32 {
    let rounded = (value * 100.0).round() / 100.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}
