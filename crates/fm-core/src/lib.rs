#![forbid(unsafe_code)]

pub mod art;
pub mod canary;
pub mod cga;
pub mod constraints;
pub mod epoch;
pub mod evidence;
mod font_metrics;
pub mod leapfrog;
#[cfg(test)]
mod lens_tests;
pub mod mindmap;
pub mod quotient_filter;
pub mod reuse_proof;
pub mod succinct;

pub use constraints::{
    ConstraintCounterexample, ConstraintExample, ConstraintExamplePosition,
    ConstraintSynthesisResult, synthesize_order_constraints,
};
pub use evidence::{
    DecisionMode, EvidenceBundle, EvidenceLogEntry, EvidenceSummary, FallbackReason, FnxFeatures,
    FnxMode, PassFailReason, ProjectionMode, fnv1a_hex,
};
pub use font_metrics::{
    CharWidthClass, DiagnosticLevel, FontMetrics, FontMetricsConfig, FontMetricsDiagnostic,
    FontPreset, is_east_asian_wide,
};

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

pub use franken_kernel::{Budget, Cx, DecisionId, NoCaps, PolicyId, SchemaVersion, TraceId};
pub use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

// ── Fast hash collections for internal graph IDs ─────────────────────
//
// NodeId and EdgeId are sequential integers assigned by the parser. We use
// FxHash (multiply-shift) instead of SipHash since HashDoS is not a concern
// for internally-generated keys. This yields ~7-10x faster hash throughput.

/// A `HashMap` optimised for [`IrNodeId`] keys (FxHash).
pub type NodeMap<V> = FxHashMap<IrNodeId, V>;

/// A `HashSet` optimised for [`IrNodeId`] values (FxHash).
pub type NodeSet = FxHashSet<IrNodeId>;

/// A `HashMap` optimised for `usize` edge-index keys (FxHash).
pub type EdgeMap<V> = FxHashMap<usize, V>;

pub const MERMAID_SCHEMA_VERSION: SchemaVersion = SchemaVersion::new(1, 0, 0);

#[must_use]
pub fn mermaid_layout_guard_policy_id() -> PolicyId {
    PolicyId::new("fm.layout.guard", 1)
}

#[must_use]
pub fn mermaid_root_cx(trace_id: TraceId, budget_ms: u64) -> Cx<'static, NoCaps> {
    Cx::new(trace_id, Budget::new(budget_ms), NoCaps)
}

#[must_use]
pub fn mermaid_trace_id(surface: &str, source: &str) -> TraceId {
    TraceId::from_raw(stable_u128_hash("trace", &[surface, source]))
}

#[must_use]
pub fn mermaid_decision_id(
    trace_id: TraceId,
    policy_id: &PolicyId,
    phase: &str,
    detail: &str,
) -> DecisionId {
    let trace = trace_id.to_string();
    let version = policy_id.version().to_string();
    DecisionId::from_raw(stable_u128_hash(
        "decision",
        &[&trace, policy_id.name(), &version, phase, detail],
    ))
}

fn stable_u128_hash(domain: &str, parts: &[&str]) -> u128 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;

    let mut upper = OFFSET_BASIS;
    let mut lower = OFFSET_BASIS;
    for &byte in b"upper" {
        upper ^= u64::from(byte);
        upper = upper.wrapping_mul(PRIME);
    }
    for &byte in b"lower" {
        lower ^= u64::from(byte);
        lower = lower.wrapping_mul(PRIME);
    }

    let mut update_both = |s: &str| {
        for &byte in s.as_bytes() {
            let byte = u64::from(byte);
            upper ^= byte;
            upper = upper.wrapping_mul(PRIME);
            lower ^= byte;
            lower = lower.wrapping_mul(PRIME);
        }
    };

    update_both(domain);
    for part in parts {
        update_both(part);
    }

    (u128::from(upper) << 64) | u128::from(lower)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidObservabilityIds {
    pub trace_id: TraceId,
    pub decision_id: DecisionId,
    pub policy_id: PolicyId,
    #[serde(with = "schema_version_semver")]
    pub schema_version: SchemaVersion,
}

impl Default for MermaidObservabilityIds {
    fn default() -> Self {
        Self {
            trace_id: TraceId::from_raw(0),
            decision_id: DecisionId::from_raw(0),
            policy_id: mermaid_layout_guard_policy_id(),
            schema_version: MERMAID_SCHEMA_VERSION,
        }
    }
}

#[must_use]
pub fn mermaid_layout_guard_observability(
    surface: &str,
    source: &str,
    selected_algorithm: &str,
    budget_ms: u64,
) -> (Cx<'static, NoCaps>, MermaidObservabilityIds) {
    let trace_id = mermaid_trace_id(surface, source);
    let cx = mermaid_root_cx(trace_id, budget_ms);
    let policy_id = mermaid_layout_guard_policy_id();
    let cx_trace_id = cx.trace_id();
    let decision_id =
        mermaid_decision_id(cx_trace_id, &policy_id, "layout.guard", selected_algorithm);
    (
        cx,
        MermaidObservabilityIds {
            trace_id: cx_trace_id,
            decision_id,
            policy_id,
            schema_version: MERMAID_SCHEMA_VERSION,
        },
    )
}

/// A source position. Line/column/byte are stored as `u32` (max ~4.3 B) rather than
/// `usize`: no realistic Mermaid source approaches 4 GiB, and halving this struct
/// (24 → 12 B) halves every [`Span`] (48 → 24 B) — the single largest field on both
/// `IrNode` and `IrEdge`, present on every node/edge on the hot parse path.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Position {
    pub line: u32,
    pub col: u32,
    pub byte: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Span {
    pub start: Position,
    pub end: Position,
}

impl Span {
    #[must_use]
    pub const fn new(start: Position, end: Position) -> Self {
        Self { start, end }
    }

    #[must_use]
    pub fn at_line(line: usize, line_len: usize) -> Self {
        let line = u32::try_from(line).unwrap_or(u32::MAX);
        let start = Position {
            line,
            col: 1,
            byte: 0,
        };
        let end = Position {
            line,
            col: u32::try_from(line_len).unwrap_or(u32::MAX).max(1),
            byte: 0,
        };
        Self::new(start, end)
    }

    #[must_use]
    pub const fn is_unknown(self) -> bool {
        self.start.line == 0
            && self.start.col == 0
            && self.start.byte == 0
            && self.end.line == 0
            && self.end.col == 0
            && self.end.byte == 0
    }

    #[must_use]
    pub fn compact_display(self) -> String {
        format!(
            "{}:{}-{}:{}@{}-{}",
            self.start.line,
            self.start.col,
            self.end.line,
            self.end.col,
            self.start.byte,
            self.end.byte
        )
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidErrorCode {
    #[default]
    Parse,
    Validation,
    Unsupported,
}

impl MermaidErrorCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parse => "mermaid/error/parse",
            Self::Validation => "mermaid/error/validation",
            Self::Unsupported => "mermaid/error/unsupported",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Error, PartialEq, Eq)]
pub enum MermaidError {
    #[error("{message}")]
    Parse {
        message: String,
        span: Span,
        expected: Vec<String>,
    },
    #[error("{message}")]
    Validation { message: String, span: Span },
    #[error("{message}")]
    Unsupported { message: String, span: Span },
}

impl MermaidError {
    #[must_use]
    pub const fn code(&self) -> MermaidErrorCode {
        match self {
            Self::Parse { .. } => MermaidErrorCode::Parse,
            Self::Validation { .. } => MermaidErrorCode::Validation,
            Self::Unsupported { .. } => MermaidErrorCode::Unsupported,
        }
    }

    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::Parse { span, .. }
            | Self::Validation { span, .. }
            | Self::Unsupported { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidWarningCode {
    #[default]
    ParseRecovery,
    UnsupportedStyle,
    UnsupportedLink,
    UnsupportedFeature,
}

impl MermaidWarningCode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ParseRecovery => "mermaid/warn/parse-recovery",
            Self::UnsupportedStyle => "mermaid/warn/unsupported-style",
            Self::UnsupportedLink => "mermaid/warn/unsupported-link",
            Self::UnsupportedFeature => "mermaid/warn/unsupported-feature",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidWarning {
    pub code: MermaidWarningCode,
    pub message: String,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum DiagramType {
    Flowchart,
    Sequence,
    State,
    Gantt,
    Class,
    Er,
    Mindmap,
    Pie,
    GitGraph,
    Journey,
    Requirement,
    Timeline,
    QuadrantChart,
    Sankey,
    XyChart,
    BlockBeta,
    PacketBeta,
    ArchitectureBeta,
    C4Context,
    C4Container,
    C4Component,
    C4Dynamic,
    C4Deployment,
    Kanban,
    Treemap,
    Radar,
    Info,
    /// mermaid's `ishikawa` (fishbone / cause-and-effect) diagram: an indentation tree whose first
    /// line is the EFFECT (the fish head) and whose deeper lines are causes and sub-causes.
    Ishikawa,
    /// mermaid's `treeView-beta`: a file-explorer style indented tree of quoted names under an
    /// implicit `/` root.
    TreeView,
    /// mermaid's `venn-beta`: sets drawn as area-proportional circles, the regions where they
    /// overlap, and text placed inside a region.
    Venn,
    /// mermaid's `wardley-beta`: a Wardley map — components placed by evolution (x) and
    /// visibility (y), their value-chain links, evolution trends, pipelines and annotations.
    Wardley,
    /// mermaid's `eventmodeling`: numbered timeframes (UI, command, event, read model,
    /// processor) laid out left to right in type swimlanes, with the flow between them.
    EventModeling,
    #[default]
    Unknown,
}

impl DiagramType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flowchart => "flowchart",
            Self::Sequence => "sequence",
            Self::State => "state",
            Self::Gantt => "gantt",
            Self::Class => "class",
            Self::Er => "er",
            Self::Mindmap => "mindmap",
            Self::Pie => "pie",
            Self::GitGraph => "gitGraph",
            Self::Journey => "journey",
            Self::Requirement => "requirementDiagram",
            Self::Timeline => "timeline",
            Self::QuadrantChart => "quadrantChart",
            Self::Sankey => "sankey",
            Self::XyChart => "xyChart",
            Self::BlockBeta => "block-beta",
            Self::PacketBeta => "packet-beta",
            Self::ArchitectureBeta => "architecture-beta",
            Self::C4Context => "C4Context",
            Self::C4Container => "C4Container",
            Self::C4Component => "C4Component",
            Self::C4Dynamic => "C4Dynamic",
            Self::C4Deployment => "C4Deployment",
            Self::Kanban => "kanban",
            Self::Treemap => "treemap",
            Self::Radar => "radar-beta",
            Self::Info => "info",
            Self::Ishikawa => "ishikawa",
            Self::TreeView => "treeView-beta",
            Self::Venn => "venn-beta",
            Self::Wardley => "wardley-beta",
            Self::EventModeling => "eventmodeling",
            Self::Unknown => "unknown",
        }
    }

    /// The `aria-roledescription` a screen reader announces for this diagram type (bd-6odk2).
    ///
    /// ⚠️ MEASURED FROM THE PINNED 11.15.0 BUNDLE, NOT DERIVED FROM [`Self::as_str`]. All 23
    /// families were read out of a Chromium render, and six of them disagree with our own spelling:
    /// flowchart is `flowchart-v2`, state is `stateDiagram`, block-beta is `block`, packet-beta is
    /// `packet`, architecture-beta is `architecture`, radar-beta is `radar`, and every C4 variant
    /// collapses to `c4`. Deriving this from `as_str()` would have produced six wrong announcements
    /// that no rendering test could see.
    #[must_use]
    pub const fn aria_roledescription(self) -> &'static str {
        match self {
            Self::Flowchart => "flowchart-v2",
            Self::Sequence => "sequence",
            Self::Class => "class",
            Self::State => "stateDiagram",
            Self::Er => "er",
            Self::Gantt => "gantt",
            Self::Pie => "pie",
            Self::Journey => "journey",
            Self::Mindmap => "mindmap",
            Self::Timeline => "timeline",
            Self::QuadrantChart => "quadrantChart",
            Self::Requirement => "requirement",
            Self::Sankey => "sankey",
            Self::XyChart => "xychart",
            Self::BlockBeta => "block",
            Self::PacketBeta => "packet",
            Self::ArchitectureBeta => "architecture",
            Self::Kanban => "kanban",
            // Every C4 variant announces as one family upstream, which is the honest answer: they
            // are one notation at different zoom levels, not five diagram types.
            Self::C4Context
            | Self::C4Container
            | Self::C4Component
            | Self::C4Dynamic
            | Self::C4Deployment => "c4",
            Self::Treemap => "treemap",
            Self::Radar => "radar",
            Self::Info => "info",
            Self::Ishikawa => "ishikawa",
            Self::TreeView => "treeView",
            Self::Venn => "venn",
            Self::Wardley => "wardley",
            Self::EventModeling => "eventmodeling",
            Self::GitGraph => "gitGraph",
            // Nothing upstream to match; the generic term is better than a guess at a family name.
            Self::Unknown => "diagram",
        }
    }

    #[must_use]
    pub const fn support_level(self) -> MermaidSupportLevel {
        match self {
            Self::Flowchart
            | Self::Class
            | Self::State
            | Self::Er
            | Self::Gantt
            | Self::Journey
            | Self::Mindmap
            | Self::Timeline
            | Self::QuadrantChart
            | Self::Requirement
            | Self::GitGraph
            | Self::BlockBeta
            | Self::PacketBeta
            | Self::Sankey
            | Self::ArchitectureBeta
            | Self::C4Context
            | Self::C4Container
            | Self::C4Component
            | Self::C4Dynamic
            | Self::C4Deployment
            | Self::Pie
            | Self::XyChart
            | Self::Kanban
            | Self::Treemap
            | Self::Radar
            | Self::Info
            | Self::Ishikawa
            | Self::TreeView
            | Self::Venn
            | Self::Wardley
            | Self::EventModeling => MermaidSupportLevel::Supported,
            Self::Sequence => MermaidSupportLevel::Partial,
            Self::Unknown => MermaidSupportLevel::Unsupported,
        }
    }

    #[must_use]
    pub const fn support_label(self) -> &'static str {
        match self {
            Self::Flowchart
            | Self::Class
            | Self::State
            | Self::Er
            | Self::Gantt
            | Self::Journey
            | Self::Mindmap
            | Self::Timeline
            | Self::QuadrantChart
            | Self::Requirement
            | Self::GitGraph
            | Self::BlockBeta
            | Self::PacketBeta
            | Self::Sankey
            | Self::ArchitectureBeta
            | Self::C4Context
            | Self::C4Container
            | Self::C4Component
            | Self::C4Dynamic
            | Self::C4Deployment
            | Self::Pie
            | Self::XyChart
            | Self::Kanban
            | Self::Treemap
            | Self::Radar
            | Self::Info
            | Self::Ishikawa
            | Self::TreeView
            | Self::Venn
            | Self::Wardley
            | Self::EventModeling => "full",
            Self::Sequence => "partial",
            Self::Unknown => "unknown",
        }
    }
    /// Parity standing versus the FrankenTUI extraction reference
    /// (docs/planning/FEATURE_PARITY.md). This is a DIFFERENT AXIS from
    /// [`Self::support_level`]: a family can be fully `Supported` at runtime while still
    /// `Partial` on parity (a documented reference behavior is not yet reproduced). The
    /// axes are distinct on purpose — collapsing them is what made the README say
    /// "Implemented" while FEATURE_PARITY said "Partial" for the same family. Pinned
    /// per family by
    /// `tests::diagram_type_parity_levels_match_pinned_expectations`; flipping a level
    /// must update that pin and the generated parity table in the same commit.
    #[must_use]
    pub const fn parity_level(self) -> MermaidParityLevel {
        match self {
            Self::Treemap
            | Self::Radar
            | Self::Info
            | Self::Ishikawa
            | Self::TreeView
            | Self::Venn
            | Self::Wardley
            | Self::EventModeling => MermaidParityLevel::NotApplicable,
            Self::Unknown => MermaidParityLevel::Missing,
            // Every reference-defined family currently adjudicates Partial (see the
            // generated table in FEATURE_PARITY.md for the per-family evidence notes).
            _ => MermaidParityLevel::Partial,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidSupportLevel {
    #[default]
    Supported,
    Partial,
    Unsupported,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MermaidParseMode {
    Strict,
    #[default]
    Compat,
    Recover,
}

impl MermaidParseMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Compat => "compat",
            Self::Recover => "recover",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityStatus {
    Implemented,
    Partial,
    Experimental,
    Planned,
    Unsupported,
}

impl CapabilityStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implemented => "implemented",
            Self::Partial => "partial",
            Self::Experimental => "experimental",
            Self::Planned => "planned",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapabilityEvidence {
    pub kind: String,
    pub reference: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapabilityClaim {
    pub id: String,
    pub category: String,
    pub title: String,
    pub status: CapabilityStatus,
    pub advertised_in: Vec<String>,
    pub code_paths: Vec<String>,
    pub evidence: Vec<CapabilityEvidence>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapabilityMatrix {
    #[serde(with = "schema_version_semver")]
    pub schema_version: SchemaVersion,
    pub project: String,
    pub status_counts: BTreeMap<String, usize>,
    pub claims: Vec<CapabilityClaim>,
    /// Per-family × per-surface semantic support cells (bd-5k51.1).
    ///
    /// Empty unless a caller with access to the full pipeline (fm-cli, the release gauntlet)
    /// fills it: fm-core only defines the contract. `skip_serializing_if` keeps the
    /// fm-core-only emitters (`update_evidence.rs`, this crate's tests) byte-compatible with
    /// the artifact they wrote before the field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub support_cells: Vec<SupportCell>,
}

/// One family × one delivery surface, as a PROMOTION LADDER rung rather than a boolean
/// (bd-5k51.1). The rungs are ordered: a cell reaches a tier only by satisfying every tier
/// below it, and the `reasons` name exactly which gate it stopped at.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum SupportTier {
    /// The family does not render on this surface, or renders empty.
    Unsupported,
    /// Renders non-empty output. A no-throw smoke: NEVER promotes a public claim alone.
    Breadth,
    /// Output is deterministic across repeats and carries the fixture's IR content
    /// (nodes, edges, labels). In-process evidence only.
    Structural,
    /// A cross-engine semantic oracle (pinned mermaid-js, semantic normalization) agrees
    /// with the output. Requires ingested oracle results; an in-process run cannot grant it.
    Semantic,
    /// Semantic agreement plus per-element accessible names covering the diagram's elements.
    VisualA11y,
    /// Visual/a11y fidelity plus a clean diagnostic record on the well-formed fixture and a
    /// handled, explicitly diagnosed malformed negative case.
    Production,
}

impl SupportTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::Breadth => "breadth",
            Self::Structural => "structural",
            Self::Semantic => "semantic",
            Self::VisualA11y => "visual_a11y",
            Self::Production => "production",
        }
    }
}

/// What the fixture put into the pipeline and what came out, counted the same way on every
/// family so a cell can be compared to its siblings without re-running anything.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportCensus {
    pub nodes: usize,
    pub edges: usize,
    /// Text-bearing output units on the measured surface: `<text>` elements (SVG/WASM),
    /// `FillText` operations (Canvas), text-bearing lines (terminal).
    pub text_runs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportDiagnostics {
    pub errors: usize,
    pub warnings: usize,
}

/// The malformed-negative case for one cell: the fixture plus a deliberately malformed
/// construct must not panic, must not silently lose the malformation, and the counts here
/// are the record of what it did instead.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportNegativeCase {
    pub handled: bool,
    pub diagnostics: SupportDiagnostics,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportCell {
    /// `DiagramType::as_str()`.
    pub family: String,
    /// `svg` | `terminal` | `canvas` | `wasm`.
    pub surface: String,
    pub tier: SupportTier,
    /// Why the cell sits at `tier` and not one rung higher — or, for `Unsupported`, why it
    /// does not render at all. Every cap names its gate; a cell with an empty `reasons` at a
    /// capped tier is a bug in the emitter.
    pub reasons: Vec<String>,
    /// Ids of the EXISTING guards this cell binds to (golden semantic guard, cross-engine
    /// oracle corpus item, cross-renderer agreement test). No cell invents a new oracle.
    pub evidence_ids: Vec<String>,
    pub fixture: Option<String>,
    pub fixture_sha256: Option<String>,
    pub output_sha256: Option<String>,
    pub census: Option<SupportCensus>,
    pub determinism_repeat_identical: Option<bool>,
    pub diagnostics: Option<SupportDiagnostics>,
    /// Count of per-element accessible names (`<title>`/`aria-label` on SVG; `FillText`
    /// carrying a non-empty label on Canvas). `None` where the surface has no notion of one.
    pub a11y_named_elements: Option<usize>,
    pub negative_case: Option<SupportNegativeCase>,
}

/// The emitted support matrix: which revision measured it, and the 24 × 4 cells.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupportMatrix {
    /// Git revision the measurement ran against, or `unknown` when the caller did not stamp
    /// one. A consumer that makes a public claim from a cell MUST refuse `unknown`.
    pub source_rev: String,
    pub cells: Vec<SupportCell>,
}

#[must_use]
pub fn capability_matrix() -> CapabilityMatrix {
    let mut claims = documented_diagram_type_claims();
    claims.extend(surface_capability_claims());

    let mut status_counts = BTreeMap::new();
    for claim in &claims {
        *status_counts
            .entry(claim.status.as_str().to_string())
            .or_insert(0) += 1;
    }

    CapabilityMatrix {
        schema_version: MERMAID_SCHEMA_VERSION,
        project: String::from("frankenmermaid"),
        status_counts,
        claims,
        support_cells: Vec::new(),
    }
}

/// Returns the capability matrix as a pretty-printed JSON string.
///
/// # Errors
///
/// Returns a `serde_json::Error` if the internal capability matrix fails to serialize.
pub fn capability_matrix_json_pretty() -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(&capability_matrix())
}

#[must_use]
pub fn capability_readme_supported_diagram_types_markdown() -> String {
    let mut lines = vec![
        String::from("| Diagram Type | Runtime Status |"),
        String::from("|--------------|----------------|"),
    ];

    for diagram_type in documented_diagram_types() {
        let status = match diagram_type.support_level() {
            MermaidSupportLevel::Supported => CapabilityStatus::Implemented,
            MermaidSupportLevel::Partial => CapabilityStatus::Partial,
            MermaidSupportLevel::Unsupported => CapabilityStatus::Unsupported,
        };
        lines.push(format!(
            "| `{}` | {} |",
            diagram_type.as_str(),
            capability_status_label(status)
        ));
    }

    lines.join("\n")
}

#[must_use]
pub fn capability_readme_surface_markdown() -> String {
    let matrix = capability_matrix();
    let mut lines = vec![
        String::from("| Surface | Status | Evidence |"),
        String::from("|---------|--------|----------|"),
    ];

    for claim in matrix
        .claims
        .iter()
        .filter(|claim| claim.category == "surface")
    {
        lines.push(format!(
            "| {} | {} | {} evidence refs |",
            claim.title,
            capability_status_label(claim.status),
            claim.evidence.len()
        ));
    }

    lines.join("\n")
}

const fn capability_status_label(status: CapabilityStatus) -> &'static str {
    match status {
        CapabilityStatus::Implemented => "Implemented",
        CapabilityStatus::Partial => "Partial",
        CapabilityStatus::Experimental => "Experimental",
        CapabilityStatus::Planned => "Planned",
        CapabilityStatus::Unsupported => "Unsupported",
    }
}

fn documented_diagram_type_claims() -> Vec<CapabilityClaim> {
    documented_diagram_types()
        .iter()
        .map(|diagram_type| CapabilityClaim {
            id: format!("diagram-type/{}", diagram_type.as_str()),
            category: String::from("diagram_type"),
            title: format!("Support {} diagrams", diagram_type.as_str()),
            status: match diagram_type.support_level() {
                MermaidSupportLevel::Supported => CapabilityStatus::Implemented,
                MermaidSupportLevel::Partial => CapabilityStatus::Partial,
                MermaidSupportLevel::Unsupported => CapabilityStatus::Unsupported,
            },
            advertised_in: vec![String::from("README.md#supported-diagram-types")],
            code_paths: vec![
                String::from("crates/fm-core/src/lib.rs::DiagramType"),
                String::from("crates/fm-parser/src/lib.rs::detect_type_with_confidence"),
            ],
            evidence: vec![
                CapabilityEvidence {
                    kind: String::from("code_path"),
                    reference: String::from("crates/fm-core/src/lib.rs::DiagramType::support_level"),
                    note: Some(String::from("Source-of-truth support taxonomy")),
                },
                CapabilityEvidence {
                    kind: String::from("test"),
                    reference: String::from(
                        "crates/fm-core/src/lib.rs::tests::diagram_type_support_contract_matches_surface_expectations",
                    ),
                    note: Some(String::from("Verifies advertised support level mapping")),
                },
            ],
            notes: vec![format!(
                "README advertises this family; current code marks it as {} capability",
                diagram_type.support_label()
            )],
        })
        .collect()
}

/// Parity standing versus the FrankenTUI extraction reference. This is a DIFFERENT AXIS
/// from [`MermaidSupportLevel`]: runtime status says whether a family parses, lays out,
/// and renders here; parity says how completely it reproduces the reference's documented
/// behavior. Collapsing the two axes is what made the README say "Implemented" while
/// docs/planning/FEATURE_PARITY.md said "Partial" for the same family — both were true,
/// on axes nobody had named. Never map one axis onto the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MermaidParityLevel {
    /// Reproduces the reference's documented behavior for the family.
    Complete,
    /// A meaningful subset is implemented; documented gaps remain.
    Partial,
    /// Detected or acknowledged, routed through generic/fallback behavior.
    Fallback,
    /// No meaningful implementation yet.
    Missing,
    /// The FrankenTUI reference has no such family (our newer additions), so parity is
    /// undefined rather than unproven.
    NotApplicable,
}

impl MermaidParityLevel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "Complete",
            Self::Partial => "Partial",
            Self::Fallback => "Fallback",
            Self::Missing => "Missing",
            Self::NotApplicable => "N/A",
        }
    }
}

/// One family's public-capability row: the single machine-readable schema behind the
/// generated parity table in docs/planning/FEATURE_PARITY.md. The layout spelling is an
/// fm-layout `LayoutAlgorithm::as_str` (or `auto`); the workspace integration test
/// cross-checks every spelling against the real enum so a rename cannot silently strand a
/// row. `runtime` is stored rather than derived so bridge rows without a
/// [`DiagramType`] can carry one; when `diagram_type` is `Some`, a test pins
/// `runtime == diagram_type.support_level()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FamilyParityRow {
    /// Public family spelling as the README table prints it.
    pub family: &'static str,
    /// The family this row adjudicates, when it is a first-class Mermaid family.
    pub diagram_type: Option<DiagramType>,
    pub detection: bool,
    pub dedicated_parser: bool,
    pub layout: &'static str,
    pub svg_render: bool,
    pub runtime: MermaidSupportLevel,
    pub parity: MermaidParityLevel,
    pub notes: &'static str,
}

/// The adjudicated parity standing of every documented family, carried verbatim from the
/// hand-maintained FEATURE_PARITY table it replaces. Flipping a level here is a parity
/// claim and must land together with its evidence and the pinned expectation test.
#[must_use]
pub const fn family_parity_rows() -> &'static [FamilyParityRow] {
    const ROWS: &[FamilyParityRow] = &[
        FamilyParityRow {
            family: "flowchart",
            diagram_type: Some(DiagramType::Flowchart),
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Most advanced path; recursive document AST, edge bundling, layout constraints",
        },
        FamilyParityRow {
            family: "sequence",
            diagram_type: Some(DiagramType::Sequence),
            detection: true,
            dedicated_parser: true,
            layout: "sequence",
            svg_render: true,
            runtime: MermaidSupportLevel::Partial,
            parity: MermaidParityLevel::Partial,
            notes: "Participants, messages, notes, fragments (loop/alt/par/opt/critical/break), activations, lifecycle events, participant groups",
        },
        FamilyParityRow {
            family: "class",
            diagram_type: Some(DiagramType::Class),
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Members, inheritance, stereotypes, generics, compartment rendering",
        },
        FamilyParityRow {
            family: "state",
            diagram_type: Some(DiagramType::State),
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Transitions, composites, fork/join, history states, choice",
        },
        FamilyParityRow {
            family: "er",
            diagram_type: Some(DiagramType::Er),
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Entity attributes with PK/FK/UK, crow's-foot cardinality markers (bd-b1sy2)",
        },
        FamilyParityRow {
            family: "requirementDiagram",
            diagram_type: Some(DiagramType::Requirement),
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Requirement types, id/text/risk/verifyMethod metadata extraction",
        },
        FamilyParityRow {
            family: "mindmap",
            diagram_type: Some(DiagramType::Mindmap),
            detection: true,
            dedicated_parser: true,
            layout: "radial",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Indentation-based hierarchy, node shapes",
        },
        FamilyParityRow {
            family: "journey",
            diagram_type: Some(DiagramType::Journey),
            detection: true,
            dedicated_parser: true,
            layout: "kanban",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Steps, sections",
        },
        FamilyParityRow {
            family: "timeline",
            diagram_type: Some(DiagramType::Timeline),
            detection: true,
            dedicated_parser: true,
            layout: "timeline",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Periods with events",
        },
        FamilyParityRow {
            family: "packet-beta",
            diagram_type: Some(DiagramType::PacketBeta),
            detection: true,
            dedicated_parser: true,
            layout: "packet",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Field parsing, grid-based layout",
        },
        FamilyParityRow {
            family: "gantt",
            diagram_type: Some(DiagramType::Gantt),
            detection: true,
            dedicated_parser: true,
            layout: "gantt",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Tasks, sections, durations, task types, date metadata",
        },
        FamilyParityRow {
            family: "pie",
            diagram_type: Some(DiagramType::Pie),
            detection: true,
            dedicated_parser: true,
            layout: "pie",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Slice values, title, showData, wedge SVG rendering with accent colors",
        },
        FamilyParityRow {
            family: "quadrantChart",
            diagram_type: Some(DiagramType::QuadrantChart),
            detection: true,
            dedicated_parser: true,
            layout: "quadrant",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Axis labels, quadrant labels, data points with [0,1] coords, scatter SVG",
        },
        FamilyParityRow {
            family: "gitGraph",
            diagram_type: Some(DiagramType::GitGraph),
            detection: true,
            dedicated_parser: true,
            layout: "gitgraph",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Commits, branches, merges, cherry-pick, lane-based layout",
        },
        FamilyParityRow {
            family: "sankey",
            diagram_type: Some(DiagramType::Sankey),
            detection: true,
            dedicated_parser: true,
            layout: "sankey",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Dedicated parser and flow-preserving layout; fixture-backed FrankenTUI conformance for link rows",
        },
        FamilyParityRow {
            family: "xyChart",
            diagram_type: Some(DiagramType::XyChart),
            detection: true,
            dedicated_parser: true,
            layout: "xychart",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Axis/series metadata, bar/line/area rendering; fixture-backed FrankenTUI conformance for axes + named series",
        },
        FamilyParityRow {
            family: "block-beta",
            diagram_type: Some(DiagramType::BlockBeta),
            detection: true,
            dedicated_parser: true,
            layout: "grid",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Column spanning, space blocks, group nesting; fixture-backed FrankenTUI conformance for nested structure",
        },
        FamilyParityRow {
            family: "architecture-beta",
            diagram_type: Some(DiagramType::ArchitectureBeta),
            detection: true,
            dedicated_parser: true,
            layout: "architecture",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Groups, services, junctions, icon classes; the dedicated architecture algorithm engages when an edge declares a side, otherwise the general selector runs (bd-zce4)",
        },
        FamilyParityRow {
            family: "C4 (all five variants)",
            diagram_type: Some(DiagramType::C4Context),
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Boundary detection, C4 node metadata; one notation at five zoom levels; routes through the general graph selector",
        },
        FamilyParityRow {
            family: "kanban",
            diagram_type: Some(DiagramType::Kanban),
            detection: true,
            dedicated_parser: true,
            layout: "kanban",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Columns and cards via clusters",
        },
        FamilyParityRow {
            family: "DOT bridge",
            diagram_type: None,
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::Partial,
            notes: "Graphviz DOT format to shared IR",
        },
        FamilyParityRow {
            family: "treemap",
            diagram_type: Some(DiagramType::Treemap),
            detection: true,
            dedicated_parser: true,
            layout: "treemap",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Squarified treemap; new family with no FrankenTUI reference counterpart (bd-dw450 certified terminal/canvas/WebGPU draw)",
        },
        FamilyParityRow {
            family: "radar-beta",
            diagram_type: Some(DiagramType::Radar),
            detection: true,
            dedicated_parser: true,
            layout: "radar",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Polar layout with cardinal-spline wedges; new family with no FrankenTUI reference counterpart (bd-sk4dv)",
        },
        FamilyParityRow {
            family: "info",
            diagram_type: Some(DiagramType::Info),
            detection: true,
            dedicated_parser: true,
            layout: "auto",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Title banner; routes through the general graph selector",
        },
        FamilyParityRow {
            family: "ishikawa",
            diagram_type: Some(DiagramType::Ishikawa),
            detection: true,
            dedicated_parser: true,
            layout: "ishikawa",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Fishbone cause-and-effect: effect head, alternating cause bones, nested sub-causes; new family with no FrankenTUI reference counterpart",
        },
        FamilyParityRow {
            family: "treeView-beta",
            diagram_type: Some(DiagramType::TreeView),
            detection: true,
            dedicated_parser: true,
            layout: "treeview",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Indented file-explorer tree under an implicit `/` root with trunk-and-elbow connectors; new family with no FrankenTUI reference counterpart",
        },
        FamilyParityRow {
            family: "venn-beta",
            diagram_type: Some(DiagramType::Venn),
            detection: true,
            dedicated_parser: true,
            layout: "venn",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Area-proportional set circles placed from pairwise overlaps, region labels at the point of largest margin, text grids, set styles; new family with no FrankenTUI reference counterpart",
        },
        FamilyParityRow {
            family: "wardley-beta",
            diagram_type: Some(DiagramType::Wardley),
            detection: true,
            dedicated_parser: true,
            layout: "wardley",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Evolution × visibility map with stage dividers, anchors, components, sourcing rings, inertia, links with flows, trends, pipelines, notes, annotations and (de)accelerators; new family with no FrankenTUI reference counterpart",
        },
        FamilyParityRow {
            family: "eventmodeling",
            diagram_type: Some(DiagramType::EventModeling),
            detection: true,
            dedicated_parser: true,
            layout: "eventmodeling",
            svg_render: true,
            runtime: MermaidSupportLevel::Supported,
            parity: MermaidParityLevel::NotApplicable,
            notes: "Timeframes in type swimlanes (namespaced lanes included), staircase placement, explicit and implied flow arrows, inline and referenced data rendered under bold names; new family with no FrankenTUI reference counterpart",
        },
    ];
    ROWS
}

const fn family_runtime_label(level: MermaidSupportLevel) -> &'static str {
    match level {
        MermaidSupportLevel::Supported => "Full",
        MermaidSupportLevel::Partial => "Partial",
        MermaidSupportLevel::Unsupported => "Unsupported",
    }
}

/// The generated parser-families table for docs/planning/FEATURE_PARITY.md. Runtime and
/// parity are separate columns on separate axes; the header names both so the two
/// numbers can never be read as one contradictory status again.
#[must_use]
pub fn feature_parity_parser_families_markdown() -> String {
    let mut lines = vec![
        String::from(
            "| Diagram family | Detection | Dedicated parser | Dedicated layout | SVG render | Runtime | Parity | Notes |",
        ),
        String::from("|---|---|---|---|---|---|---|---|"),
    ];
    for row in family_parity_rows() {
        let yes_no = |value: bool| if value { "Yes" } else { "No" };
        lines.push(format!(
            "| {} | {} | {} | `{}` | {} | {} | {} | {} |",
            row.family,
            yes_no(row.detection),
            yes_no(row.dedicated_parser),
            row.layout,
            yes_no(row.svg_render),
            family_runtime_label(row.runtime),
            row.parity.as_str(),
            row.notes,
        ));
    }
    lines.join("\n")
}

#[allow(clippy::too_many_lines)]
fn surface_capability_claims() -> Vec<CapabilityClaim> {
    vec![
        CapabilityClaim {
            id: String::from("surface/wasm-render-deck"),
            category: String::from("surface"),
            title: String::from("WASM API renders deck manifests"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![String::from("README.md#graph-decks")],
            code_paths: vec![
                String::from("crates/fm-wasm/src/lib.rs::render_deck_js"),
                String::from("crates/fm-render-svg/src/deck.rs::render_svg_with_deck"),
            ],
            evidence: vec![
                CapabilityEvidence {
                    kind: String::from("test"),
                    reference: String::from(
                        "crates/fm-wasm/src/lib.rs::tests::render_deck_is_a_strict_superset_of_render_svg",
                    ),
                    note: Some(String::from(
                        "renderDeck().svg byte-equals renderSvg() at nominal pressure tier",
                    )),
                },
                CapabilityEvidence {
                    kind: String::from("code_path"),
                    reference: String::from(
                        "scripts/verify_deck_runtime.mjs (renders the showcase demo deck through pkg/)",
                    ),
                    note: None,
                },
            ],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/cli-deck"),
            category: String::from("surface"),
            title: String::from("CLI deck command emitting a standalone HTML presentation"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![String::from("README.md#command-reference")],
            code_paths: vec![
                String::from("crates/fm-cli/src/main.rs::Command::Deck"),
                String::from("crates/fm-cli/src/main.rs::cmd_deck"),
                String::from("crates/fm-render-svg/src/deck.rs::deck_manifest"),
            ],
            evidence: vec![
                CapabilityEvidence {
                    kind: String::from("test"),
                    reference: String::from(
                        "crates/fm-cli/tests/integration_test.rs::deck_subcommand_emits_standalone_html_and_manifest",
                    ),
                    note: Some(String::from(
                        "HTML contains SVG + manifest + runtime; deck/render manifest byte-equality",
                    )),
                },
                CapabilityEvidence {
                    kind: String::from("code_path"),
                    reference: String::from("crates/fm-cli/src/deck_template.html"),
                    note: None,
                },
            ],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/cli-detect"),
            category: String::from("surface"),
            title: String::from("CLI detect command"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#quick-example"),
                String::from("README.md#command-reference"),
            ],
            code_paths: vec![
                String::from("crates/fm-cli/src/main.rs::Command::Detect"),
                String::from("crates/fm-parser/src/lib.rs::detect_type_with_confidence"),
            ],
            evidence: vec![
                CapabilityEvidence {
                    kind: String::from("test"),
                    reference: String::from(
                        "crates/fm-parser/src/lib.rs::tests::detects_flowchart_keyword",
                    ),
                    note: Some(String::from("Smoke coverage for type detection")),
                },
                CapabilityEvidence {
                    kind: String::from("code_path"),
                    reference: String::from("crates/fm-cli/src/main.rs::cmd_detect"),
                    note: None,
                },
            ],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/cli-parse"),
            category: String::from("surface"),
            title: String::from("CLI parse command with IR JSON evidence"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#quick-example"),
                String::from("README.md#command-reference"),
            ],
            code_paths: vec![
                String::from("crates/fm-cli/src/main.rs::Command::Parse"),
                String::from("crates/fm-parser/src/lib.rs::parse_evidence_json"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-parser/src/lib.rs::tests::parse_flowchart_extracts_nodes_edges_and_direction",
                ),
                note: Some(String::from(
                    "Validates parse output contains structural IR",
                )),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/cli-render-svg"),
            category: String::from("surface"),
            title: String::from("CLI SVG rendering"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#quick-example"),
                String::from("README.md#command-reference"),
            ],
            code_paths: vec![
                String::from("crates/fm-cli/src/main.rs::Command::Render"),
                String::from("crates/fm-render-svg/src/lib.rs::render_svg_with_layout"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-render-svg/src/lib.rs::tests::prop_svg_render_is_total_and_counts_match",
                ),
                note: Some(String::from("SVG renderer smoke coverage")),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/cli-render-term"),
            category: String::from("surface"),
            title: String::from("CLI terminal rendering"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#quick-example"),
                String::from("README.md#command-reference"),
            ],
            code_paths: vec![
                String::from("crates/fm-cli/src/main.rs::Command::Render"),
                String::from("crates/fm-render-term/src/lib.rs::render_term_with_config"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-render-term/src/lib.rs::tests::render_term_produces_output",
                ),
                note: Some(String::from("Terminal renderer smoke coverage")),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/cli-validate"),
            category: String::from("surface"),
            title: String::from("CLI validate command with structured diagnostics"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#quick-example"),
                String::from("README.md#command-reference"),
            ],
            code_paths: vec![
                String::from("crates/fm-cli/src/main.rs::Command::Validate"),
                String::from("crates/fm-core/src/lib.rs::StructuredDiagnostic"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-cli/src/main.rs::tests::collect_validation_diagnostics_includes_parse_warnings",
                ),
                note: Some(String::from("Validate path emits structured diagnostics")),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/cli-capabilities"),
            category: String::from("surface"),
            title: String::from("CLI capability matrix command"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#command-reference"),
                String::from("README.md#runtime-capability-metadata"),
            ],
            code_paths: vec![
                String::from("crates/fm-cli/src/main.rs::Command::Capabilities"),
                String::from("crates/fm-cli/src/main.rs::cmd_capabilities"),
                String::from("crates/fm-core/src/lib.rs::capability_matrix"),
            ],
            evidence: vec![
                CapabilityEvidence {
                    kind: String::from("test"),
                    reference: String::from(
                        "crates/fm-core/src/lib.rs::tests::capability_matrix_json_matches_checked_in_artifact",
                    ),
                    note: Some(String::from(
                        "CLI command serializes the checked-in capability artifact",
                    )),
                },
                CapabilityEvidence {
                    kind: String::from("code_path"),
                    reference: String::from("crates/fm-cli/src/main.rs::cmd_capabilities"),
                    note: None,
                },
            ],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/wasm-svg"),
            category: String::from("surface"),
            title: String::from("WASM API renders SVG"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#javascript--wasm-api"),
                String::from("README.md#technical-architecture"),
            ],
            code_paths: vec![
                String::from("crates/fm-wasm/src/lib.rs::render"),
                String::from("crates/fm-wasm/src/lib.rs::render_svg_js"),
                String::from("crates/fm-wasm/src/lib.rs::Diagram::render"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-wasm/src/lib.rs::tests::render_returns_svg_and_type",
                ),
                note: Some(String::from("WASM facade smoke coverage")),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/wasm-capabilities"),
            category: String::from("surface"),
            title: String::from("WASM API exposes capability matrix metadata"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#javascript--wasm-api"),
                String::from("README.md#runtime-capability-metadata"),
            ],
            code_paths: vec![
                String::from("crates/fm-wasm/src/lib.rs::capability_matrix_js"),
                String::from("crates/fm-core/src/lib.rs::capability_matrix"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-wasm/src/lib.rs::tests::capability_matrix_js_returns_matrix_payload",
                ),
                note: Some(String::from(
                    "WASM surface returns the shared capability matrix",
                )),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("surface/canvas"),
            category: String::from("surface"),
            title: String::from("Canvas rendering backend"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#why-use-frankenmermaid"),
                String::from("README.md#technical-architecture"),
            ],
            code_paths: vec![
                String::from("crates/fm-render-canvas/src/lib.rs::render_to_canvas"),
                String::from("crates/fm-wasm/src/lib.rs::Diagram::render"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-render-canvas/src/lib.rs::tests::render_with_mock_context",
                ),
                note: Some(String::from("Canvas backend exercises draw pipeline")),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("layout/deterministic"),
            category: String::from("layout"),
            title: String::from("Deterministic layout output"),
            status: CapabilityStatus::Implemented,
            advertised_in: vec![
                String::from("README.md#design-philosophy"),
                String::from("README.md#faq"),
            ],
            code_paths: vec![
                String::from("crates/fm-layout/src/lib.rs::layout_diagram_traced"),
                String::from("crates/fm-layout/src/lib.rs::crossing_refinement"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-layout/src/lib.rs::tests::traced_layout_is_deterministic",
                ),
                note: Some(String::from(
                    "Checks full traced layout equality across runs",
                )),
            }],
            notes: vec![],
        },
        CapabilityClaim {
            id: String::from("parser/recovery"),
            category: String::from("parser"),
            title: String::from("Best-effort parse with warnings instead of hard failure"),
            status: CapabilityStatus::Partial,
            advertised_in: vec![
                String::from("README.md#tl-dr"),
                String::from("README.md#design-philosophy"),
            ],
            code_paths: vec![
                String::from("crates/fm-parser/src/lib.rs::parse"),
                String::from("crates/fm-core/src/lib.rs::MermaidWarning"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("test"),
                reference: String::from(
                    "crates/fm-parser/src/lib.rs::tests::empty_input_returns_warning",
                ),
                note: Some(String::from(
                    "Current coverage proves warning-based fallback for empty input",
                )),
            }],
            notes: vec![String::from(
                "Recovery exists, but README claims are broader than current automated evidence",
            )],
        },
        CapabilityClaim {
            id: String::from("runtime/guard-report"),
            category: String::from("runtime"),
            title: String::from("Guard and degradation report types exist in shared IR"),
            status: CapabilityStatus::Experimental,
            advertised_in: vec![
                String::from("AGENTS.md#key-design-decisions"),
                String::from("README.md#technical-architecture"),
            ],
            code_paths: vec![
                String::from("crates/fm-core/src/lib.rs::MermaidGuardReport"),
                String::from("crates/fm-core/src/lib.rs::MermaidDegradationPlan"),
            ],
            evidence: vec![CapabilityEvidence {
                kind: String::from("code_path"),
                reference: String::from("crates/fm-core/src/lib.rs::MermaidDiagramMeta"),
                note: Some(String::from(
                    "Types are threaded into IR metadata but not yet fully activated",
                )),
            }],
            notes: vec![String::from(
                "Data model exists; cross-pipeline activation is still an open backlog item",
            )],
        },
    ]
}

pub const fn documented_diagram_types() -> &'static [DiagramType] {
    const DOCUMENTED: &[DiagramType] = &[
        DiagramType::Flowchart,
        DiagramType::Sequence,
        DiagramType::Class,
        DiagramType::State,
        DiagramType::Er,
        DiagramType::C4Context,
        DiagramType::C4Container,
        DiagramType::C4Component,
        DiagramType::C4Dynamic,
        DiagramType::C4Deployment,
        DiagramType::ArchitectureBeta,
        DiagramType::BlockBeta,
        DiagramType::Gantt,
        DiagramType::Timeline,
        DiagramType::Journey,
        DiagramType::GitGraph,
        DiagramType::Sankey,
        DiagramType::Mindmap,
        DiagramType::Pie,
        DiagramType::QuadrantChart,
        DiagramType::XyChart,
        DiagramType::Requirement,
        DiagramType::PacketBeta,
        DiagramType::Kanban,
        DiagramType::Treemap,
        DiagramType::Radar,
        DiagramType::Info,
        DiagramType::Ishikawa,
        DiagramType::TreeView,
        DiagramType::Venn,
        DiagramType::Wardley,
        DiagramType::EventModeling,
    ];
    DOCUMENTED
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum GraphDirection {
    #[default]
    TB,
    TD,
    LR,
    RL,
    BT,
}

impl GraphDirection {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TB => "TB",
            Self::TD => "TD",
            Self::LR => "LR",
            Self::RL => "RL",
            Self::BT => "BT",
        }
    }
}

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Default,
)]
pub struct IrNodeId(pub usize);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub struct IrPortId(pub usize);

#[derive(
    Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash, Default,
)]
pub struct IrLabelId(pub usize);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub struct IrClusterId(pub usize);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub struct IrSubgraphId(pub usize);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum IrPortSideHint {
    #[default]
    Auto,
    Horizontal,
    Vertical,
}

impl IrPortSideHint {
    #[must_use]
    pub const fn from_direction(direction: GraphDirection) -> Self {
        match direction {
            GraphDirection::LR | GraphDirection::RL => Self::Horizontal,
            GraphDirection::TB | GraphDirection::TD | GraphDirection::BT => Self::Vertical,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrLabel {
    pub text: String,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IrLabelSegment {
    Text {
        text: String,
        bold: bool,
        italic: bool,
        code: bool,
        strike: bool,
    },
    LineBreak,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum NodeShape {
    #[default]
    Rect,
    Rounded,
    Stadium,
    Subroutine,
    Diamond,
    Hexagon,
    Circle,
    FilledCircle,
    Asymmetric,
    Cylinder,
    Trapezoid,
    DoubleCircle,
    HorizontalBar,
    Note,
    // Extended shapes for FrankenMermaid
    InvTrapezoid,
    Parallelogram,
    InvParallelogram,
    Triangle,
    Pentagon,
    Star,
    Cloud,
    Tag,
    CrossedCircle,
    /// mermaid's `notch-rect` / `card`: a rectangle with the TOP-LEFT corner cut away at 45°.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle:
    /// `polygon points="12,-39 37.67,-39 37.67,0 0,0 0,-27 12,-39"` — a box spanning x 0..37.67 and
    /// y -39..0 whose notch runs from (0,-27) to (12,-39), i.e. 12 units on each axis.
    NotchedRect,
    /// mermaid's `lin-rect` / `lined-process` / `shaded-process`: a rectangle with a VERTICAL RULE
    /// near the left edge, like a ruled index card.
    ///
    /// Measured: `M-20.34 -27 L28.34 -27 L28.34 27 L-28.34 27 L-28.34 -27 L-20.34 -27 L-20.34 27` —
    /// the box is x -28.34..28.34 and the rule sits at x = -20.34, 8 units in from the left edge.
    LinedRect,
    /// mermaid's `sm-circ` / `start`: a SMALL circle of fixed radius, not one sized to its label.
    ///
    /// Measured: `<circle class="state-start" r="7">`. The fixed radius is the point — it is a
    /// start marker, so it must not grow with the text the way [`NodeShape::Circle`] does.
    SmallCircle,
    /// mermaid's `div-rect` / `divided-process`: a rectangle with a HORIZONTAL rule near the top,
    /// giving it a header band.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle:
    /// `M-12.84 -15.6 L12.84 -15.6 L12.84 23.4 L-12.84 23.4 L-12.84 -23.4 L12.84 -23.4 L12.84 -15.6`
    /// — the box runs y -23.4..23.4 and the rule sits at y = -15.6, so the band is 7.8 of 46.8, one
    /// SIXTH of the height. Held as a ratio rather than 7.8 units because the box is label-sized.
    ///
    /// ⚠️ NOT the same shape as [`NodeShape::LinedRect`], whose rule is VERTICAL and near the left.
    /// mermaid publishes both and they read differently; collapsing them would be bd-vfxu again.
    DividedRect,
    /// mermaid's `fr-circ` / `stop`: two concentric circles, an end marker.
    ///
    /// Measured: an outer circle of r=7 and an inner of r=2.5, both carrying the theme's node fill
    /// and stroke — the inner one is a RING, not a filled dot.
    ///
    /// ⚠️ NOT [`NodeShape::DoubleCircle`], which sizes both rings to the label. Both radii here are
    /// FIXED, for the same reason [`NodeShape::SmallCircle`]'s is: it is a terminal marker.
    FramedCircle,
    /// mermaid's `flip-tri` / `manual-file`: a triangle with a horizontal TOP edge and its apex
    /// pointing DOWN.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle — vertices `(0, -49.671875)`,
    /// `(49.671875, -49.671875)`, `(24.8359375, 0)`: the top edge spans the full width and the apex
    /// sits at the bottom centre.
    ///
    /// ⚠️ THE INVERSE of [`NodeShape::Triangle`], which points UP. mermaid publishes both, and a
    /// renderer that drew one for the other would put a `manual-file` marker upside down.
    FlippedTriangle,
    /// mermaid's `notch-pent` / `loop-limit`: a rectangle with BOTH TOP CORNERS cut at an angle.
    ///
    /// Measured — vertices `(-16.26875, -27) (16.26875, -27) (20.3359375, -16.2) (20.3359375, 27)
    /// (-20.3359375, 27) (-20.3359375, -16.2)`: the box is 40.67 x 54 and each cut runs 4.07
    /// horizontally by 10.8 vertically, i.e. a tenth of the width by a fifth of the height. Held as
    /// ratios because the box is label-sized.
    ///
    /// ⚠️ NOT [`NodeShape::NotchedRect`], which cuts ONE corner (the top-left) at 45°. Two published
    /// names, two silhouettes.
    NotchedPentagon,
    /// mermaid's `sl-rect` / `manual-input`: a rectangle whose TOP EDGE SLOPES UP to the right.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle — vertices `(-20.3359375, -27)
    /// (-20.3359375, 27) (20.3359375, 27) (20.3359375, -54)`: the drawn shape spans y -54..27, and
    /// its top-LEFT corner sits at -27, a THIRD of that 81-unit span below the top-right corner.
    /// Held as a ratio because the box is label-sized.
    SlopedRect,
    /// mermaid's `h-cyl` / `das`: a cylinder lying on its SIDE.
    ///
    /// Measured — arcs of `a5.031948881789138,15.75 0,0,1` capping a body of length 23.2: the same
    /// capsule as [`NodeShape::Cylinder`] rotated a quarter turn, with the inner arc on the LEFT end
    /// rather than the top.
    HorizontalCylinder,
    /// mermaid's `tag-rect` / `tagged-process`: a COMPLETE rectangle with a 45-degree fold drawn
    /// over its bottom-right corner.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle: the outline is a full box
    /// (`M-25.7359375 -27 … L-25.7359375 -27`, uncut) and a SECOND path draws the triangle
    /// `(14.9359375, 27) (25.7359375, 27) (25.7359375, 16.2)` over it. The fold is 10.8 on each axis
    /// out of a 51.47 x 54 box — a fifth of the height, at 45 degrees.
    ///
    /// ⚠️ THE BOX IS NOT CUT, which is what separates this from [`NodeShape::NotchedRect`]. Cutting
    /// the corner here would remove area mermaid keeps.
    TaggedRect,
    /// mermaid's `lin-cyl` / `disk`: a cylinder with a SECOND rim line below the top ellipse.
    ///
    /// Measured — the `cyl` path plus a trailing `M0,12.151 a20.3359375,6.137 0,0,0 40.671875,0`,
    /// an extra arc at twice the ellipse radius. Its relationship to [`NodeShape::Cylinder`] is
    /// exactly [`NodeShape::LinedRect`]'s to a plain rectangle: same body, one added rule.
    LinedCylinder,
    /// mermaid's `doc` / `document`: a rectangle whose BOTTOM EDGE IS A WAVE.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle by SAMPLING the rendered path with
    /// `getPointAtLength` — the `d` is ~5 KB of rough.js cubics and the wave is real geometry there,
    /// not a sketch overlay, so it cannot be read off as vertices. Sampled at 48 points over a bbox
    /// of `x -20.34..20.34, y -30.37..37.13` (40.67 x 67.5):
    ///
    /// ```text
    ///   left edge meets the wave at   (-20.34, 30.38)   = 0.90 of the height
    ///   the wave TROUGHS at           ( -7.5,  36.9)     ~ 1.00, at x ~ 0.26 w
    ///   and CRESTS at the right edge  ( 20.34, 23.9)     ~ 0.80
    /// ```
    ///
    /// ⚠️ THE CURVE IS AN APPROXIMATION AND THE ERROR WAS MEASURED, NOT ESTIMATED. Two quadratics
    /// reproduce the extremes; sampling BOTH engines' rendered paths at 200 points and comparing the
    /// bottom profile bucketed by x gives a worst deviation of **2.5% of the shape's height** (at
    /// x = 0.8 w), with most buckets under 1%. Matching mermaid's cubics byte for byte would mean
    /// reproducing rough.js, which this renderer does not do for any shape.
    Document,
    /// mermaid's `lin-doc` / `lined-document`: a [`NodeShape::Document`] with a VERTICAL RULE near
    /// the left edge.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle: the outline is the
    /// document wave over a bbox of `x -22.37..22.37, y -30.37..37.13`, with a straight rule at
    /// `x = -20.34` running from the top down to `y = 33.32`.
    ///
    /// ⚠️ THE RULE'S INSET IS NOT [`NodeShape::LinedRect`]'S. mermaid WIDENS the document by 2.03 on
    /// each side rather than insetting the rule, so the rule lands 2.03 in from the left — 0.045 of
    /// the widened width, against the lined rectangle's 0.14. Reusing the rectangle's ratio would
    /// have put the rule three times too far in.
    LinedDocument,
    /// mermaid's `bolt` / `com-link`: a lightning bolt, a six-vertex zigzag.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle over a bbox of
    /// 35 x 70, normalised to the box:
    ///
    /// ```text
    ///   (1.000 w, 0.00 h)   top right
    ///   (0.023 w, 0.55 h)   down-left to the waist
    ///   (0.586 w, 0.55 h)   right along the waist
    ///   (0.000 w, 1.00 h)   down-left to the point
    ///   (0.977 w, 0.45 h)   back up-right
    ///   (0.414 w, 0.45 h)   left along the upper waist
    /// ```
    ///
    /// ⚠️ THE TWO WAIST EDGES ARE AT DIFFERENT HEIGHTS (0.55 and 0.45) and that asymmetry is the
    /// whole shape — a bolt drawn with one waist height is a plain arrow-like wedge. mermaid's is
    /// naturally TALL (35 x 70); drawn into this renderer's wider node box it stretches, exactly as
    /// `Triangle` and the other non-boxy shapes already do.
    LightningBolt,
    /// mermaid's `flag` / `paper-tape`: a banner — straight sides, and BOTH the top and bottom edges
    /// are waves, mirror images of each other.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle over a bbox of
    /// 40.67 x 58.48, normalised to the box:
    ///
    /// ```text
    ///   bottom edge   starts 0.917 h at the left, TROUGHS at 1.000 h (x 0.258 w),
    ///                 CRESTS at 0.835 h (x 0.776 w), ends 0.893 h at the right
    ///   top edge      the same wave point-mirrored: 0.107 h at the left, crest
    ///                 0.000 h (x 0.742 w), trough 0.165 h (x 0.224 w), 0.083 h right
    /// ```
    ///
    /// ⚠️ BOTH EDGES WAVE, AND IN OPPOSITE PHASE. A banner drawn with only the bottom waved is a
    /// [`NodeShape::Document`]; one with both waved in the SAME phase is a parallelogram-ish ribbon.
    /// The shape is the phase relationship, not the presence of curves.
    Flag,
    /// mermaid's `delay` / `half-rounded-rectangle`: a rectangle whose RIGHT END is a semicircle.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle over a bbox of
    /// `x -22.5..22.49, y -27..27` (44.99 x 54): the straight top runs to x = -4.29 and the outline
    /// then bulges right to x = 22.45 at mid-height before returning. The radius is exactly HALF THE
    /// HEIGHT — 22.5 - 27 = -4.5 predicts the measured -4.29 — so the cap is a true semicircle and
    /// the straight portion is `w - h/2` long.
    ///
    /// ⚠️ THE RADIUS IS DERIVED FROM THE HEIGHT, NOT A FRACTION OF THE WIDTH. A wide, short node
    /// keeps a small round cap; a fraction-of-width radius would balloon it into a lozenge, and on a
    /// square node the two rules coincide, so the difference only shows on the shapes that matter.
    HalfRoundedRect,
    /// mermaid's `docs` / `stacked-document`: THREE [`NodeShape::Document`]s, offset back to front.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle: a bbox of
    /// 60.67 x 101.93, with stepped corners at the top left every ~10 in x and ~17 in y. The count
    /// is arithmetic rather than eyeballed — a single `doc` is 40.67 wide, and 40.67 + 2 x 10 =
    /// 60.67 is the stacked width exactly, so there are THREE copies and not two or four.
    ///
    /// The back copy sits at the top RIGHT and the front at the bottom LEFT, which is the order the
    /// sampled outline traverses.
    ///
    /// ⚠️ THE COPIES MUST BE DRAWN AND FILLED BACK TO FRONT. Three outlines with no fill, or drawn
    /// front to back, leaves the stack's interior lines showing through and it stops reading as
    /// depth — while still being three paths, still not a rectangle, and still passing any count-based
    /// check.
    StackedDocument,
    /// mermaid's `st-rect` / `processes`: THREE plain rectangles, offset back to front.
    ///
    /// ⚠️ THE COUNT CAME FROM COORDINATES, NOT FROM COUNTING SUBPATHS. The rendered `d` splits into
    /// TWENTY-FIVE subpaths, because rough.js draws every edge as two jittered strokes — counting
    /// them would suggest twenty-five cards. What settles it is the geometry: distinct corners sit at
    /// x = -25.34, -20.34, -15.34 and 15.34, 20.34, 25.34, giving a base card 40.67 wide (the
    /// standard card width) with steps of 5, and 40.67 + 2 x 5 = 50.67 is the measured bbox exactly.
    ///
    /// Same arrangement as [`NodeShape::StackedDocument`]: back copy top RIGHT, front bottom LEFT,
    /// each filled so the front occludes the back.
    StackedRect,
    /// mermaid's `bang`: a starburst — a FOURTEEN-pointed star.
    ///
    /// ⚠️ THE POINT COUNT CAME FROM PITCH, NOT FROM COUNTING SPIKES. Sampling the rendered path at
    /// 400 points in Chromium 151 against the pinned 11.15.0 bundle, bucketing radius-from-centre by
    /// angle, and taking local maxima gives 14 lobes at a consistent pitch of ~25.7 degrees —
    /// 360 / 14 = 25.71. Counting spikes off a coarse sample undercounts them, which is the mistake
    /// `st-rect` taught.
    ///
    /// The inner radius is 0.616 of the outer (measured 38.79 against 62.99), against
    /// [`NodeShape::Star`]'s much spikier 0.4 — a bang is a rounded burst, not a spiky star, and the
    /// ratio is the whole difference between the two.
    Bang,
    /// mermaid's `curv-trap` / `display`: narrow flat top and bottom edges with both SIDES bulging
    /// outward — the CRT-screen silhouette.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle over a bbox of
    /// 50.83 x 54, normalised to the box:
    ///
    /// ```text
    ///   top edge      x 0.265 w .. 0.469 w at y = 0
    ///   left side     bulges to x 0.008 w at y 0.515 h
    ///   bottom edge   x 0.302 w .. 0.438 w at y = h
    ///   right side    bulges to x 1.000 w at y 0.483 h
    /// ```
    ///
    /// ⚠️ THE TWO BULGES ARE NOT SYMMETRIC, and that is measured rather than assumed. The top edge
    /// is offset left of centre and the right bulge is far deeper than the left, so a symmetric
    /// barrel — the obvious first guess for "curved trapezoid" — is the wrong shape.
    ///
    /// ⚠️ AND THE SIDES ARE ARCS, NOT QUADRATICS. Comparing both engines' outlines by radial profile
    /// (x reached at each tenth of the height) measured a single quadratic per side at a worst
    /// deviation of **16.8% of the width** — it sags near the ends where mermaid's side stays full.
    /// Elliptical arcs whose horizontal semi-axis is the chord-to-apex distance bring that to
    /// **1.9%**, with eight of eleven buckets at or under 0.4%.
    CurvedTrapezoid,
    /// mermaid's `tag-doc` / `tagged-document`: a [`NodeShape::Document`] with a fold at its
    /// bottom-right, whose lower edge FOLLOWS THE DOCUMENT'S OWN WAVE.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle by isolating the fold's own
    /// sub-path (index 2 of the node's four paths — outline, outline overlay, fold, fold overlay).
    /// Normalised to the box, the fold runs `(0.818 w, 0.822 h)` up to `(1.000 w, 0.580 h)`, down the
    /// right edge to `(1.000 w, 0.813 h)`, and back along the wave.
    ///
    /// ⚠️ IT IS NOT [`NodeShape::TaggedRect`]'S FOLD. That one is a square 45-degree corner on a
    /// straight edge; this one is roughly 1:2 and its base is curved. Reusing the rectangle's fold
    /// would leave the fold floating off the document's wavy bottom.
    ///
    /// ⚠️ AND THE BASE IS NOT APPROXIMATED — the wave quadratic is SPLIT at the fold's left edge
    /// (de Casteljau at t = 0.364, since x runs linearly along that curve) so the fold's underside is
    /// literally the same curve as the outline beneath it. Drawing a straight base instead leaves a
    /// visible sliver between fold and outline that grows with node width.
    TaggedDocument,
    /// mermaid's `bow-rect` / `stored-data`: straight top and bottom, with BOTH sides curving the
    /// SAME way — the left bulging out and the right cut in by a matching amount, so blocks tile.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle over a bbox of
    /// 46.6 x 39, normalised to the box:
    ///
    /// ```text
    ///   top edge      x 0.179 w .. 1.000 w at y = 0
    ///   left side     bulges OUT to x 0.000 w at y 0.514 h
    ///   bottom edge   x 0.127 w .. 0.948 w at y = h
    ///   right side    curves IN to x 0.873 w at y 0.486 h
    /// ```
    ///
    /// ⚠️ THE NAME IS MISLEADING AND THE MEASUREMENT SETTLES IT. "Bow tie" suggests two sides pinched
    /// toward each other; they are not. Both sides bow the SAME direction — that is what makes this a
    /// stored-data block that tiles against its neighbour, and why the published alias is
    /// `stored-data`. A symmetric pinch would be a different shape entirely.
    ///
    /// ⚠️ FIT MEASURED, AND THE FIRST ATTEMPT WAS 5.5% OFF. Comparing both engines' outlines by
    /// radial profile put the initial endpoints at 5.5% of the width at worst, concentrated at the
    /// bottom-right where the sampled bottom edge (0.948 w) sat left of where mermaid's right arc
    /// actually lands (~0.978 w). Moving both bottom endpoints 0.03 w right brings it to **2.5%**,
    /// with nine of eleven buckets at or under 1%.
    BowTieRect,
    /// mermaid's `hourglass` / `collate`: two triangles meeting point-to-point.
    ///
    /// Measured by sampling in Chromium 151 against the pinned 11.15.0 bundle over a SQUARE bbox of
    /// 30 x 30. The outline is a self-crossing quadrilateral — `(0,0)` to `(w,0)` to `(0,h)` to
    /// `(w,h)` and closed — whose crossing at the centre is what produces the two triangles.
    ///
    /// ⚠️ IT IS DRAWN AS ONE SELF-CROSSING PATH, NOT TWO TRIANGLES, and the distinction is not
    /// cosmetic: with the default nonzero fill rule the single path fills both lobes, while two
    /// separate triangles would need their own fills and would show a seam at the waist.
    ///
    /// ⚠️ THIS SHAPE WAS MISSING FROM bd-7ls21's OWN WORKLIST. The bead enumerated 25 unimplemented
    /// names and `hourglass` was not among them, even though it warns and renders as a rectangle
    /// like the rest. It surfaced only on re-sweeping the full 44-name registry after the listed
    /// work was done — an enumeration is not a proof of completeness.
    Hourglass,
    /// mermaid's `win-pane` / `window-pane` / `internal-storage`: a rectangle divided into panes by
    /// one horizontal and one vertical rule near the top-left corner.
    ///
    /// ⚠️ THE INSET IS A FIXED 10 UNITS, NOT A FRACTION OF THE BOX, and it was confirmed twice
    /// rather than inferred. The pinned 11.15.0 bundle computes the outline from a module constant
    /// `on = 10`, emitting `M m-10,g-10 … M m-10,g L m+f,g M m,g-10 L m,g+p` — the rules sit exactly
    /// `on` from the top and left edges whatever the label. Sampling a Chromium 151 render of a
    /// 58.67 x 64 node independently put them at 0.170 w and 0.156 h, i.e. 9.97 and 9.98.
    ///
    /// A ratio would have been the natural guess and is wrong in the direction that matters: this
    /// renderer's boxes are wider than mermaid's, so a ratio grows the small pane into a quadrant.
    WindowPane,
    /// mermaid's `datastore` / `data-store`: an open-ended rectangle — TOP AND BOTTOM EDGES ONLY,
    /// no sides, filled as usual.
    ///
    /// ⚠️ THE SIDES ARE MISSING BY CONSTRUCTION, WHICH IS WHY THIS LOOKS LIKE A PLAIN RECT UNTIL YOU
    /// READ THE STYLE. mermaid draws an ordinary `<rect>` and then sets
    /// `stroke-dasharray="{width} {height}"` on it: the dash pattern draws `width` (the top edge),
    /// skips `height` (the right edge), draws `width` (the bottom), skips `height` (the left).
    /// Measured in Chromium 151 on a 78.67 x 54 node, the attribute reads `78.671875 54` exactly.
    ///
    /// A geometry-only probe reports this shape as `rect.basic label-container` with an unremarkable
    /// bounding box and nothing else — I first recorded it as "mermaid draws a plain rectangle here"
    /// and only the computed style showed otherwise. Shape is not always in the `d`.
    DataStore,
    /// mermaid's `text`: the label with NO outline and NO fill at all.
    ///
    /// Measured in Chromium 151 against the pinned 11.15.0 bundle: `<rect class="text">` with
    /// computed `fill: none` and `stroke-width: 0px`, sized to the label like any other node.
    ///
    /// ⚠️ THE ABSENCE IS THE SHAPE. Every "does it render?" assertion passes when a text block is
    /// drawn as a rectangle, because a rectangle is what it would be if the feature did nothing —
    /// which is exactly the silent-fallback failure bd-vfxu named. The discriminating question is
    /// whether the box is DRAWN, not whether the node exists.
    TextBlock,
    /// mermaid's `brace` / `comment` / `brace-l`: a curly brace to the LEFT of the label, with no
    /// box around it.
    ///
    /// Read out of the pinned 11.15.0 bundle's own `curlyBraceLeft`, which builds the outline from
    /// quarter-circle arcs of radius `f = max(5, d * 0.1)` around a label box `h` x `d`: a point at
    /// the top, in to a straight run at one radius, out to a middle spur at two radii, back in, and
    /// a mirrored point at the bottom. Confirmed by a Chromium 151 render of `comment`, whose brace
    /// path measures 10.00 wide by 49.00 tall against a 38.67-wide label hull — an arm of exactly
    /// `2f` with `f = 5`.
    ///
    /// ⚠️ THE MIDDLE SPUR IS THE SHAPE. Without it this is a parenthesis, and both are "a curve down
    /// the side of the text".
    ///
    /// ⚠️ AND THE LABEL SITS CENTRED IN THE BOX HERE, WHERE MERMAID CENTRES IT IN THE LABEL BOX
    /// BESIDE THE BRACE. Measured rather than waved at: this renderer pads a node by 36 units each
    /// side against an arm of about 5, so the brace lands inside the padding and clear of the text,
    /// and the difference is that our label reads about half an arm off-centre.
    BraceLeft,
    /// mermaid's `brace-r`: the mirror of [`NodeShape::BraceLeft`], to the RIGHT of the label.
    ///
    /// mermaid publishes it as a separate shape with its own handler (`curlyBraceRight`, built from
    /// the unmirrored point generator where the left brace uses the negating one), so drawing one
    /// for the other would put the comment on the wrong side of what it annotates.
    BraceRight,
    /// mermaid's `braces`: a [`NodeShape::BraceLeft`] and a [`NodeShape::BraceRight`] together.
    ///
    /// A third handler in the registry rather than a flag on either brace, and it renders three
    /// paths where the single braces render two.
    Braces,
    /// block-beta `id<["label"]>(right)`: a fat arrow with the label in its shaft, pointing right.
    /// The outline is [`block_arrow_outline`], shared by every renderer and the layout boundary.
    BlockArrowRight,
    /// block-beta `<["…"]>(left)`.
    BlockArrowLeft,
    /// block-beta `<["…"]>(up)`.
    BlockArrowUp,
    /// block-beta `<["…"]>(down)`.
    BlockArrowDown,
    /// block-beta `<["…"]>(x)`: heads at both horizontal ends.
    BlockArrowX,
    /// block-beta `<["…"]>(y)`: heads at both vertical ends.
    BlockArrowY,
}

/// Theme-derived default paints for a diagram node with a recognizable role.
///
/// Renderers apply these as fallbacks independently for each paint channel. Authored fills,
/// borders, and theme-variable overrides take precedence; hollow shape details stay hollow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeShapeStyle {
    pub fill: String,
    pub stroke: String,
}

/// Differentiate decisions, terminals, storage, and annotations without coloring arbitrary IDs.
///
/// The same concrete paints serve SVG, raster exports, and Canvas. Integer sRGB mixing avoids
/// browser-only `color-mix()` behavior. Tints retain at least 4.5:1 text contrast and borders at
/// least 3:1 against the resulting surface. Custom paints that cannot be measured are left alone.
/// Callers choose whether their theme opts into semantic shape styling; classic Mermaid and
/// explicitly monochrome themes can retain their original paints.
#[must_use]
pub fn semantic_shape_style(
    diagram_type: DiagramType,
    shape: NodeShape,
    base_fill: &str,
    base_stroke: &str,
    text: &str,
    accents: &[String; 8],
) -> Option<NodeShapeStyle> {
    if diagram_type != DiagramType::Flowchart {
        return None;
    }
    let accent_index = match shape {
        NodeShape::Diamond | NodeShape::Hexagon | NodeShape::Note => 4,
        NodeShape::Stadium | NodeShape::Circle | NodeShape::DoubleCircle => 2,
        NodeShape::Cylinder
        | NodeShape::HorizontalCylinder
        | NodeShape::LinedCylinder
        | NodeShape::DataStore => 0,
        NodeShape::Cloud => 1,
        _ => return None,
    };
    readable_accent_style(base_fill, base_stroke, text, &accents[accent_index])
}

/// Give each Sankey node a theme-derived identity that its outgoing ribbons can share.
///
/// Unlike ordinary flowchart nodes, Sankey nodes are categories of a measured flow. Coloring
/// those categories makes split and merged quantities traceable across the chart. The stable
/// IR index selects the accent, independent of layout order or the chosen rendering backend.
/// These paints are defaults: renderers retain explicit node styles and theme variables.
#[must_use]
pub fn sankey_node_style(
    ir: &MermaidDiagramIr,
    node_index: usize,
    base_fill: &str,
    base_stroke: &str,
    text: &str,
    accents: &[String; 8],
) -> Option<NodeShapeStyle> {
    if ir.diagram_type != DiagramType::Sankey || node_index >= ir.nodes.len() {
        return None;
    }
    readable_accent_style(
        base_fill,
        base_stroke,
        text,
        &accents[node_index % accents.len()],
    )
}

/// Resolve a Sankey ribbon's source category, including edges attached through named ports.
///
/// Every outgoing ribbon from a node keeps the same hue. Edge styles and an authored global
/// line color take precedence at the renderer; other diagram families keep their normal paint.
#[must_use]
pub fn sankey_edge_color<'a>(
    ir: &MermaidDiagramIr,
    edge_index: usize,
    accents: &'a [String; 8],
) -> Option<&'a str> {
    if ir.diagram_type != DiagramType::Sankey {
        return None;
    }
    let source = ir
        .edges
        .get(edge_index)?
        .from
        .resolved_node_id(&ir.ports)?
        .0;
    ir.nodes.get(source)?;
    Some(&accents[source % accents.len()])
}

fn readable_accent_style(
    base_fill: &str,
    base_stroke: &str,
    text: &str,
    accent: &str,
) -> Option<NodeShapeStyle> {
    let base_fill = mindmap::hex_rgb(base_fill)?;
    let base_stroke = mindmap::hex_rgb(base_stroke)?;
    let text = mindmap::hex_rgb(text)?;
    let accent = mindmap::hex_rgb(accent)?;
    let text_luminance = shape_color_luminance(text);
    let fill = (0..=14)
        .rev()
        .map(|weight| mix_shape_colors(base_fill, accent, weight))
        .find(|&fill| shape_color_contrast(text_luminance, shape_color_luminance(fill)) >= 4.5)?;
    let fill_luminance = shape_color_luminance(fill);
    // Blend the accent with the theme's outline first, keeping the different roles part of
    // one visual system. Darken/lighten toward the readable text color only when needed.
    let border_accent = mix_shape_colors(base_stroke, accent, 70);
    let stroke = (0..=10)
        .map(|step| mix_shape_colors(border_accent, text, step * 10))
        .find(|&stroke| {
            shape_color_contrast(shape_color_luminance(stroke), fill_luminance) >= 3.0
        })?;
    Some(NodeShapeStyle {
        fill: format!("#{:02x}{:02x}{:02x}", fill[0], fill[1], fill[2]),
        stroke: format!("#{:02x}{:02x}{:02x}", stroke[0], stroke[1], stroke[2]),
    })
}

fn mix_shape_colors(base: [u8; 3], accent: [u8; 3], weight: u16) -> [u8; 3] {
    std::array::from_fn(|index| {
        ((u16::from(base[index]) * (100 - weight) + u16::from(accent[index]) * weight + 50) / 100)
            as u8
    })
}

fn shape_color_luminance(rgb: [u8; 3]) -> f64 {
    let channels = rgb.map(|channel| {
        let srgb = f64::from(channel) / 255.0;
        if srgb <= 0.04045 {
            srgb / 12.92
        } else {
            ((srgb + 0.055) / 1.055).powf(2.4)
        }
    });
    0.2126 * channels[0] + 0.7152 * channels[1] + 0.0722 * channels[2]
}

fn shape_color_contrast(a: f64, b: f64) -> f64 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Choose the more readable theme paint for text on a fixed or author-supplied fill.
///
/// Opaque hexadecimal colors can be compared deterministically. Unknown paints retain the
/// normal text color, and ties prefer it too. Callers should honor explicit author text colors
/// before using this fallback.
#[must_use]
pub fn readable_label_color<'a>(fill: &str, text: &'a str, background: &'a str) -> &'a str {
    let (Some(fill), Some(text_rgb), Some(background_rgb)) = (
        mindmap::hex_rgb(fill),
        mindmap::hex_rgb(text),
        mindmap::hex_rgb(background),
    ) else {
        return text;
    };
    let fill_luminance = shape_color_luminance(fill);
    if shape_color_contrast(fill_luminance, shape_color_luminance(background_rgb))
        > shape_color_contrast(fill_luminance, shape_color_luminance(text_rgb))
    {
        background
    } else {
        text
    }
}

/// The closed outline of a block arrow filling the box `(x, y, w, h)`, or `None` for any other
/// shape. The shaft is the middle 60% across the arrow; each head is as long as the shaft is
/// thick, capped at 40% of the length.
#[must_use]
pub fn block_arrow_outline(
    shape: NodeShape,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
) -> Option<Vec<(f32, f32)>> {
    // (vertical, pointing toward the low end, heads at both ends)
    let (vertical, reversed, both) = match shape {
        NodeShape::BlockArrowRight => (false, false, false),
        NodeShape::BlockArrowLeft => (false, true, false),
        NodeShape::BlockArrowX => (false, false, true),
        NodeShape::BlockArrowDown => (true, false, false),
        NodeShape::BlockArrowUp => (true, true, false),
        NodeShape::BlockArrowY => (true, false, true),
        _ => return None,
    };
    let (len, thick) = if vertical { (h, w) } else { (w, h) };
    let head = (thick * 0.6).min(len * 0.4);
    let tail = if both { head } else { 0.0 };
    // One arrow along +x as (along, across), `across` running 0..1 over the thickness.
    let mut points: Vec<(f32, f32)> = vec![
        (tail, 0.2),
        (len - head, 0.2),
        (len - head, 0.0),
        (len, 0.5),
        (len - head, 1.0),
        (len - head, 0.8),
        (tail, 0.8),
    ];
    if both {
        points.extend([(head, 1.0), (0.0, 0.5), (head, 0.0)]);
    }
    for point in &mut points {
        let along = if reversed { len - point.0 } else { point.0 };
        *point = if vertical {
            (point.1.mul_add(w, x), y + along)
        } else {
            (x + along, point.1.mul_add(h, y))
        };
    }
    Some(points)
}

/// Radius of [`NodeShape::SmallCircle`], in user units.
///
/// Measured from mermaid 11.15.0's `sm-circ`: `<circle class="state-start" r="7">`. Fixed rather than
/// derived from the label, because the shape is a start marker — one that grew with its text would
/// stop reading as a marker.
pub const SMALL_CIRCLE_RADIUS: f32 = 7.0;

/// Inner radius of [`NodeShape::FramedCircle`], in user units; the outer ring reuses
/// [`SMALL_CIRCLE_RADIUS`].
///
/// Measured from mermaid 11.15.0's `fr-circ`: concentric paths starting at `M7 0` and `M2.5 0`.
pub const FRAMED_CIRCLE_INNER_RADIUS: f32 = 2.5;

/// Inset of both [`NodeShape::WindowPane`] rules from the box's top and left edges, in user units.
///
/// Measured from mermaid 11.15.0's `win-pane`, whose handler carries this as a module constant
/// (`on = 10`) and offsets both rules by it. FIXED rather than proportional — see the variant's own
/// note for why a ratio is the wrong guess here.
pub const WINDOW_PANE_INSET: f32 = 10.0;

/// Radius of the quarter-circle arcs in [`NodeShape::BraceLeft`] and [`NodeShape::BraceRight`], as
/// a fraction of the box height, and the floor it is clamped to.
///
/// Measured from mermaid 11.15.0's `curlyBraceLeft`: `f = Math.max(5, d * 0.1)`. The brace's arm is
/// `2f` wide and its middle spur reaches the full `2f`.
pub const BRACE_RADIUS_RATIO: f32 = 0.1;

/// Floor for [`BRACE_RADIUS_RATIO`], in user units — mermaid's `Math.max(5, …)`.
pub const BRACE_MIN_RADIUS: f32 = 5.0;

/// Fraction of [`NodeShape::DividedRect`]'s height taken by its header band.
///
/// Measured from mermaid 11.15.0's `div-rect`: a box spanning y -23.4..23.4 with its rule at
/// y = -15.6, i.e. 7.8 of 46.8.
pub const DIVIDED_RECT_HEADER_RATIO: f32 = 1.0 / 6.0;

/// Horizontal and vertical extent of each corner cut on [`NodeShape::NotchedPentagon`], as a
/// fraction of the box's width and height.
///
/// Measured from mermaid 11.15.0's `notch-pent`: a 40.67 x 54 box whose cuts run 4.07 by 10.8.
pub const NOTCHED_PENTAGON_CUT_X_RATIO: f32 = 0.1;
/// See [`NOTCHED_PENTAGON_CUT_X_RATIO`].
pub const NOTCHED_PENTAGON_CUT_Y_RATIO: f32 = 0.2;

/// How far down [`NodeShape::SlopedRect`]'s top-LEFT corner sits, as a fraction of the box height.
///
/// Measured from mermaid 11.15.0's `sl-rect`: the shape spans y -54..27 (81 units) with its
/// top-left corner at y=-27, i.e. 27 of 81.
pub const SLOPED_RECT_DROP_RATIO: f32 = 1.0 / 3.0;

/// Size of [`NodeShape::TaggedRect`]'s corner fold on BOTH axes, as a fraction of the box height.
///
/// Measured from mermaid 11.15.0's `tag-rect`: a 10.8 by 10.8 triangle on a box of height 54. Equal
/// on both axes is what makes the fold read as a 45-degree turn-up rather than a slanted cut.
pub const TAGGED_RECT_FOLD_RATIO: f32 = 0.2;

/// Number of points on [`NodeShape::Bang`], and its inner-to-outer radius ratio.
///
/// Measured from mermaid 11.15.0's `bang`: 14 lobes at ~25.7 degree pitch, inner radius 38.79
/// against an outer 62.99.
pub const BANG_POINTS: usize = 14;
/// See [`BANG_POINTS`].
pub const BANG_INNER_RATIO: f32 = 0.616;

/// Fraction of a node's width that slanted shapes inset their horizontal edges by.
///
/// Trapezoids and parallelograms are drawn with this slant. It lives here, next to [`NodeShape`],
/// because layout must agree with what is actually drawn — an edge anchored to geometry the
/// renderer does not use is an edge that misses its node.
///
/// This ratio describes the SLANT specifically. Hexagons shorten their top and bottom edges by the
/// same 0.15, and the asymmetric flag notches by it too, but those are different geometric roles
/// that merely share a number today; they intentionally do not use this constant, so that changing
/// the slant cannot silently reshape them.
pub const SLANTED_SHAPE_INSET_RATIO: f32 = 0.15;

/// [`SLANTED_SHAPE_INSET_RATIO`] for the `f64` renderers.
///
/// Deliberately a second literal rather than a cast: `f64::from(0.15_f32)` is
/// 0.15000000596…, not 0.15, so converting would shift every `f64`-drawn trapezoid and
/// parallelogram off the geometry it has today. Both constants are the same decimal written at the
/// precision its callers use, which is what keeps the substitution byte-identical.
pub const SLANTED_SHAPE_INSET_RATIO_F64: f64 = 0.15;

/// A rectangular content region inside a node's drawn outline, relative to its layout bounds.
///
/// This is the space for both text and an optional icon, before applying ordinary label padding.
/// It is shared by layout and renderers so a label is never measured against the empty corners
/// of its shape's bounding box.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeLabelRegion {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl NodeShape {
    /// Inscribed content rectangle for silhouettes whose bounding box substantially overstates
    /// the space available to a label. Other shapes keep their existing label-fitting rules.
    ///
    /// Triangles place their text in the broad half, away from the apex. Regular pentagons and
    /// stars are drawn in a centered square, even when the supplied layout bounds are rectangular.
    /// Their content regions must use that same square rather than the entire bounding width.
    #[must_use]
    pub fn label_region(self, width: f32, height: f32) -> Option<NodeLabelRegion> {
        if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
            return None;
        }
        let (left, top, content_width, content_height) = match self {
            Self::Triangle => (0.25, 0.5, 0.5, 0.5),
            Self::FlippedTriangle => (0.25, 0.0, 0.5, 0.5),
            Self::Pentagon => (0.2, 0.25, 0.6, 0.55),
            Self::Star => (0.32, 0.35, 0.36, 0.25),
            _ => return None,
        };
        let (shape_width, shape_height) = if matches!(self, Self::Pentagon | Self::Star) {
            let side = width.min(height);
            (side, side)
        } else {
            (width, height)
        };
        Some(NodeLabelRegion {
            x: (width - shape_width) / 2.0 + left * shape_width,
            y: (height - shape_height) / 2.0 + top * shape_height,
            width: content_width * shape_width,
            height: content_height * shape_height,
        })
    }

    /// Minimum outer dimensions that hold a padded content rectangle at its measured size.
    ///
    /// Callers include text padding and icon reservations in the supplied dimensions. Growing the
    /// shape here lets the renderer keep readable type instead of shrinking or clipping labels.
    #[must_use]
    pub fn label_container_dimensions(
        self,
        content_width: f32,
        content_height: f32,
    ) -> Option<(f32, f32)> {
        if !content_width.is_finite()
            || !content_height.is_finite()
            || content_width < 0.0
            || content_height < 0.0
        {
            return None;
        }
        let region = self.label_region(1.0, 1.0)?;
        let width = content_width / region.width;
        let height = content_height / region.height;
        if !width.is_finite() || !height.is_finite() {
            return None;
        }
        if matches!(self, Self::Pentagon | Self::Star) {
            let side = width.max(height);
            Some((side, side))
        } else {
            Some((width, height))
        }
    }

    /// How far in from the bounding box's left and right sides the DRAWN outline sits at
    /// mid-height, as a fraction of the node's width.
    ///
    /// Zero means the outline reaches the box there, which is the case for every box-like shape
    /// and also for circles, diamonds and hexagons — all of which touch their bounds at the side
    /// midpoints. It is NOT zero for shapes whose sides slant away from the box, and anchoring an
    /// edge at the box side for those leaves the arrowhead floating in empty space.
    ///
    /// Only the horizontal direction is reported. The vertical midpoints are on the outline for
    /// all of these shapes — a triangle's apex is at top-centre and its base spans the full
    /// width — so top/bottom anchors need no adjustment.
    #[must_use]
    pub fn horizontal_outline_inset_ratio(self) -> f32 {
        match self {
            // Apex at top-centre over a full-width base: at mid-height the triangle spans only
            // the middle half of its box, so each side is a quarter of the width in.
            Self::Triangle => 0.25,
            // One horizontal edge is inset by `SLANTED_SHAPE_INSET_RATIO` and the other is not,
            // so the slanted side has travelled half that distance by mid-height.
            Self::Trapezoid | Self::InvTrapezoid | Self::Parallelogram | Self::InvParallelogram => {
                SLANTED_SHAPE_INSET_RATIO / 2.0
            }
            _ => 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum ArrowType {
    #[default]
    Line,
    Arrow,
    OpenArrow,
    HalfArrowTop,
    HalfArrowBottom,
    HalfArrowTopReverse,
    HalfArrowBottomReverse,
    StickArrowTop,
    StickArrowBottom,
    StickArrowTopReverse,
    StickArrowBottomReverse,
    ThickArrow,
    DottedArrow,
    DottedOpenArrow,
    DottedCross,
    HalfArrowTopDotted,
    HalfArrowBottomDotted,
    HalfArrowTopReverseDotted,
    HalfArrowBottomReverseDotted,
    StickArrowTopDotted,
    StickArrowBottomDotted,
    StickArrowTopReverseDotted,
    StickArrowBottomReverseDotted,
    Circle,
    Cross,
    ThickLine,
    DottedLine,
    DoubleArrow,
    DoubleThickArrow,
    DoubleDottedArrow,
    /// Flowchart `o--o`: a circle on BOTH ends (bd-zdpwd).
    ///
    /// Distinct from [`Self::Circle`] (`--o`, end only) for the same reason [`Self::DoubleArrow`] is
    /// distinct from [`Self::Arrow`]: which ends carry a marker is the whole meaning of the edge, and
    /// collapsing the two spellings onto one variant loses it before any renderer can see it.
    CircleBoth,
    /// Flowchart `x--x`: a cross on BOTH ends (bd-zdpwd).
    CrossBoth,
    /// Flowchart `o==o`: circles on both ends AND a thick stroke (bd-lrl48).
    ///
    /// mermaid's `destructEndLink` strips the leading marker BEFORE reading the stroke, so the
    /// thickness comes from the `==` that remains. Reading it off the whole token instead loses the
    /// weight, which is what we did — `o==o` and `o--o` are different edges.
    ThickCircleBoth,
    /// Flowchart `x==x`: crosses on both ends AND a thick stroke (bd-lrl48).
    ThickCrossBoth,
    /// Flowchart `==o`: a circle on the END only, over a thick stroke (bd-lrl48).
    ///
    /// mermaid's link grammar is a PRODUCT of an end marker and a stroke weight — `[xo<]?` head,
    /// a `--`/`==`/`-.-` body, then one of `[-xo>]`. Every combination of the two is spellable, so
    /// an `ArrowType` set that carries `Circle` and `ThickLine` but no `ThickCircle` cannot name
    /// `A ==o B`. The parser used to answer `ThickLine` and drop the circle — and, worse, leave the
    /// `o` on the endpoint, so `A ==o B` built the node `o_B`.
    ThickCircle,
    /// Flowchart `==x`: a cross on the END only, over a thick stroke (bd-lrl48).
    ThickCross,
    /// Flowchart `-.-o`: a circle on the END only, over a dotted stroke (bd-lrl48).
    DottedCircle,
    /// Flowchart `o-.-o`: circles on both ends over a dotted stroke (bd-lrl48).
    DottedCircleBoth,
    /// Flowchart `x-.-x`: crosses on both ends over a dotted stroke (bd-lrl48).
    DottedCrossBoth,
    /// UML aggregation (`o--`): hollow diamond on the owning end. The diamond marks the *source*,
    /// so `AggregationReverse` is a distinct variant rather than a rendering flag.
    Aggregation,
    /// UML aggregation written target-first (`--o`).
    AggregationReverse,
    /// UML composition (`*--`): filled diamond on the owning end.
    Composition,
    /// UML composition written target-first (`--*`).
    CompositionReverse,
    /// UML inheritance (`<|--`): hollow triangle on the PARENT end, which is the source, since
    /// `Animal <|-- Dog` reads "Dog inherits Animal".
    Inheritance,
    /// UML inheritance written child-first (`--|>`), putting the parent — and the triangle — at the
    /// target end.
    InheritanceReverse,
    /// UML lollipop / provided interface (`A ()-- B`): a hollow socket on the SOURCE end (bd-lkm9i).
    ///
    /// mermaid's class grammar carries five relation types, not four — `{AGGREGATION, EXTENSION,
    /// COMPOSITION, DEPENDENCY, LOLLIPOP}` — and lollipop is the one this table had no spelling for,
    /// so `()--` fell through to the bare `--` and drew an anonymous line. Same "two declared forms,
    /// one picture" defect as `<--` (bd-lfucm) and `o--` (bd-92b6), in the same table.
    ///
    /// ⚠️ NOT [`Self::Circle`]. The flowchart `--o` circle is OPAQUE and smaller (r=5, refX -1);
    /// mermaid draws a lollipop as an explicitly `fill="transparent"` r=6 circle at refX 13/1.
    /// Collapsing them would put a filled ball where UML requires a hollow socket.
    Lollipop,
    /// UML lollipop written target-first (`A --() B`), putting the socket at the target end.
    LollipopReverse,
    /// Flowchart `~~~` (three or more tildes): a link that shapes the layout and is not drawn.
    ///
    /// Authors use it to place nodes — keep two in one rank order, pull one below another —
    /// without a visible connection, so it must reach the layout as an ordinary edge while every
    /// renderer leaves it out.
    Invisible,
}

impl ArrowType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Line => "---",
            Self::Arrow => "-->",
            Self::OpenArrow => "-)",
            Self::HalfArrowTop => "-|\\",
            Self::HalfArrowBottom => "-|/",
            Self::HalfArrowTopReverse => "/|-",
            Self::HalfArrowBottomReverse => "\\|-",
            Self::StickArrowTop => "-\\\\",
            Self::StickArrowBottom => "-//",
            Self::StickArrowTopReverse => "//-",
            Self::StickArrowBottomReverse => "\\\\-",
            Self::ThickArrow => "==>",
            Self::DottedArrow => "-.->",
            Self::DottedOpenArrow => "--)",
            Self::DottedCross => "--x",
            Self::HalfArrowTopDotted => "--|\\",
            Self::HalfArrowBottomDotted => "--|/",
            Self::HalfArrowTopReverseDotted => "/|--",
            Self::HalfArrowBottomReverseDotted => "\\|--",
            Self::StickArrowTopDotted => "--\\\\",
            Self::StickArrowBottomDotted => "--//",
            Self::StickArrowTopReverseDotted => "//--",
            Self::StickArrowBottomReverseDotted => "\\\\--",
            Self::Circle => "--o",
            Self::Cross => "-x",
            Self::ThickLine => "===",
            Self::DottedLine => "-.-",
            Self::DoubleArrow => "<-->",
            Self::DoubleThickArrow => "<==>",
            Self::DoubleDottedArrow => "<-.->",
            Self::CircleBoth => "o--o",
            Self::CrossBoth => "x--x",
            Self::ThickCircleBoth => "o==o",
            Self::ThickCrossBoth => "x==x",
            Self::ThickCircle => "==o",
            Self::ThickCross => "==x",
            Self::DottedCircle => "-.-o",
            Self::DottedCircleBoth => "o-.-o",
            Self::DottedCrossBoth => "x-.-x",
            Self::Aggregation => "o--",
            Self::AggregationReverse => "--o",
            Self::Composition => "*--",
            Self::CompositionReverse => "--*",
            Self::Inheritance => "<|--",
            Self::InheritanceReverse => "--|>",
            Self::Lollipop => "()--",
            Self::LollipopReverse => "--()",
            Self::Invisible => "~~~",
        }
    }
}

/// Key modifier for ER entity attributes.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum IrAttributeKey {
    /// Primary key
    Pk,
    /// Foreign key
    Fk,
    /// Unique key
    Uk,
    /// No key modifier
    #[default]
    None,
}

/// An attribute/member of an ER entity.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrEntityAttribute {
    /// Data type of the attribute (e.g., "int", "string", "varchar(255)")
    pub data_type: String,
    /// Name of the attribute
    pub name: String,
    /// Every key modifier on the attribute, in source order; empty when it has none.
    ///
    /// A LIST, not one key (bd-nryyc). `string a PK, FK` is the canonical way to spell a column
    /// that is both a primary and a foreign key — a junction table's whole point — and mermaid
    /// carries it as `keys: ['PK','FK']`. A single field could keep only the last one, and the
    /// parser in front of it dropped the rest into `comment`, so the row drew `FK string a PK,`.
    pub keys: Vec<IrAttributeKey>,
    /// Optional comment/description
    pub comment: Option<String>,
}

impl IrEntityAttribute {
    /// The key cell exactly as mermaid draws it, with this renderer's trailing space.
    ///
    /// mermaid's ER renderer writes `attribute.keys.join()` — `Array.prototype.join` with NO
    /// separator argument, which is `,` — so two keys are one token `PK,FK`, not `PK FK`. That
    /// matters beyond looks: the cross-engine text gate compares TOKENS, so a space here would
    /// read as two tokens the incumbent never emitted.
    ///
    /// Borrows for the common zero- and one-key cases; only a composite key allocates.
    #[must_use]
    pub fn key_prefix(&self) -> Cow<'static, str> {
        match self.keys.as_slice() {
            [] => Cow::Borrowed(""),
            [single] => Cow::Borrowed(match single {
                IrAttributeKey::Pk => "PK ",
                IrAttributeKey::Fk => "FK ",
                IrAttributeKey::Uk => "UK ",
                IrAttributeKey::None => "",
            }),
            many => {
                let mut out = String::with_capacity(many.len() * 3);
                for (index, key) in many.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(match key {
                        IrAttributeKey::Pk => "PK",
                        IrAttributeKey::Fk => "FK",
                        IrAttributeKey::Uk => "UK",
                        IrAttributeKey::None => "",
                    });
                }
                out.push(' ');
                Cow::Owned(out)
            }
        }
    }

    /// The attribute's fields in the order mermaid lays them out: type, name, key, comment.
    ///
    /// ⚠️ ONE COMPOSITION, FIVE CONSUMERS. This string was built independently in both fm-render-svg
    /// writers, in fm-render-canvas, in fm-render-term, and in fm-layout's `er_attribute_row_width`
    /// — five copies of the same five lines. They had already drifted once: the streaming SVG writer
    /// appended the comment and the `Element` writer did not, so whether an author's comment appeared
    /// depended on `embed_theme_css`. Unifying here is what stops the next drift, and it is a
    /// precondition for splitting the row into real cells (bd-xxvch), because the cells must be in
    /// this order too.
    ///
    /// ⚠️ THE ORDER IS mermaid's, AND IT IS NOT THE ONE WE USED. Measured in Chromium 151 against the
    /// pinned 11.15.0 bundle, an attribute renders as column cells at fixed offsets:
    ///
    /// ```text
    ///   int    x=29     id     x=93    PK   x=158     y=68
    ///   string x=29     name   x=93                   y=111
    ///   string x=29     email  x=93    UK   x=158     y=154
    /// ```
    ///
    /// so the key comes LAST. We led with it — `PK int id` — putting the modifier where mermaid puts
    /// the type. This returns `int id PK`.
    ///
    /// ⚠️ STILL ONE STRING, NOT CELLS. mermaid draws three separate text elements; we draw one run.
    /// That remains the open half of bd-xxvch and is deliberately not pretended away here: fixing the
    /// ORDER is complete and testable on its own, fixing the FUSION needs per-column measurement
    /// across all five consumers at once.
    #[must_use]
    pub fn display_row(&self) -> String {
        // ⚠️ THE KEY COMES FROM `key_cell`, NOT `display_cells`. The borrowed cell form cannot build
        // the comma-joined composite `PK,FK` and returns "" for it, so joining `display_cells`
        // directly would DROP a junction table's key — reintroducing bd-nryyc exactly. Composing
        // from `key_cell` keeps the row lossless; a cell-drawing renderer must do the same.
        let key = self.key_cell();
        let cells: [&str; 4] = [
            self.data_type.as_str(),
            self.name.as_str(),
            key.as_ref(),
            self.comment.as_deref().unwrap_or(""),
        ];
        let mut row = String::new();
        for cell in cells {
            if cell.is_empty() {
                continue;
            }
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(cell);
        }
        row
    }

    /// The attribute's four cells in mermaid's column order: type, name, key, comment.
    ///
    /// ⚠️ THE CELLS ARE THE DEFINITION; `display_row` is their space-joined form. Keeping the row a
    /// DERIVED value is the point: a renderer that draws cells and a renderer that draws one string
    /// cannot disagree about content, only about layout. Splitting the row into real columns
    /// (bd-xxvch) is a change of PRESENTATION from here, not of meaning.
    ///
    /// An absent cell is the empty string rather than a missing entry, so the columns keep their
    /// positions — mermaid leaves the key column blank for an unkeyed attribute rather than shifting
    /// the name into it.
    #[must_use]
    pub fn display_cells(&self) -> [&str; 4] {
        // `key_prefix` carries a TRAILING space from its historical leading position; the cell form
        // has no separator of its own.
        let key = match self.keys.as_slice() {
            [] => "",
            [IrAttributeKey::Pk] => "PK",
            [IrAttributeKey::Fk] => "FK",
            [IrAttributeKey::Uk] => "UK",
            [IrAttributeKey::None] => "",
            // A composite key allocates in `key_prefix`; the borrowed cell form cannot, so the
            // caller that needs it goes through `composite_key_cell`.
            _ => "",
        };
        [
            self.data_type.as_str(),
            self.name.as_str(),
            key,
            self.comment.as_deref().unwrap_or(""),
        ]
    }

    /// The key cell as an owned string, including the comma-joined composite form.
    ///
    /// `display_cells` borrows and therefore cannot build `PK,FK`; this is the allocating companion
    /// for the (rare) composite case, and it is what `display_row` and any cell-drawing renderer must
    /// use so a junction table's key is not silently dropped — the defect bd-nryyc was filed for.
    #[must_use]
    pub fn key_cell(&self) -> Cow<'_, str> {
        match self.keys.as_slice() {
            [] | [IrAttributeKey::None] => Cow::Borrowed(""),
            [single] => Cow::Borrowed(match single {
                IrAttributeKey::Pk => "PK",
                IrAttributeKey::Fk => "FK",
                IrAttributeKey::Uk => "UK",
                IrAttributeKey::None => "",
            }),
            many => {
                let mut out = String::with_capacity(many.len() * 3);
                for (index, key) in many.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(match key {
                        IrAttributeKey::Pk => "PK",
                        IrAttributeKey::Fk => "FK",
                        IrAttributeKey::Uk => "UK",
                        IrAttributeKey::None => "",
                    });
                }
                Cow::Owned(out)
            }
        }
    }
}

/// Visible separation between attribute columns, including at compact font sizes.
/// Layout and every cell-drawing renderer must pass this same value into [`er_cell_columns`].
#[must_use]
pub fn er_cell_gutter(attr_font_size: f32) -> f32 {
    (attr_font_size * 0.9).max(10.0)
}

/// Column geometry for one entity's attribute cells: the x offset of each of the four columns
/// relative to the first cell's left edge, and the total width out to the right edge of the last
/// non-empty column.
///
/// ⚠️ **THIS LIVES HERE BECAUSE LAYOUT AND THE RENDERERS MUST AGREE ON IT.** The entity box is sized
/// by `fm-layout`; the cells are placed by the renderers. Sizing the box from the widest *fused* row
/// while drawing *columns* is not a rounding disagreement — the columns are built from the widest
/// cell in each column across every attribute, so an entity whose widest type and widest name belong
/// to different attributes lays out wider than any single row measures. Observed, before this was
/// shared, on `T { verylongtypename a / t verylongattributename PK }`: the box ended at x=250.56 and
/// the `PK` cell was drawn at x=310.20, sixty pixels outside its own entity. That is the same class
/// of defect as bd-nryyc and bd-jerh, which is why there is exactly one definition of it.
///
/// `scale` converts `metrics`' own font size to the size the cells actually render at; `gutter` is
/// [`er_cell_gutter`].
#[must_use]
pub fn er_cell_columns(
    members: &[IrEntityAttribute],
    metrics: &FontMetrics,
    scale: f32,
    gutter: f32,
) -> ([f32; 4], f32) {
    let mut widths = [0.0_f32; 4];
    for attr in members {
        // The deterministic metrics approximate unweighted glyph advances. Browser system fonts
        // need some slack, and SVG emphasizes every cell of a key row in bold. Measured at the
        // default 12px size, `string` occupied 34.45px normally and 40.05px in bold against a
        // 30.36px estimate; the old 6px gutter was entirely consumed before the next column.
        // Fixed-width fonts retain their exact advances, including when drawn in bold.
        let width_allowance = if metrics.config().preset == FontPreset::Monospace {
            1.0
        } else if attr.keys.is_empty() {
            1.15
        } else {
            1.15 * 1.18
        };
        let key = attr.key_cell();
        let cells: [&str; 4] = [
            attr.data_type.as_str(),
            attr.name.as_str(),
            key.as_ref(),
            attr.comment.as_deref().unwrap_or(""),
        ];
        for (index, cell) in cells.iter().enumerate() {
            if !cell.is_empty() {
                let measured = metrics.estimate_multiline_width(cell) * scale * width_allowance;
                let preserved = if metrics.config().preset == FontPreset::Monospace {
                    measured
                } else {
                    metrics.estimate_preserved_width(
                        cell,
                        metrics.font_size() * scale,
                        metrics.avg_char_width(),
                    ) * if attr.keys.is_empty() { 1.0 } else { 1.18 }
                };
                widths[index] = widths[index].max(measured.max(preserved));
            }
        }
    }
    let mut offsets = [0.0_f32; 4];
    let mut cursor = 0.0_f32;
    let mut right_edge = 0.0_f32;
    for index in 0..4 {
        offsets[index] = cursor;
        if widths[index] > 0.0 {
            right_edge = cursor + widths[index];
            cursor = right_edge + gutter;
        }
    }
    (offsets, right_edge)
}

/// One visible text run in an ER table. A missing column identifies a centered entity title;
/// attribute cells use the table's shared column offsets and retain their authored row breaks.
#[derive(Debug, Clone, PartialEq)]
pub struct ErCardText {
    pub text: String,
    pub center_y: f32,
    pub font_size: f32,
    pub column: Option<usize>,
    pub emphasized: bool,
}

/// The vertical extent of one complete attribute, including every line of its cells.
/// Alternating table surfaces follow attributes, so a multiline comment never looks like
/// several unrelated rows and the following attribute keeps its own band.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ErCardAttributeRow {
    pub top: f32,
    pub height: f32,
}

/// Quiet table surfaces derived from the node's own palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErCardPalette {
    pub header_fill: String,
    pub alternate_fill: String,
}

impl ErCardPalette {
    /// Keep readable theme text on both surfaces, including high-contrast themes. Unknown
    /// paints and already unreadable combinations receive no decorative recoloring. Callers
    /// omit these surfaces when the author supplies a node fill.
    #[must_use]
    pub fn new(fill: &str, border: &str, text: &str) -> Option<Self> {
        let fill = mindmap::hex_rgb(fill)?;
        let border = mindmap::hex_rgb(border)?;
        let text_luminance = shape_color_luminance(mindmap::hex_rgb(text)?);
        let base_contrast = shape_color_contrast(text_luminance, shape_color_luminance(fill));
        if base_contrast < 4.5 {
            return None;
        }
        let minimum_contrast = if base_contrast >= 7.0 { 7.0 } else { 4.5 };
        let surface = |weight| {
            (1..=weight)
                .rev()
                .map(|weight| mix_shape_colors(fill, border, weight))
                .find(|&mixed| {
                    shape_color_contrast(text_luminance, shape_color_luminance(mixed))
                        >= minimum_contrast
                })
                .map(|[r, g, b]| format!("#{r:02x}{g:02x}{b:02x}"))
        };
        Some(Self {
            header_fill: surface(15)?,
            alternate_fill: surface(6)?,
        })
    }
}

/// Complete measured ER table geometry shared by layout and every graphical backend.
#[derive(Debug, Clone, PartialEq)]
pub struct ErCardLayout {
    pub text: Vec<ErCardText>,
    pub attribute_rows: Vec<ErCardAttributeRow>,
    pub column_offsets: [f32; 4],
    pub header_height: f32,
    pub width: f32,
    pub height: f32,
}

impl ErCardLayout {
    pub const PADDING_X: f32 = 8.0;
    pub const MIN_ATTRIBUTE_FONT_SIZE: f32 = 8.0;

    #[must_use]
    pub fn new(
        members: &[IrEntityAttribute],
        name: &str,
        metrics: &FontMetrics,
        declared_font_size: Option<&str>,
        min_attribute_font_size: f32,
    ) -> Self {
        let declared_font_size = declared_font_size.and_then(|raw| {
            raw.trim()
                .trim_end_matches("px")
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|size| size.is_finite() && *size > 0.0 && *size <= 512.0)
        });
        let font_size = declared_font_size.unwrap_or(metrics.font_size());
        let attribute_font_size =
            declared_font_size.unwrap_or((font_size * 0.8).max(min_attribute_font_size));
        let line_height = metrics.config().line_height.max(1.3);
        let title_pitch = font_size * line_height;
        let row_pitch = attribute_font_size * line_height;
        let name_lines: Vec<_> = name.split('\n').collect();
        // Give the heading equal breathing room above and below, independently of body rows.
        let header_height = title_pitch * name_lines.len() as f32 + font_size * 0.5;
        let mut text: Vec<_> = name_lines
            .into_iter()
            .enumerate()
            .map(|(line, value)| ErCardText {
                text: value.trim_end_matches('\r').to_owned(),
                center_y: font_size * 0.25 + title_pitch * (line as f32 + 0.5),
                font_size,
                column: None,
                emphasized: true,
            })
            .collect();
        let scale = attribute_font_size / metrics.font_size().max(1.0);
        let (column_offsets, body_width) =
            er_cell_columns(members, metrics, scale, er_cell_gutter(attribute_font_size));
        let mut center_y = header_height + attribute_font_size * 0.9;
        let mut attribute_rows = Vec::with_capacity(members.len());
        for member in members {
            let key = member.key_cell();
            let cells = [
                member.data_type.as_str(),
                member.name.as_str(),
                key.as_ref(),
                member.comment.as_deref().unwrap_or(""),
            ];
            let lines = cells.map(|cell| cell.split('\n').collect::<Vec<_>>());
            let row_count = lines.iter().map(Vec::len).max().unwrap_or(1);
            let top = (center_y - row_pitch * 0.5).max(header_height);
            attribute_rows.push(ErCardAttributeRow {
                top,
                height: center_y + (row_count as f32 - 0.5) * row_pitch - top,
            });
            for row in 0..row_count {
                for (column, cell_lines) in lines.iter().enumerate() {
                    let Some(value) = cell_lines.get(row).filter(|value| !value.is_empty()) else {
                        continue;
                    };
                    text.push(ErCardText {
                        text: value.trim_end_matches('\r').to_owned(),
                        center_y,
                        font_size: attribute_font_size,
                        column: Some(column),
                        emphasized: !member.keys.is_empty(),
                    });
                }
                center_y += row_pitch;
            }
        }
        let heading_width =
            metrics.estimate_preserved_width(name, font_size, metrics.avg_char_width()) * 1.18;
        Self {
            text,
            attribute_rows,
            column_offsets,
            header_height,
            width: (body_width.max(heading_width) + 2.0 * Self::PADDING_X).max(100.0),
            height: center_y.max(header_height + font_size * 0.5),
        }
    }
}

// ── Class-diagram member types ─────────────────────────────────────────

/// Rewrite mermaid's `~T~` generic-type spelling into the `<T>` a class body actually displays.
///
/// mermaid keeps the tildes in its db (`id: "List~int~ items"`) and rewrites them only when the
/// member is drawn, so our IR keeps them too and every renderer calls this on the way out. It is a
/// straight port of the incumbent's `parseGenericTypes`, measured — not read — against the pinned
/// 11.15.0 bundle by `scripts/headtohead/class_generics_battery.mjs`, whose 22 rows are the fixture
/// `crates/fm-render-svg/tests/fixtures/mermaid_class_generics.tsv`.
///
/// The rewrite is NOT "replace each `~…~` pair", which is what a spelling table would say, and the
/// difference is visible on inputs people really write:
///
/// * `List~int~ items` → `List<int> items` — the documented case.
/// * `List~List~int~~ nested` → `List<List<int>> nested` — the OUTERMOST pair converts first, and
///   nesting falls out of repeating that on the result.
/// * `a~T~ b~U~` → `a<T< b>U>` — same loop, and it is why "each pair" is the wrong model.
/// * `weird~ x` → unchanged — a lone tilde is left alone.
/// * `Map~String, int~ lookup` → `Map<String, int> lookup` — a comma inside the group is rejoined
///   first, but only when it splits the string into exactly two one-tilde halves, which is why
///   `Pair~A, B, C~ p` stays as written.
///
/// Borrows when there is no tilde to rewrite, which is every member in a diagram that uses no
/// generics at all.
#[must_use]
pub fn parse_generic_types(input: &str) -> Cow<'_, str> {
    if memchr::memchr(b'~', input.as_bytes()).is_none() {
        return Cow::Borrowed(input);
    }

    // mermaid splits on commas KEEPING the separators (`input.split(/(,)/)`), because a group that
    // spans a comma has to be put back together before it can be recognised as a group at all.
    let bytes = input.as_bytes();
    let mut sets: Vec<&str> = Vec::new();
    let mut start = 0;
    for comma in memchr::memchr_iter(b',', bytes) {
        sets.push(&input[start..comma]);
        sets.push(",");
        start = comma + 1;
    }
    sets.push(&input[start..]);

    let mut pieces: Vec<String> = Vec::with_capacity(sets.len());
    let mut index = 0;
    while index < sets.len() {
        let mut this = Cow::Borrowed(sets[index]);
        // A separator whose two neighbours each hold EXACTLY one tilde is a group that the split
        // cut in half; rejoin it and drop the half already emitted. Any other count leaves the
        // comma alone, which is what keeps `Pair~A, B, C~ p` as written.
        if sets[index] == ","
            && index > 0
            && index + 1 < sets.len()
            && tilde_count(sets[index - 1]) == 1
            && tilde_count(sets[index + 1]) == 1
        {
            this = Cow::Owned(format!("{},{}", sets[index - 1], sets[index + 1]));
            index += 1;
            pieces.pop();
        }
        pieces.push(rewrite_outermost_tilde_pairs(&this));
        index += 1;
    }

    Cow::Owned(pieces.concat())
}

fn tilde_count(input: &str) -> usize {
    memchr::memchr_iter(b'~', input.as_bytes()).count()
}

/// Replace the FIRST and LAST tilde with `<` and `>`, then repeat on the result until fewer than
/// two remain. `~` is ASCII, so both indices are char boundaries.
fn rewrite_outermost_tilde_pairs(input: &str) -> String {
    let mut current = input.to_string();
    loop {
        let bytes = current.as_bytes();
        let (Some(first), Some(last)) = (memchr::memchr(b'~', bytes), memchr::memrchr(b'~', bytes))
        else {
            return current;
        };
        if first == last {
            return current;
        }
        let mut next = String::with_capacity(current.len());
        next.push_str(&current[..first]);
        next.push('<');
        next.push_str(&current[first + 1..last]);
        next.push('>');
        next.push_str(&current[last + 1..]);
        current = next;
    }
}

/// A class member's NAME as it is displayed, with generics rewritten the way mermaid does it.
///
/// ⚠️ FIELD BY FIELD, NOT ON THE WHOLE ROW. mermaid stores a method's name and its parameter list
/// as separate db fields and rewrites each on its own, so `+f~T(x~) void` keeps BOTH tildes —
/// neither field holds two. Our IR keeps the parameter list inside `name` as `id(params)`, so this
/// splits it back apart at the LAST `(` (mermaid's own greedy split: `f(a)(b)` is id `f(a)`,
/// parameters `b`) and rewrites the two halves independently. Running the rewrite over the joined
/// row instead would pair a tilde in the name with one in the parameters and invent a group the
/// incumbent does not see.
#[must_use]
pub fn class_member_display_name(name: &str, is_method: bool) -> Cow<'_, str> {
    if !is_method || !name.ends_with(')') {
        return parse_generic_types(name);
    }
    let Some(open) = memchr::memrchr(b'(', name.as_bytes()) else {
        return parse_generic_types(name);
    };
    let head = parse_generic_types(&name[..open]);
    let parameters = parse_generic_types(&name[open + 1..name.len() - 1]);
    if matches!(head, Cow::Borrowed(_)) && matches!(parameters, Cow::Borrowed(_)) {
        return Cow::Borrowed(name);
    }
    Cow::Owned(format!("{head}({parameters})"))
}

/// The CSS mermaid emits for a method's UML classifier, or `None` when it has none (bd-r2gll).
///
/// ⚠️ THE CLASSIFIER IS A STYLE, NOT A CHARACTER, and that is the whole divergence. UML underlines
/// a static member and italicises an abstract one; mermaid follows it exactly. Measured on the
/// pinned 11.15.0 bundle through `ClassMember.getDisplayDetails()` and recorded in
/// `crates/fm-render-svg/tests/fixtures/mermaid_class_methods.tsv`:
///
/// ```text
///   member                 displayText            cssStyle
///   +getName()$ String     +getName() : String    text-decoration:underline;
///   +getName()* String     +getName() : String    font-style:italic;
/// ```
///
/// Note what the display column does NOT contain: there is no `$` and no `*` anywhere in it. Every
/// row builder in this workspace appended the raw marker to the text instead, so `+getStatic()$ :
/// String` was drawn where mermaid draws an underlined `+getStatic() : String` — the same member
/// reading as a different NAME.
///
/// ⚠️ BOTH HALVES OR NEITHER. Dropping the character without emitting the style destroys the
/// information it carried (static vs abstract) and is strictly worse than the divergence it
/// replaces. A caller that cannot express the style — a plain-text terminal grid — must therefore
/// KEEP the character rather than call this and discard the result.
#[must_use]
pub const fn class_member_classifier_css(
    is_static: bool,
    is_abstract: bool,
) -> Option<&'static str> {
    // Abstract first, matching the order every row builder already used. The parser sets these from
    // a single marker byte, so they are mutually exclusive in practice.
    if is_abstract {
        Some("font-style:italic")
    } else if is_static {
        Some("text-decoration:underline")
    } else {
        None
    }
}

/// Visibility modifier for a class member.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum ClassVisibility {
    #[default]
    Unmarked,
    Public,
    Private,
    Protected,
    Package,
}

/// Whether a class member is an attribute (field) or a method (operation).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum ClassMemberKind {
    #[default]
    Attribute,
    Method,
}

/// A single class member (attribute or method).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrClassMember {
    pub visibility: ClassVisibility,
    pub kind: ClassMemberKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_type: Option<String>,
    pub is_static: bool,
    pub is_abstract: bool,
}

impl IrClassMember {
    /// The complete UML row displayed and measured by every graphical backend.
    #[must_use]
    pub fn display_text(&self, is_method: bool) -> String {
        let visibility = match self.visibility {
            ClassVisibility::Unmarked => "",
            ClassVisibility::Public => "+",
            ClassVisibility::Private => "-",
            ClassVisibility::Protected => "#",
            ClassVisibility::Package => "~",
        };
        let mut text = format!(
            "{visibility}{}",
            class_member_display_name(&self.name, is_method)
        );
        if let Some(return_type) = &self.return_type {
            text.push_str(" : ");
            text.push_str(&parse_generic_types(return_type));
        }
        text
    }
}

/// A class row's role determines its alignment and typographic emphasis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassCompartmentRowKind {
    Stereotype,
    Name,
    Attribute,
    Method,
}

/// One complete class label, positioned relative to the top of its node.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassCompartmentRow {
    pub text: String,
    pub center_y: f32,
    pub font_size: f32,
    pub kind: ClassCompartmentRowKind,
    pub italic: bool,
    pub underline: bool,
}

impl ClassCompartmentRow {
    #[must_use]
    pub fn centered(&self) -> bool {
        matches!(
            self.kind,
            ClassCompartmentRowKind::Stereotype | ClassCompartmentRowKind::Name
        )
    }
}

/// Shared geometry for a UML card: a distinct header and two aligned member compartments.
///
/// Layout reserves this exact height and renderers consume these exact row centers. Empty
/// attribute or method compartments retain a small amount of space, while authored members
/// are never dropped because a renderer independently guessed a different line height.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassCompartmentLayout {
    pub rows: Vec<ClassCompartmentRow>,
    pub header_height: f32,
    pub separator_ys: [f32; 2],
    pub height: f32,
}

impl ClassCompartmentLayout {
    pub const PADDING_X: f32 = 8.0;

    #[must_use]
    pub fn new(meta: &IrClassNodeMeta, class_name: &str, font_size: f32, line_height: f32) -> Self {
        Self::with_font_size_override(meta, class_name, font_size, line_height, None)
    }

    /// Resolve an authored node font size before measuring the compartment stack.
    ///
    /// An inline CSS size applies to every class row, including the otherwise smaller
    /// stereotype and members. Their line boxes and the surrounding padding must grow with
    /// that actual size; replacing glyph sizes after positioning rows makes them overlap.
    #[must_use]
    pub fn with_font_size_override(
        meta: &IrClassNodeMeta,
        class_name: &str,
        font_size: f32,
        line_height: f32,
        declared_font_size: Option<&str>,
    ) -> Self {
        let declared_font_size = declared_font_size.and_then(|raw| {
            raw.trim()
                .trim_end_matches("px")
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|size| size.is_finite() && *size > 0.0 && *size <= 512.0)
        });
        let font_size = declared_font_size.unwrap_or(font_size);
        let font_size = if font_size.is_finite() && font_size > 0.0 {
            font_size
        } else {
            15.0
        };
        let line_height = if line_height.is_finite() && line_height > 0.0 {
            line_height
        } else {
            1.5
        };
        let mut rows = Vec::with_capacity(meta.attributes.len() + meta.methods.len() + 2);
        let mut cursor = font_size * 0.5;
        if let Some(stereotype) = &meta.stereotype {
            let size = declared_font_size.unwrap_or(font_size * 0.85);
            let row_height = size * line_height;
            rows.push(ClassCompartmentRow {
                text: stereotype.label().into_owned(),
                center_y: cursor + row_height * 0.5,
                font_size: size,
                kind: ClassCompartmentRowKind::Stereotype,
                italic: true,
                underline: false,
            });
            cursor += row_height;
        }
        let name_height = font_size * line_height;
        rows.push(ClassCompartmentRow {
            text: meta.display_header(class_name).into_owned(),
            center_y: cursor + name_height * 0.5,
            font_size,
            kind: ClassCompartmentRowKind::Name,
            italic: false,
            underline: false,
        });
        cursor += name_height + font_size * 0.5;
        let header_height = cursor;
        let member_size = declared_font_size.unwrap_or(font_size * 0.9);
        let member_height = member_size * line_height;
        let section_padding = font_size * 0.4;
        let mut separator_ys = [header_height; 2];
        for (section, members) in [&meta.attributes, &meta.methods].into_iter().enumerate() {
            cursor += section_padding;
            for member in members {
                let is_method = section == 1;
                let classifier = is_method
                    .then(|| class_member_classifier_css(member.is_static, member.is_abstract))
                    .flatten();
                rows.push(ClassCompartmentRow {
                    text: member.display_text(is_method),
                    center_y: cursor + member_height * 0.5,
                    font_size: member_size,
                    kind: if is_method {
                        ClassCompartmentRowKind::Method
                    } else {
                        ClassCompartmentRowKind::Attribute
                    },
                    italic: classifier == Some("font-style:italic"),
                    underline: classifier == Some("text-decoration:underline"),
                });
                cursor += member_height;
            }
            cursor += section_padding;
            if section == 0 {
                separator_ys[1] = cursor;
            }
        }
        Self {
            rows,
            header_height,
            separator_ys,
            height: cursor,
        }
    }
}

/// A journey step's actors, as the AUTHOR wrote them (bd-mq273).
///
/// ⚠️ THE CSS CLASSES CANNOT CARRY THIS, which is the whole reason the field exists. The parser also
/// records each actor as `journey-actor-<name>` for styling, and a class name may not contain a
/// space — `normalize_compound_identifier` turns `Big Corp` into `Big_Corp`. Anything that recovers
/// the actor from that class therefore announces or draws an underscore the author never typed, and
/// `Big_Corp` is indistinguishable from a genuine underscore, so the mapping cannot be undone.
///
/// The classes stay for styling. Text that a reader or a screen reader sees comes from here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub struct IrJourneyNodeMeta {
    /// Actors in source order, each exactly as written, already split on `,` and trimmed.
    pub actors: Vec<String>,
}

/// Stereotype annotation for a class (e.g., `<<interface>>`, `<<abstract>>`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum ClassStereotype {
    Interface,
    Abstract,
    Enum,
    Service,
    Custom(String),
}

impl ClassStereotype {
    /// The text a renderer draws for this stereotype, e.g. `«interface»` (bd-d48wi).
    ///
    /// Centralised because this mapping was forked FOUR ways — twice in fm-render-svg, once each in
    /// fm-render-canvas and fm-render-term — and fm-layout now needs it too, to MEASURE the box the
    /// renderers draw this string into. A fifth copy in the sizing path is the one that cannot be
    /// allowed to drift: if the measured text and the drawn text disagree, the class renderers drop
    /// any row that falls outside the box rather than growing it, so the divergence deletes output
    /// instead of merely looking wrong.
    ///
    /// ⚠️ GUILLEMETS, NOT THE ASCII ANGLES THE AUTHOR TYPED. mermaid 11.15.0 draws `«interface»`,
    /// not `<<interface>>` — measured in Chromium 151 against the pinned bundle, reading the drawn
    /// text of every stereotype form (in-block, the `<<interface>> Name` statement, and a custom
    /// word). `<<…>>` is INPUT SYNTAX; the guillemets are the UML convention it stands for.
    ///
    /// ⚠️ AND `Custom` HELD THE INNER TEXT ALL ALONG, so it rendered BARE. The old comment here
    /// claimed "the author already wrote their own delimiters" and returned the payload verbatim —
    /// but `class_stereotype_from_annotation` builds `Custom` from the annotation body with `<<`
    /// and `>>` already stripped, so `<<Frobnicator>>` drew as `Frobnicator`, a stereotype
    /// indistinguishable from a member row. Both spellings now get the same decoration, which is
    /// what the reference does for a custom word as much as for a known one.
    ///
    /// Returns `Cow` because the four known stereotypes are still static strings and only `Custom`
    /// has to build one.
    #[must_use]
    pub fn label(&self) -> Cow<'_, str> {
        match self {
            Self::Interface => Cow::Borrowed("«interface»"),
            Self::Abstract => Cow::Borrowed("«abstract»"),
            Self::Enum => Cow::Borrowed("«enumeration»"),
            Self::Service => Cow::Borrowed("«service»"),
            Self::Custom(text) => Cow::Owned(format!("«{text}»")),
        }
    }
}

/// Class-diagram-specific metadata for a node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrClassNodeMeta {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<IrClassMember>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<IrClassMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stereotype: Option<ClassStereotype>,
    /// Generic type parameters, e.g. `["T"]` for `List~T~`, `["K","V"]` for `Map~K,V~`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generics: Vec<String>,
}

impl IrClassNodeMeta {
    /// Whether this class needs its header and compartment renderer, even without members.
    #[must_use]
    pub fn has_compartments(&self) -> bool {
        !self.attributes.is_empty()
            || !self.methods.is_empty()
            || self.stereotype.is_some()
            || !self.generics.is_empty()
    }

    /// The displayed class name, including generic parameters in declaration order.
    ///
    /// Layout and every renderer use the same header so a generic declaration is both measured
    /// and drawn in full. A name without type parameters stays borrowed.
    #[must_use]
    pub fn display_header<'a>(&self, class_name: &'a str) -> Cow<'a, str> {
        if self.generics.is_empty() {
            Cow::Borrowed(class_name)
        } else {
            Cow::Owned(format!("{class_name}<{}>", self.generics.join(", ")))
        }
    }
}

/// C4-diagram-specific metadata for a node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrC4NodeMeta {
    pub element_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub technology: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The typographic role of a row in a C4 card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum C4CardRowKind {
    Stereotype,
    Name,
    Technology,
    Description,
}

/// A complete, wrapped C4 text row, positioned relative to the card's top edge.
#[derive(Debug, Clone, PartialEq)]
pub struct C4CardRow {
    pub text: String,
    pub center_y: f32,
    pub font_size: f32,
    pub kind: C4CardRowKind,
}

/// Shared text geometry for C4 cards in layout, SVG, Canvas, and GPU plans.
///
/// Descriptions grow the card vertically instead of turning it into a page-wide strip. Every
/// authored word survives wrapping, and the measured rows are the rows both renderers draw.
#[derive(Debug, Clone, PartialEq)]
pub struct C4CardLayout {
    pub rows: Vec<C4CardRow>,
    pub width: f32,
    pub height: f32,
    pub padding: f32,
}

impl C4CardLayout {
    /// Measure a card, or reflow its content into an already positioned card's width.
    /// An authored CSS font size applies to all rows, matching the text style cascade.
    #[must_use]
    pub fn new(
        meta: &IrC4NodeMeta,
        name: &str,
        shape: NodeShape,
        metrics: &FontMetrics,
        width: Option<f32>,
        declared_font_size: Option<&str>,
    ) -> Self {
        let declared_font_size = declared_font_size.and_then(|raw| {
            raw.trim()
                .trim_end_matches("px")
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|size| size.is_finite() && *size > 0.0 && *size <= 512.0)
        });
        let font_size = declared_font_size.unwrap_or(metrics.font_size());
        let padding = font_size * 1.2;
        let small_font = declared_font_size.unwrap_or((font_size * 0.78).max(8.0));
        let body_font = declared_font_size.unwrap_or((font_size * 0.85).max(8.0));
        let mut sections = Vec::with_capacity(4);
        if !meta.element_type.trim().is_empty() {
            sections.push((
                format!("<<{}>>", meta.element_type),
                small_font,
                C4CardRowKind::Stereotype,
            ));
        }
        sections.push((name.to_string(), font_size, C4CardRowKind::Name));
        if let Some(technology) = meta.technology.as_deref().filter(|s| !s.trim().is_empty()) {
            sections.push((
                format!("[{technology}]"),
                small_font,
                C4CardRowKind::Technology,
            ));
        }
        if let Some(description) = meta.description.as_deref().filter(|s| !s.trim().is_empty()) {
            sections.push((
                description.to_string(),
                body_font,
                C4CardRowKind::Description,
            ));
        }

        let body_width_ratio = match shape {
            NodeShape::Parallelogram | NodeShape::InvParallelogram => {
                1.0 - 2.0 * SLANTED_SHAPE_INSET_RATIO
            }
            _ => 1.0,
        };
        // The content cap scales with the chosen face, so a larger requested font remains
        // readable. A short card retains a useful minimum width beside its longer siblings.
        let natural_width = sections
            .iter()
            .map(|(text, size, _)| {
                (metrics.estimate_preserved_width(text, *size, metrics.avg_char_width())
                    + 2.0 * padding)
                    / body_width_ratio
            })
            .fold(font_size * 12.0, f32::max)
            .min(font_size * 21.0);
        let width = width
            .filter(|width| width.is_finite() && *width > 2.0 * padding)
            .unwrap_or(natural_width);
        // Queue cards use a parallelogram: keep every row inside both slanted sides, including
        // rows near the top and bottom where a full bounding-box width would cross the outline.
        let available = (width * body_width_ratio - 2.0 * padding).max(font_size);
        let mut rows = Vec::new();
        let mut cursor = padding;
        for (text, size, kind) in sections {
            if !rows.is_empty() {
                cursor += if kind == C4CardRowKind::Description {
                    font_size * 0.5
                } else {
                    font_size * 0.2
                };
            }
            let row_metrics = FontMetrics::new(FontMetricsConfig {
                font_size: size,
                ..metrics.config().clone()
            });
            // The `<<type>>` stereotype is a single token mermaid never wraps: it draws it as one
            // `.text("<<" + typeC4Shape.text + ">>")`. Keep it on one line so a long external type
            // like `<<external_container_queue>>` stays whole instead of splitting into `<<…` + `>>`
            // (which read as no `<<…>>` label at all). The card width already folds in its measured
            // width above, so a single line fits.
            let lines = if kind == C4CardRowKind::Stereotype {
                vec![text]
            } else {
                // Leave room for actual system-font advances and the emphasized name. The width
                // estimator intentionally remains deterministic rather than depending on a browser.
                let mut wrap_width = available / 1.4;
                let mut lines = row_metrics.wrap_to_width(&text, wrap_width);
                // A fixed allowance alone cannot cover runs of wide glyphs or a condensed preset.
                // Reflow against the same conservative measurement used to size the card itself.
                for _ in 0..6 {
                    let widest = lines
                        .iter()
                        .map(|line| {
                            metrics.estimate_preserved_width(line, size, metrics.avg_char_width())
                        })
                        .fold(0.0, f32::max);
                    if widest <= available {
                        break;
                    }
                    wrap_width *= (available / widest).min(0.95);
                    lines = row_metrics.wrap_to_width(&text, wrap_width);
                }
                lines
            };
            let line_height = size * metrics.config().line_height.max(1.2);
            for text in lines {
                rows.push(C4CardRow {
                    text,
                    center_y: cursor + line_height * 0.5,
                    font_size: size,
                    kind,
                });
                cursor += line_height;
            }
        }
        let mut height = cursor + padding;
        if shape == NodeShape::Cylinder {
            // Database caps occupy the upper 20% and lower 10% in both graphical renderers.
            // Solve for a body that holds the complete text stack, then place it below the rim.
            height /= 0.7;
            for row in &mut rows {
                row.center_y += height * 0.2;
            }
        }
        Self {
            rows,
            width,
            height,
            padding,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrMenuLink {
    pub label: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrNode {
    pub id: String,
    pub label: Option<IrLabelId>,
    pub shape: NodeShape,
    pub classes: Vec<String>,
    /// Icon/link/interaction metadata (`::icon(...)`, `click` href/callback/tooltip), grouped and
    /// boxed because ALL of it is `None` on the overwhelmingly common flowchart/sequence node —
    /// one `Option<Box<IrNodeInteraction>>` (8 B, heap only when set) replaces four inline
    /// `Option<String>` (96 B), shrinking `IrNode` on the hot parse path. Read via the
    /// `icon()`/`href()`/`callback()`/`tooltip()` accessors; write via `interaction_mut()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction: Option<Box<IrNodeInteraction>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub menu_links: Vec<IrMenuLink>,
    pub span_primary: Span,
    pub implicit: bool,
    /// Layout-only node: keep its size, graph identity and connections, but omit its paint,
    /// captions, icons and interaction regions. DOT `style=invis` uses this independently
    /// from edge visibility and node opacity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// Entity attributes/members (for ER diagrams)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<IrEntityAttribute>,
    /// Class-diagram-specific metadata (attributes, methods, stereotypes). Boxed: this and the
    /// other two diagram-specific metas below are `None` for the overwhelmingly common
    /// flowchart/sequence node, so boxing keeps their ~90/70/100-byte payloads off every `IrNode`
    /// (heap only when actually present) — `IrNode` shrinks from 584 to ~360 bytes, cutting the
    /// per-node move/copy/drop and cache traffic on the hot parse→layout→render path. `Box<T>`
    /// serializes transparently as `T`, so the JSON form is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_meta: Option<Box<IrClassNodeMeta>>,
    /// Requirement-diagram metadata (type, id, text, risk, verifymethod). Boxed — see `class_meta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_meta: Option<Box<IrRequirementNodeMeta>>,
    /// Journey step actors as the author wrote them (bd-mq273). Boxed like its siblings so a node
    /// in any other diagram family pays one null pointer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journey_meta: Option<Box<IrJourneyNodeMeta>>,
    /// C4-diagram-specific metadata (element type, technology, description). Boxed — see `class_meta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c4_meta: Option<Box<IrC4NodeMeta>>,
    /// Parsed inline style from `style nodeId ...` directives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_style: Option<Box<IrInlineStyle>>,
}

/// Rarely-populated icon/link/interaction fields split off `IrNode` (see [`IrNode::interaction`])
/// so the common flowchart/sequence node pays only a null pointer for all of them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrNodeInteraction {
    /// Icon metadata (`::icon(...)`, architecture icons, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// `click nodeId href "url"` target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    /// Browser link target from `click nodeId "url" _blank` — one of `_self`, `_blank`, `_parent`,
    /// `_top` (bd-vn7s).
    ///
    /// `None` means the author declared none, NOT that there is no target: mermaid defaults a link
    /// to `_blank`, and so does fm-render-svg. The field exists for the case an author asks for
    /// something else, which was previously parsed and thrown away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    /// JavaScript callback function name from `click nodeId call functionName`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callback: Option<String>,
    /// Tooltip text from `click nodeId "url" "tooltip"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
}

impl IrNode {
    /// Icon metadata, if any.
    #[must_use]
    pub fn icon(&self) -> Option<&str> {
        self.interaction.as_ref().and_then(|i| i.icon.as_deref())
    }
    /// `click` href target, if any.
    #[must_use]
    pub fn href(&self) -> Option<&str> {
        self.interaction.as_ref().and_then(|i| i.href.as_deref())
    }
    /// The browser target this node's link declared, if the author declared one (bd-vn7s).
    ///
    /// A renderer should treat `None` as `_blank`, which is both mermaid's default and what
    /// fm-render-svg emitted unconditionally before this field existed.
    #[must_use]
    pub fn link_target(&self) -> Option<&str> {
        self.interaction
            .as_ref()
            .and_then(|i| i.link_target.as_deref())
    }
    /// `click` callback function name, if any.
    #[must_use]
    pub fn callback(&self) -> Option<&str> {
        self.interaction
            .as_ref()
            .and_then(|i| i.callback.as_deref())
    }
    /// `click` tooltip text, if any.
    #[must_use]
    pub fn tooltip(&self) -> Option<&str> {
        self.interaction.as_ref().and_then(|i| i.tooltip.as_deref())
    }
    /// Mutable access to the icon/link/interaction fields, allocating the box on first use.
    pub fn interaction_mut(&mut self) -> &mut IrNodeInteraction {
        self.interaction
            .get_or_insert_with(|| Box::new(IrNodeInteraction::default()))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum IrNodeKind {
    #[default]
    Generic,
    Entity,
    Participant,
    State,
    Task,
    Event,
    Commit,
    Requirement,
    Slice,
    Point,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrPort {
    pub node: IrNodeId,
    pub name: String,
    pub side_hint: IrPortSideHint,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum IrEndpoint {
    #[default]
    Unresolved,
    Node(IrNodeId),
    Port(IrPortId),
}

impl IrEndpoint {
    #[must_use]
    pub fn resolved_node_id(self, ports: &[IrPort]) -> Option<IrNodeId> {
        match self {
            Self::Unresolved => None,
            Self::Node(node_id) => Some(node_id),
            Self::Port(port_id) => ports.get(port_id.0).map(|port| port.node),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrEdge {
    pub from: IrEndpoint,
    pub to: IrEndpoint,
    pub arrow: ArrowType,
    pub label: Option<IrLabelId>,
    pub span: Span,
    /// Diagram-specific edge metadata (ER cardinality, class cardinality, state guard/action)
    /// and explicit layout hints, boxed together because ordinary edges need none of them.
    /// Keeping rarely-set fields behind one `Option<Box<IrEdgeExtras>>` avoids an allocation
    /// for edges without extra metadata. Access the fields via the
    /// `er_notation()` / `guard()` / … accessors (read) and `extras_mut()` (write).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extras: Option<Box<IrEdgeExtras>>,
    /// Source inline style and resolved `linkStyle` declarations. Source properties, including
    /// semantic class-relation dashes, take precedence over default and indexed declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline_style: Option<Box<IrInlineStyle>>,
}

/// An authored decoration for one end of an edge, independent of the line's weight and pattern.
/// Endpoint position is supplied by IrEdgeEndpointMarkers, so the same shape can decorate either end.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "snake_case")]
pub enum IrEdgeEndpointMarker {
    #[default]
    None,
    Arrow,
    /// A filled circle, such as DOT's dot arrow shape.
    Circle,
    Diamond,
    DiamondOpen,
    TriangleOpen,
}

/// Complete authored marker choices at the source and target of an edge.
/// The pair does not change graph endpoints, ranking direction, or stroke styling.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub struct IrEdgeEndpointMarkers {
    pub source: IrEdgeEndpointMarker,
    pub target: IrEdgeEndpointMarker,
}

/// The complete text attached to a graph relationship, before surface-specific measurement.
///
/// C4 interactions keep their ordinal and technology in this shared presentation contract so
/// layout measures the same content that SVG, Canvas, and GPU render. The technology remains a
/// separate section so a renderer can give it its own italic treatment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphEdgeCaption<'a> {
    pub label: Cow<'a, str>,
    pub technology: Option<String>,
}

impl GraphEdgeCaption<'_> {
    /// Authored rows in display order, including the bracketed technology section.
    pub fn lines(&self) -> impl Iterator<Item = &str> {
        self.label
            .lines()
            .chain(self.technology.iter().flat_map(|text| text.lines()))
    }

    /// The number of rows whose complete footprint must fit the relationship's backing plate.
    #[must_use]
    pub fn line_count(&self) -> usize {
        self.lines().count().max(1)
    }
}

/// Rarely-populated, diagram-specific fields split off `IrEdge` (see [`IrEdge::extras`]) so the
/// common flowchart/sequence edge pays only a null pointer for all of them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrEdgeExtras {
    /// Origins of properties inherited during style population. Retained across serialization
    /// so editing style references and populating again cannot promote old results to source CSS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style_provenance: Option<Box<IrEdgeStyleProvenance>>,
    /// Minimum rank distance requested by a flowchart link's authored length.
    ///
    /// Ordinary links span one rank. Extra dashes, equals signs, or dots request more ranks
    /// (`A ----> B` spans at least three). Mermaid caps this hint at ten; consumers use
    /// [`IrEdge::min_length`] to apply that bound to deserialized IR as well.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u8>,
    /// Lifeline end(s) marked with `()` in a sequence message. These are additional
    /// connection circles; the primary arrow and its direction remain unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_central_connection: Option<SequenceCentralConnection>,
    /// Raw ER cardinality operator (e.g., `"||--o{"`), stored only for ER diagrams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub er_notation: Option<Box<str>>,
    /// Source-side cardinality label (e.g., `"1"`, `"0..*"`) for class diagrams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_cardinality: Option<Box<str>>,
    /// Target-side cardinality label (e.g., `"*"`, `"1..*"`) for class diagrams.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cardinality: Option<Box<str>>,
    /// Guard condition on a state transition (e.g., `[isValid]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guard: Option<Box<str>>,
    /// Action on a state transition (e.g., `cleanup()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Box<str>>,
    /// A SECOND marker, for an edge whose two ends are marked differently (bd-f9t0r).
    ///
    /// ⚠️ AN `ArrowType`, NOT A NEW MARKER VOCABULARY, AND THAT IS THE WHOLE POINT. mermaid's class
    /// relation is a product — `[relationType] lineType [relationType]` — so `Alpha o--* Beta` wants an
    /// aggregation diamond at the SOURCE and a composition diamond at the TARGET. `ArrowType` names
    /// an edge, not a pair of ends, and the product has 25 marked-at-both-ends spellings; naming
    /// them as variants would mean 25 new arms in this enum's `as_str`, in fm-layout, in a11y and in
    /// all three renderers, every one of which is a separate forked mapping.
    ///
    /// So the second marker is carried as the `ArrowType` that ALREADY draws it on the right end:
    /// `o--*` is `arrow = Aggregation` (diamond-open at the start) plus
    /// `co_arrow = CompositionReverse` (diamond at the end). Every consumer already derives a
    /// `(marker_start, marker_end)` PAIR from an `ArrowType` and leaves one slot empty — so each
    /// applies that same derivation a second time and merges the slot the co-arrow fills. No
    /// consumer learns a new marker, and a `None` co-arrow is byte-identical to before.
    ///
    /// ⚠️ IT CONTRIBUTES ONLY ITS OWN SLOT. A co-arrow is always a `*Reverse` variant (target end)
    /// paired with a forward `arrow` (source end); a merge that overwrote the primary's slot instead
    /// of filling the empty one would collapse both markers onto a single end — which is exactly the
    /// picture this field exists to stop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub co_arrow: Option<ArrowType>,
    /// Complete authored endpoint decorations. None preserves the legacy ArrowType/co-arrow
    /// mapping; Some replaces both ends, including an explicit marker-free end. The edge's
    /// ArrowType still controls stroke weight, dash defaults, and invisibility. Invisible edges
    /// and ER cardinalities retain their rendering precedence, and authored markers must survive
    /// layout's internal cycle reversal without becoming feedback arrows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_markers: Option<IrEdgeEndpointMarkers>,
    /// The speed an `edgeId@{ animate: … }` statement asked this edge to march at (bd-euyt4).
    ///
    /// `None` on every edge that did not opt in, which is nearly all of them — the reason this
    /// lives in [`IrEdgeExtras`] rather than inline on [`IrEdge`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<EdgeAnimation>,
    /// Per-edge routing selected by `edgeId@{ curve: ... }` or `linkStyle ... interpolate ...`.
    ///
    /// Names resolve to the same supported routing families as the diagram's global curve hint.
    /// When absent, layout inherits the diagram or caller's routing mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<MermaidEdgeRoutingHint>,
    /// A C4 relationship's technology, drawn as its OWN row beneath the label.
    ///
    /// ⚠️ A SEPARATE ROW, NOT PART OF THE LABEL. mermaid's `drawRels` emits two text elements: the
    /// label, then `"[" + techn + "]"` on its own, one message-font-size plus five pixels lower and
    /// in italic. We concatenated them into `Uses [HTTPS]`, a single run mermaid never draws — which
    /// also meant the technology inherited the label's weight and position instead of its own.
    ///
    /// Kept out of the label text rather than split back apart in the renderer: a marker inside a
    /// user-visible string is a thing an author can type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub technology: Option<Box<str>>,
    /// Declared source side of an architecture-beta edge: the `R` in `a:R --> L:b`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_side: Option<ArchitectureSide>,
    /// Declared target side of an architecture-beta edge: the `L` in `a:R --> L:b`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_side: Option<ArchitectureSide>,
    /// Requested direction of a C4 relationship such as `Rel_Up(a, b, "uses")`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c4_direction: Option<C4RelationshipDirection>,
    /// The subgraph the source end NAMED, for a flowchart edge written to a subgraph's id
    /// (`one --> two`). The endpoint itself is one of the subgraph's members, which is what the
    /// layout ranks against; this is what lets the edge be drawn to the subgraph's border, the
    /// way mermaid draws it, instead of into the member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_subgraph: Option<IrSubgraphId>,
    /// The subgraph the target end named. See [`Self::from_subgraph`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_subgraph: Option<IrSubgraphId>,
}

/// Separate source inline properties from the last inherited values of a populated edge.
/// The maps are disjoint; together they describe its previous resolved inline style.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrEdgeStyleProvenance {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    source_inline: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    inherited: BTreeMap<String, String>,
}

/// A sequence message's explicitly marked central lifeline connections.
///
/// `Alice()->>Bob` marks the source, `Alice->>()Bob` the target, and
/// `Alice()->>()Bob` both ends. The marked participants also begin activations.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum SequenceCentralConnection {
    Source,
    Target,
    Both,
}

impl SequenceCentralConnection {
    /// Whether the sending participant's lifeline has a connection circle.
    #[must_use]
    pub const fn has_source(self) -> bool {
        matches!(self, Self::Source | Self::Both)
    }

    /// Whether the receiving participant's lifeline has a connection circle.
    #[must_use]
    pub const fn has_target(self) -> bool {
        matches!(self, Self::Target | Self::Both)
    }
}

/// How fast an opted-in edge marches, from mermaid 11's `edgeId@{ animate: … }` statement.
///
/// MEASURED against the pinned 11.15.0 bundle in Chromium 151 (`edge_css_probe.mjs`). Upstream
/// attaches the class `edge-animation-fast` / `edge-animation-slow` to the edge `<path>`, and its
/// own stylesheet backs those two names with:
///
/// ```text
/// .edge-animation-fast{stroke-dasharray:9,5!important;stroke-dashoffset:900;
///                      animation:dash 20s linear infinite;stroke-linecap:round;}
/// .edge-animation-slow{ ... same, 50s ... }
/// @keyframes dash{to{stroke-dashoffset:0;}}
/// ```
///
/// so the two speeds differ ONLY in duration — 20s versus 50s over the same 900px dashoffset
/// march. Computed style on the animated path confirmed it: `stroke-dasharray: 9px, 5px`,
/// `animation-name: dash`, `animation-duration: 20s`/`50s`, `iteration-count: infinite`,
/// `timing-function: linear`; an un-animated edge reads `0px` / `none` / `0s` / `1` / `ease`.
///
/// ⚠️ TWO VARIANTS, NOT A FREE-FORM STRING, even though upstream interpolates the raw value
/// (`animation: turbo` measurably yields `edge-animation-turbo`). Upstream defines rules for
/// exactly these two names, so `turbo` gets a class no stylesheet matches and renders as a plain
/// unanimated edge. An enum reproduces the RENDERED result upstream produces for every input while
/// refusing to interpolate author text into a class name, and it makes the un-styleable third case
/// something the parser can name in a warning instead of silently emitting dead markup.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EdgeAnimation {
    /// `animate: true` or `animation: fast` — a 20s march upstream.
    Fast,
    /// `animation: slow` — the same march over 50s.
    Slow,
}

impl EdgeAnimation {
    /// The speed this edge marches at, in seconds for one full dashoffset cycle.
    ///
    /// The two numbers upstream ships; kept beside the variants so a renderer cannot invent a
    /// third duration without editing the type that documents where they came from.
    #[must_use]
    pub const fn duration_seconds(self) -> u32 {
        match self {
            Self::Fast => 20,
            Self::Slow => 50,
        }
    }
}

/// A declared edge side in an architecture-beta diagram (`a:R --> L:b`).
///
/// This is a PLACEMENT grammar, not an anchor hint: `a:R --> L:b` says b sits to the RIGHT of a.
/// mermaid 11.15.0 models the same thing per edge as `sourceDir`/`targetDir`
/// (`ArchitectureDirection`). Stored as a 1-byte copy enum rather than the `Box<str>` its sibling
/// fields use because the alphabet is closed at four values — a heap allocation per edge would buy
/// nothing, and an enum makes the layout's `match` total rather than a string compare with a
/// silent `_` arm.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum ArchitectureSide {
    Left,
    Right,
    Top,
    Bottom,
}

/// A relationship direction declared by a C4 relationship macro (`Rel_U`, `Rel_D`, `Rel_L`, `Rel_R`).
///
/// Preserved in the IR as typed parser metadata (`IrEdge::c4_direction`) so callers can inspect
/// which directional macro was written without reparsing the macro name, while C4 layout routes
/// through the general graph selector to match Mermaid 11.15.0 geometry.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum C4RelationshipDirection {
    Up,
    Down,
    Left,
    Right,
}

impl ArchitectureSide {
    /// Parse the single-letter token mermaid uses (`L`/`R`/`T`/`B`); `None` for anything else.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "L" => Some(Self::Left),
            "R" => Some(Self::Right),
            "T" => Some(Self::Top),
            "B" => Some(Self::Bottom),
            _ => None,
        }
    }

    /// The token this side was written as, for round-tripping and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "L",
            Self::Right => "R",
            Self::Top => "T",
            Self::Bottom => "B",
        }
    }

    /// The side directly opposite. Used when an edge declares only ONE of its two sides: the other
    /// end is then the facing side, which is what `a:R --> b` means to a reader.
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

impl IrEdge {
    /// Minimum distance between the edge's endpoint ranks, bounded as in Mermaid flowcharts.
    #[must_use]
    pub fn min_length(&self) -> usize {
        usize::from(
            self.extras
                .as_ref()
                .and_then(|extras| extras.min_length)
                .unwrap_or(1)
                .clamp(1, 10),
        )
    }

    /// Additional connection circles explicitly authored on a sequence message.
    #[must_use]
    pub const fn sequence_central_connection(&self) -> Option<SequenceCentralConnection> {
        match &self.extras {
            Some(extras) => extras.sequence_central_connection,
            None => None,
        }
    }

    /// Raw ER cardinality operator, if any.
    #[must_use]
    pub fn er_notation(&self) -> Option<&str> {
        self.extras.as_ref().and_then(|e| e.er_notation.as_deref())
    }

    /// The cardinality labels this edge's ER notation declares, as `(source, target)` (bd-2h3pp).
    ///
    /// `None` only when the edge carries no notation at all. A notation with no marker on a side —
    /// a bare `--` or `..` — yields `""` there, which every caller already treats as "draw nothing".
    #[must_use]
    pub fn er_cardinality_labels(&self) -> Option<(&'static str, &'static str)> {
        self.er_notation().map(parse_er_cardinality)
    }
    /// Source-side cardinality label, if any.
    #[must_use]
    pub fn source_cardinality(&self) -> Option<&str> {
        self.extras
            .as_ref()
            .and_then(|e| e.source_cardinality.as_deref())
    }
    /// Target-side cardinality label, if any.
    #[must_use]
    pub fn target_cardinality(&self) -> Option<&str> {
        self.extras
            .as_ref()
            .and_then(|e| e.target_cardinality.as_deref())
    }
    /// State-transition guard, if any.
    #[must_use]
    pub fn guard(&self) -> Option<&str> {
        self.extras.as_ref().and_then(|e| e.guard.as_deref())
    }
    /// State-transition action, if any.
    #[must_use]
    pub fn action(&self) -> Option<&str> {
        self.extras.as_ref().and_then(|e| e.action.as_deref())
    }
    /// The march speed this edge opted into via `edgeId@{ animate: … }`, if any.
    #[must_use]
    pub const fn animation(&self) -> Option<EdgeAnimation> {
        match &self.extras {
            Some(extras) => extras.animation,
            None => None,
        }
    }
    /// The routing family selected for this individual edge, if any.
    #[must_use]
    pub const fn routing(&self) -> Option<MermaidEdgeRoutingHint> {
        match &self.extras {
            Some(extras) => extras.routing,
            None => None,
        }
    }
    /// Declared architecture-beta source side, if any.
    #[must_use]
    pub fn source_side(&self) -> Option<ArchitectureSide> {
        self.extras.as_ref().and_then(|e| e.source_side)
    }
    /// Declared architecture-beta target side, if any.
    #[must_use]
    pub fn target_side(&self) -> Option<ArchitectureSide> {
        self.extras.as_ref().and_then(|e| e.target_side)
    }
    /// Requested C4 relationship placement direction, if this edge came from a directional
    /// relationship macro.
    #[must_use]
    pub fn c4_direction(&self) -> Option<C4RelationshipDirection> {
        self.extras.as_ref().and_then(|e| e.c4_direction)
    }
    /// Mutable access to the diagram-specific extras, allocating the box on first use.
    /// The second marker on an edge marked at both ends, if any (bd-f9t0r).
    ///
    /// `None` on every edge with at most one marked end, which is nearly all of them — see
    /// [`IrEdgeExtras::co_arrow`] for why it is an `ArrowType` rather than a marker kind.
    #[must_use]
    pub fn co_arrow(&self) -> Option<ArrowType> {
        self.extras.as_ref().and_then(|e| e.co_arrow)
    }

    /// Complete authored source/target markers, if present. This does not alter graph direction.
    #[must_use]
    pub const fn endpoint_markers(&self) -> Option<IrEdgeEndpointMarkers> {
        match &self.extras {
            Some(extras) => extras.endpoint_markers,
            None => None,
        }
    }

    /// The subgraph each end named, `(source, target)`; see [`IrEdgeExtras::from_subgraph`].
    #[must_use]
    pub fn named_subgraphs(&self) -> (Option<IrSubgraphId>, Option<IrSubgraphId>) {
        self.extras
            .as_ref()
            .map_or((None, None), |e| (e.from_subgraph, e.to_subgraph))
    }

    pub fn extras_mut(&mut self) -> &mut IrEdgeExtras {
        self.extras
            .get_or_insert_with(|| Box::new(IrEdgeExtras::default()))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub enum IrEdgeKind {
    #[default]
    Generic,
    Relationship,
    Message,
    Timeline,
    Dependency,
    Commit,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrCluster {
    pub id: IrClusterId,
    pub title: Option<IrLabelId>,
    pub members: Vec<IrNodeId>,
    pub grid_span: usize,
    pub span: Span,
    /// The C4 boundary type mermaid draws as a second row beneath the boundary's label.
    ///
    /// ⚠️ THIS IS DRAWN TEXT, not styling metadata, and that distinction is the whole reason the
    /// field exists. mermaid's `drawInsideBoundary` rewrites the stored type into `"[" + type + "]"`
    /// and `drawBoundary` then passes it to the same text helper it uses for the label, so
    /// `System_Boundary(sb, "Sys")` renders TWO rows — `Sys`, then `[SYSTEM]`. Verified in Chromium
    /// 151 against the pinned 11.15.0 bundle, not inferred from the source.
    ///
    /// Held as mermaid's own token so the renderer can bracket it, because mermaid's tokens are NOT
    /// case-consistent and normalising them would be wrong: the three named macros yield uppercase
    /// (`SYSTEM`, `CONTAINER`, `ENTERPRISE`) while the generic `Boundary` and `Node` families yield
    /// lowercase (`system`, `node`). An author-supplied third argument passes through verbatim.
    ///
    /// `Some` marks the cluster as a C4 boundary. That replaces a detector that matched
    /// `title.contains("System_Boundary")` — a title format bd-039t deleted, which left the check
    /// permanently false and `fm-cluster-c4` applied to zero elements.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub c4_boundary_type: Option<String>,
    /// Author-declared `classDef` names applied to this cluster via `class <subgraph> <name>`
    /// (bd-6cdzy).
    ///
    /// ⚠️ THIS IS THE NAME, NOT THE PAINT, and the distinction is why the field is needed at all.
    /// The resolved CSS already reaches the renderers as an `IrStyleTarget::Cluster` style ref
    /// (bd-xfmm), so a styled subgraph is painted correctly without this. What was lost is the
    /// name, which is the hook an author's OWN stylesheet targets — measured in Chromium 151
    /// against the pinned mermaid 11.15.0 bundle, mermaid emits it on the cluster group
    /// (`<g class="cluster hot">`) exactly as it does on a node (`<g class="node default hot">`).
    /// Without it the same `classDef` reached nodes and not subgraphs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrSubgraph {
    pub id: IrSubgraphId,
    pub key: String,
    pub title: Option<IrLabelId>,
    pub parent: Option<IrSubgraphId>,
    pub children: Vec<IrSubgraphId>,
    pub members: Vec<IrNodeId>,
    pub cluster: Option<IrClusterId>,
    pub grid_span: usize,
    pub span: Span,
    /// Per-subgraph direction override (e.g., `direction LR` inside a subgraph block).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<GraphDirection>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrGraphNode {
    pub node_id: IrNodeId,
    pub kind: IrNodeKind,
    pub clusters: Vec<IrClusterId>,
    pub subgraphs: Vec<IrSubgraphId>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrGraphEdge {
    pub edge_id: usize,
    pub kind: IrEdgeKind,
    pub from: IrEndpoint,
    pub to: IrEndpoint,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrGraphCluster {
    pub cluster_id: IrClusterId,
    pub title: Option<IrLabelId>,
    pub members: Vec<IrNodeId>,
    pub subgraph: Option<IrSubgraphId>,
    pub grid_span: usize,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidGraphIr {
    pub nodes: Vec<IrGraphNode>,
    pub edges: Vec<IrGraphEdge>,
    pub clusters: Vec<IrGraphCluster>,
    pub subgraphs: Vec<IrSubgraph>,
}

impl MermaidGraphIr {
    #[must_use]
    pub fn node(&self, node_id: IrNodeId) -> Option<&IrGraphNode> {
        self.nodes.get(node_id.0)
    }

    #[must_use]
    pub fn edge(&self, edge_id: usize) -> Option<&IrGraphEdge> {
        self.edges.get(edge_id)
    }

    #[must_use]
    pub fn cluster(&self, cluster_id: IrClusterId) -> Option<&IrGraphCluster> {
        self.clusters.get(cluster_id.0)
    }

    #[must_use]
    pub fn subgraph(&self, subgraph_id: IrSubgraphId) -> Option<&IrSubgraph> {
        self.subgraphs.get(subgraph_id.0)
    }

    #[must_use]
    pub fn subgraphs_by_key(&self, key: &str) -> Vec<&IrSubgraph> {
        self.subgraphs
            .iter()
            .filter(|subgraph| subgraph.key == key)
            .collect()
    }

    /// Returns the first matching subgraph for a key.
    ///
    /// Mermaid and DOT can legally contain multiple subgraphs with the same key, so
    /// callers that need exhaustive lookup should use [`Self::subgraphs_by_key`].
    #[must_use]
    pub fn first_subgraph_by_key(&self, key: &str) -> Option<&IrSubgraph> {
        self.subgraphs.iter().find(|subgraph| subgraph.key == key)
    }

    #[must_use]
    pub fn root_subgraphs(&self) -> Vec<&IrSubgraph> {
        self.subgraphs
            .iter()
            .filter(|subgraph| subgraph.parent.is_none())
            .collect()
    }

    #[must_use]
    pub fn leaf_subgraphs(&self) -> Vec<&IrSubgraph> {
        self.subgraphs
            .iter()
            .filter(|subgraph| subgraph.children.is_empty())
            .collect()
    }

    #[must_use]
    pub fn node_clusters(&self, node_id: IrNodeId) -> Vec<&IrGraphCluster> {
        self.node(node_id)
            .map(|node| {
                node.clusters
                    .iter()
                    .filter_map(|&cluster_id| self.cluster(cluster_id))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[must_use]
    pub fn node_subgraphs(&self, node_id: IrNodeId) -> Vec<&IrSubgraph> {
        self.node(node_id)
            .map(|node| {
                node.subgraphs
                    .iter()
                    .filter_map(|&subgraph_id| self.subgraph(subgraph_id))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns ancestors from the root-most parent down to the immediate parent.
    ///
    /// Invalid parent IDs stop the chain. Cycles stop at the first repeated ID,
    /// and the queried subgraph is never included among its own ancestors.
    #[must_use]
    pub fn subgraph_ancestors(&self, subgraph_id: IrSubgraphId) -> Vec<&IrSubgraph> {
        let mut ancestors = Vec::new();
        let Some(start_subgraph) = self.subgraph(subgraph_id) else {
            return ancestors;
        };
        let mut visited = vec![false; self.subgraphs.len()];
        visited[subgraph_id.0] = true;
        let mut current = start_subgraph.parent;

        while let Some(parent_id) = current {
            let Some(parent) = self.subgraph(parent_id) else {
                break;
            };
            if visited[parent_id.0] {
                break;
            }
            visited[parent_id.0] = true;
            ancestors.push(parent);
            current = parent.parent;
        }

        ancestors.reverse();
        ancestors
    }

    /// Returns unique descendant subgraphs in deterministic pre-order traversal.
    ///
    /// Invalid child IDs are skipped. Shared descendants are visited at their
    /// first encounter, and cycles cannot include the queried subgraph itself.
    #[must_use]
    pub fn subgraph_descendants(&self, subgraph_id: IrSubgraphId) -> Vec<&IrSubgraph> {
        let mut descendants = Vec::new();
        let Some(start_subgraph) = self.subgraph(subgraph_id) else {
            return descendants;
        };
        let mut visited = vec![false; self.subgraphs.len()];
        visited[subgraph_id.0] = true;

        // Use a stack to hold the children. To maintain deterministic pre-order
        // traversal (left-to-right), we push children in reverse order.
        let mut stack: Vec<IrSubgraphId> = start_subgraph.children.iter().copied().rev().collect();

        while let Some(current_id) = stack.pop() {
            let Some(child) = self.subgraph(current_id) else {
                continue;
            };
            if visited[current_id.0] {
                continue;
            }
            visited[current_id.0] = true;
            descendants.push(child);
            stack.extend(child.children.iter().copied().rev());
        }

        descendants
    }

    /// Returns unique member nodes from this subgraph and all descendant subgraphs.
    ///
    /// Each reachable subgraph is visited once even if malformed or restored IR
    /// contains cycles or shared descendants. Missing subgraphs are skipped;
    /// member IDs retain their existing sorted, deduplicated representation.
    #[must_use]
    pub fn subgraph_members_recursive(&self, subgraph_id: IrSubgraphId) -> Vec<IrNodeId> {
        if self.subgraph(subgraph_id).is_none() {
            return Vec::new();
        }
        let mut seen = vec![false; self.nodes.len()];
        let mut visited = vec![false; self.subgraphs.len()];
        let mut out_of_range = Vec::new();
        let mut stack = vec![subgraph_id];

        while let Some(current_id) = stack.pop() {
            let Some(subgraph) = self.subgraph(current_id) else {
                continue;
            };
            if visited[current_id.0] {
                continue;
            }
            visited[current_id.0] = true;
            for &member in &subgraph.members {
                if member.0 < seen.len() {
                    seen[member.0] = true;
                } else {
                    // Preserve the public helper's behavior for malformed IR whose
                    // membership IDs do not have corresponding graph-node records.
                    out_of_range.push(member);
                }
            }
            // Traversal order does not matter because IDs are emitted in sorted order.
            stack.extend(subgraph.children.iter().copied());
        }

        out_of_range.sort_unstable();
        out_of_range.dedup();

        let valid_count = seen.iter().filter(|&&is_member| is_member).count();
        let mut members = Vec::with_capacity(valid_count + out_of_range.len());
        for (index, is_member) in seen.into_iter().enumerate() {
            if is_member {
                members.push(IrNodeId(index));
            }
        }
        members.extend(out_of_range);
        members
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum IrConstraint {
    SameRank {
        node_ids: Vec<String>,
        span: Span,
    },
    MinLength {
        from_id: String,
        to_id: String,
        min_len: usize,
        span: Span,
    },
    Pin {
        node_id: String,
        x: f64,
        y: f64,
        span: Span,
    },
    OrderInRank {
        node_ids: Vec<String>,
        span: Span,
    },
    /// Keep every selected pair of node rectangles disjoint by at least `gap` layout units.
    ///
    /// An empty `node_ids` selection means every node in the diagram. The layout backend lowers
    /// this to a mixed-integer, four-way placement disjunction; keeping the selection in the IR
    /// lets the parser record a directive before it has seen every node declaration.
    NonOverlap {
        node_ids: Vec<String>,
        gap: f64,
        span: Span,
    },
}

/// Split an ER notation into its two cardinality labels (bd-2h3pp).
///
/// `}o--o|` reads "zero or more" on the left and "zero or one" on the right, so this returns
/// `("0..*", "0..1")`. A side with no marker — a bare `--` or `..` — yields `""`, and so does a
/// notation with no connector at all.
///
/// ⚠️ PUBLIC AND FREE, not just a method on `IrEdge`, because the tests that pin this mapping test
/// a STRING, not an edge: fm-render-svg has five of them and making them build an `IrEdge` to ask
/// about `"||--o{"` would be worse than the fork it is replacing. The method above delegates here.
#[must_use]
pub fn parse_er_cardinality(notation: &str) -> (&'static str, &'static str) {
    let Some(connector) = notation
        .find("--")
        .or_else(|| notation.find(".."))
        .or_else(|| notation.find("=="))
    else {
        return ("", "");
    };

    (
        er_marker_label(notation[..connector].trim()),
        er_marker_label(notation[connector + 2..].trim()),
    )
}

/// One end of an ER relationship as the SHAPE mermaid draws there (bd-dun16).
///
/// ⚠️ THIS IS NOT [`parse_er_cardinality`]'S LABEL, AND THE DIFFERENCE IS THE WHOLE POINT. That
/// function answers "what does this side read as", for a `0..*` text run. mermaid draws no such text
/// — it encodes the cardinality as a CROW'S-FOOT MARKER on the relationship line, one of exactly
/// four shapes. Measured in Chromium 151 against the pinned 11.15.0 bundle, which declares
/// `er-onlyOne`, `er-zeroOrOne`, `er-oneOrMore` and `er-zeroOrMore`, each in a start and an end form.
///
/// The label mapping deliberately collapses cases this must keep apart: it degrades an unrecognised
/// marker containing `{` to `*`, which is right for a text label and wrong for a shape, because
/// there is no "approximately a crow's foot". An unrecognised end therefore yields `None` here and
/// draws no marker, rather than guessing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErCardinality {
    /// `||` — two bars.
    ExactlyOne,
    /// `|o` / `o|` — a circle and a bar.
    ZeroOrOne,
    /// `}|` / `|{` — a crow's foot and a bar.
    OneOrMore,
    /// `}o` / `o{` — a crow's foot and a circle.
    ZeroOrMore,
}

impl ErCardinality {
    /// The `er-*` stem mermaid names this shape by; the renderer appends `Start`/`End`.
    #[must_use]
    pub const fn marker_stem(self) -> &'static str {
        match self {
            Self::ExactlyOne => "er-onlyOne",
            Self::ZeroOrOne => "er-zeroOrOne",
            Self::OneOrMore => "er-oneOrMore",
            Self::ZeroOrMore => "er-zeroOrMore",
        }
    }
}

/// Split an ER notation into the two marker SHAPES it declares, as `(source, target)` (bd-dun16).
///
/// `}o--o|` draws a zero-or-more foot on the left and a zero-or-one circle-and-bar on the right.
#[must_use]
pub fn parse_er_cardinality_forms(
    notation: &str,
) -> (Option<ErCardinality>, Option<ErCardinality>) {
    let Some(connector) = notation
        .find("--")
        .or_else(|| notation.find(".."))
        .or_else(|| notation.find("=="))
    else {
        return (None, None);
    };

    (
        er_marker_form(notation[..connector].trim()),
        er_marker_form(notation[connector + 2..].trim()),
    )
}

/// One end of an ER notation as a marker shape, or `None` when it names none.
///
/// ⚠️ NO FALLBACK ARM, unlike [`er_marker_label`]. A shape is drawn or it is not; inventing a crow's
/// foot for a notation this table has not seen would put a false cardinality on the diagram, which is
/// worse than drawing nothing.
fn er_marker_form(marker: &str) -> Option<ErCardinality> {
    match marker {
        "||" => Some(ErCardinality::ExactlyOne),
        "o|" | "|o" => Some(ErCardinality::ZeroOrOne),
        "o{" | "}o" => Some(ErCardinality::ZeroOrMore),
        "|{" | "}|" => Some(ErCardinality::OneOrMore),
        _ => None,
    }
}

/// One end of an ER notation as a human-readable cardinality (bd-2h3pp).
///
/// The fallbacks below the exact arms are deliberate: an unrecognised marker that still contains a
/// crow's foot, a bar or a circle is reported as `*`, `1` or `0` rather than dropped, so a notation
/// this table has not seen degrades to something approximately right instead of to silence.
fn er_marker_label(marker: &str) -> &'static str {
    match marker {
        "||" => "1",
        "o|" | "|o" => "0..1",
        "o{" | "}o" => "0..*",
        "|{" | "}|" => "1..*",
        _ if marker.contains('{') || marker.contains('}') => "*",
        _ if marker.contains('|') => "1",
        _ if marker.contains('o') => "0",
        _ => "",
    }
}

/// Target of a style reference — what gets styled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum IrStyleTarget {
    /// `classDef name fill:#fff,stroke:#000` — defines a reusable class.
    Class(String),
    /// `style nodeId fill:#fff` — applies CSS directly to a node.
    Node(IrNodeId),
    /// `linkStyle 0 stroke:#f00` — applies CSS to an edge by index.
    Link(usize),
    /// `linkStyle default stroke:#f00` — default style for all edges.
    LinkDefault,
    /// `style mySubgraph fill:#f00` — applies CSS to a CLUSTER by index (bd-xfmm).
    ///
    /// bd-xfmm taught the parser to WARN when a `style` target resolved to nothing, and named the
    /// two causes it could not tell apart: a misspelled node id, and a SUBGRAPH id, "which is not a
    /// node, is not in this index, and has no `IrStyleTarget` variant to be recorded in even if it
    /// were found". This is that missing variant, so the second cause now has somewhere to go.
    ///
    /// Carries the cluster INDEX, matching `IrCluster.cluster_index` and
    /// `mermaid_cluster_element_id`, so a consumer resolves it the same way it resolves any other
    /// cluster reference.
    Cluster(usize),
}

/// A style reference from a `classDef`, `style`, or `linkStyle` directive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrStyleRef {
    pub target: IrStyleTarget,
    /// Raw CSS property string, e.g. `"fill:#fff,stroke:#000,stroke-width:2px"`.
    pub style: String,
    pub span: Span,
}

// ── Structured style types ──────────────────────────────────────────

/// A parsed `classDef` definition — a named, reusable set of CSS-like style
/// properties.
///
/// Example: `classDef important fill:#f9f,stroke:#333,stroke-width:4px`
/// becomes `IrStyleDef { name: "important", properties: {"fill": "#f9f", ...} }`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrStyleDef {
    /// Class name (e.g. `"important"`).
    pub name: String,
    /// Parsed CSS-like properties: key → sanitized value.
    pub properties: BTreeMap<String, String>,
    pub span: Span,
}

/// Parsed inline style as a key-value map of CSS-like properties.
///
/// Stored on individual nodes (from `style nodeId ...`) and edges
/// (from `linkStyle N ...`).  All values are sanitized to prevent SVG
/// injection — see [`sanitize_style_value`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrInlineStyle {
    pub properties: BTreeMap<String, String>,
}

impl IrInlineStyle {
    /// Create from an iterator of (key, value) pairs, sanitizing each value.
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            properties: pairs
                .into_iter()
                .filter_map(|(k, v)| {
                    let key = k.trim().to_ascii_lowercase();
                    if key.is_empty() || !is_allowed_style_property(&key) {
                        return None;
                    }
                    let sanitized = sanitize_style_value(&v)?;
                    Some((key, sanitized))
                })
                .collect(),
        }
    }

    /// True when the map has no properties.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.properties.is_empty()
    }

    /// Render as a CSS-style string for the `style` attribute.
    #[must_use]
    pub fn to_css_string(&self) -> String {
        self.properties
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// The properties mermaid treats as LABEL styles rather than shape styles (bd-jyg4s).
///
/// ⚠️ THIS LIST IS A TRANSCRIPTION OF THE INCUMBENT'S, not a judgement call. mermaid 11.15.0's
/// `styles2String` partitions a `style` declaration with `isLabelStyle`, and this is that predicate
/// verbatim from the pinned bundle:
///
/// ```text
/// isLabelStyle = e => e === "color" || e === "font-size" || e === "font-family"
///   || e === "font-weight" || e === "font-style" || e === "text-decoration"
///   || e === "text-align" || e === "text-transform" || e === "line-height"
///   || e === "letter-spacing" || e === "word-spacing" || e === "text-shadow"
///   || e === "text-overflow" || e === "white-space" || e === "word-wrap"
///   || e === "word-break" || e === "overflow-wrap" || e === "hyphens"
/// ```
///
/// Everything it accepts is applied to the label; everything else to the shape. Renderers consult
/// this rather than keeping their own copy, because a renderer-local list that drifted from the
/// allowlist below is exactly how twelve of these came to be dropped in silence.
///
/// Some are inert on an SVG `<text>` (`text-align` does nothing where `text-anchor` governs). That
/// is true of mermaid too, which classifies them the same way regardless of the surface a given
/// label is drawn on. Classification is the contract here; rendering effect is the surface's.
pub const MERMAID_LABEL_STYLE_PROPERTIES: &[&str] = &[
    "color",
    "font-size",
    "font-family",
    "font-weight",
    "font-style",
    "text-decoration",
    "text-align",
    "text-transform",
    "line-height",
    "letter-spacing",
    "word-spacing",
    "text-shadow",
    "text-overflow",
    "white-space",
    "word-wrap",
    "word-break",
    "overflow-wrap",
    "hyphens",
];

/// Whether `property` is one mermaid applies to a label rather than to a shape.
#[must_use]
pub fn is_label_style_property(property: &str) -> bool {
    MERMAID_LABEL_STYLE_PROPERTIES.contains(&property)
}

/// The set of CSS-like properties that are safe to pass through to SVG
/// attributes. Anything not in this list is silently dropped by the
/// style parsing helpers (e.g. [`parse_style_string_with_rejections`]).
#[cfg(test)]
const ALLOWED_STYLE_PROPERTIES_REFERENCE: &[&str] = &[
    "fill",
    "stroke",
    "stroke-width",
    "stroke-dasharray",
    "stroke-linecap",
    "stroke-linejoin",
    "stroke-opacity",
    "fill-opacity",
    "opacity",
    "filter",
    "color",
    "font-size",
    "font-weight",
    "font-family",
    "font-style",
    "text-decoration",
    "background",
    "border-radius",
    "padding",
    "rx",
    "ry",
    // The twelve label properties below were rejected here while mermaid accepted them, so
    // `style a letter-spacing:3px` produced no styling at all (bd-jyg4s). See the security note on
    // `is_allowed_style_property`.
    "text-align",
    "text-transform",
    "line-height",
    "letter-spacing",
    "word-spacing",
    "text-shadow",
    "text-overflow",
    "white-space",
    "word-wrap",
    "word-break",
    "overflow-wrap",
    "hyphens",
];

/// Returns `true` if `property` is in the allowed-list.
///
/// ⚠️ THIS IS AN XSS-HARDENING ALLOWLIST, and it was widened deliberately (bd-jyg4s). Twelve of
/// mermaid's eighteen label properties were rejected here, so they never reached the label/shape
/// splitter and an author's `letter-spacing`, `text-transform` or `text-align` silently did
/// nothing.
///
/// What makes the widening safe is that it does not touch value screening:
/// [`sanitize_style_value`] is PROPERTY-INDEPENDENT — it rejects `url(`, CSS comment markers,
/// `javascript:`, event-handler names, `<`/`>`, `{`/`}`, backslashes, control characters and
/// `expression(` no matter which property carries them. Adding a property therefore admits new
/// property NAMES, never new value shapes.
///
/// The twelve added are text-layout keywords and lengths with no resource-loading surface of their
/// own; `text-shadow` is the only one taking a colour list, and `url(` is already refused globally.
#[must_use]
pub fn is_allowed_style_property(property: &str) -> bool {
    matches!(
        property,
        "fill"
            | "stroke"
            | "stroke-width"
            | "stroke-dasharray"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "stroke-opacity"
            | "fill-opacity"
            | "opacity"
            | "filter"
            | "color"
            | "font-size"
            | "font-weight"
            | "font-family"
            | "font-style"
            | "text-decoration"
            | "background"
            | "border-radius"
            | "padding"
            | "rx"
            | "ry"
            | "text-align"
            | "text-transform"
            | "line-height"
            | "letter-spacing"
            | "word-spacing"
            | "text-shadow"
            | "text-overflow"
            | "white-space"
            | "word-wrap"
            | "word-break"
            | "overflow-wrap"
            | "hyphens"
    )
}

/// Whether a lowercase ASCII CSS color keyword is accepted by Mermaid style syntax.
///
/// Keeping this vocabulary in the core crate prevents every parser and renderer consumer from
/// embedding an independent copy in the WASM module. Callers that accept authored text must
/// lowercase it before this lookup; preserving the authored spelling is their responsibility.
#[must_use]
#[inline(never)]
pub fn is_css_named_color(value: &str) -> bool {
    value == "transparent" || css_named_color_rgb(value).is_some()
}

/// Resolve a lowercase opaque CSS color keyword to its standard sRGB bytes.
///
/// This is the same vocabulary used by [`is_css_named_color`]. Renderers without a browser's
/// CSS parser need the numeric value as well as validation; otherwise accepted colors such as
/// `navy` or `rebeccapurple` silently turn into theme defaults on those surfaces. `transparent`
/// is handled separately because it has alpha, and contextual values such as `currentcolor`
/// cannot be resolved without an element's cascade.
///
/// Values are defined by <https://www.w3.org/TR/css-color-4/#named-colors>.
#[must_use]
#[inline(never)]
pub fn css_named_color_rgb(value: &str) -> Option<[u8; 3]> {
    let rgb: u32 = match value {
        "aliceblue" => 0xf0f8ff,
        "antiquewhite" => 0xfaebd7,
        "aqua" | "cyan" => 0x00ffff,
        "aquamarine" => 0x7fffd4,
        "azure" => 0xf0ffff,
        "beige" => 0xf5f5dc,
        "bisque" => 0xffe4c4,
        "black" => 0x000000,
        "blanchedalmond" => 0xffebcd,
        "blue" => 0x0000ff,
        "blueviolet" => 0x8a2be2,
        "brown" => 0xa52a2a,
        "burlywood" => 0xdeb887,
        "cadetblue" => 0x5f9ea0,
        "chartreuse" => 0x7fff00,
        "chocolate" => 0xd2691e,
        "coral" => 0xff7f50,
        "cornflowerblue" => 0x6495ed,
        "cornsilk" => 0xfff8dc,
        "crimson" => 0xdc143c,
        "darkblue" => 0x00008b,
        "darkcyan" => 0x008b8b,
        "darkgoldenrod" => 0xb8860b,
        "darkgray" | "darkgrey" => 0xa9a9a9,
        "darkgreen" => 0x006400,
        "darkkhaki" => 0xbdb76b,
        "darkmagenta" => 0x8b008b,
        "darkolivegreen" => 0x556b2f,
        "darkorange" => 0xff8c00,
        "darkorchid" => 0x9932cc,
        "darkred" => 0x8b0000,
        "darksalmon" => 0xe9967a,
        "darkseagreen" => 0x8fbc8f,
        "darkslateblue" => 0x483d8b,
        "darkslategray" | "darkslategrey" => 0x2f4f4f,
        "darkturquoise" => 0x00ced1,
        "darkviolet" => 0x9400d3,
        "deeppink" => 0xff1493,
        "deepskyblue" => 0x00bfff,
        "dimgray" | "dimgrey" => 0x696969,
        "dodgerblue" => 0x1e90ff,
        "firebrick" => 0xb22222,
        "floralwhite" => 0xfffaf0,
        "forestgreen" => 0x228b22,
        "fuchsia" | "magenta" => 0xff00ff,
        "gainsboro" => 0xdcdcdc,
        "ghostwhite" => 0xf8f8ff,
        "gold" => 0xffd700,
        "goldenrod" => 0xdaa520,
        "gray" | "grey" => 0x808080,
        "green" => 0x008000,
        "greenyellow" => 0xadff2f,
        "honeydew" => 0xf0fff0,
        "hotpink" => 0xff69b4,
        "indianred" => 0xcd5c5c,
        "indigo" => 0x4b0082,
        "ivory" => 0xfffff0,
        "khaki" => 0xf0e68c,
        "lavender" => 0xe6e6fa,
        "lavenderblush" => 0xfff0f5,
        "lawngreen" => 0x7cfc00,
        "lemonchiffon" => 0xfffacd,
        "lightblue" => 0xadd8e6,
        "lightcoral" => 0xf08080,
        "lightcyan" => 0xe0ffff,
        "lightgoldenrodyellow" => 0xfafad2,
        "lightgray" | "lightgrey" => 0xd3d3d3,
        "lightgreen" => 0x90ee90,
        "lightpink" => 0xffb6c1,
        "lightsalmon" => 0xffa07a,
        "lightseagreen" => 0x20b2aa,
        "lightskyblue" => 0x87cefa,
        "lightslategray" | "lightslategrey" => 0x778899,
        "lightsteelblue" => 0xb0c4de,
        "lightyellow" => 0xffffe0,
        "lime" => 0x00ff00,
        "limegreen" => 0x32cd32,
        "linen" => 0xfaf0e6,
        "maroon" => 0x800000,
        "mediumaquamarine" => 0x66cdaa,
        "mediumblue" => 0x0000cd,
        "mediumorchid" => 0xba55d3,
        "mediumpurple" => 0x9370db,
        "mediumseagreen" => 0x3cb371,
        "mediumslateblue" => 0x7b68ee,
        "mediumspringgreen" => 0x00fa9a,
        "mediumturquoise" => 0x48d1cc,
        "mediumvioletred" => 0xc71585,
        "midnightblue" => 0x191970,
        "mintcream" => 0xf5fffa,
        "mistyrose" => 0xffe4e1,
        "moccasin" => 0xffe4b5,
        "navajowhite" => 0xffdead,
        "navy" => 0x000080,
        "oldlace" => 0xfdf5e6,
        "olive" => 0x808000,
        "olivedrab" => 0x6b8e23,
        "orange" => 0xffa500,
        "orangered" => 0xff4500,
        "orchid" => 0xda70d6,
        "palegoldenrod" => 0xeee8aa,
        "palegreen" => 0x98fb98,
        "paleturquoise" => 0xafeeee,
        "palevioletred" => 0xdb7093,
        "papayawhip" => 0xffefd5,
        "peachpuff" => 0xffdab9,
        "peru" => 0xcd853f,
        "pink" => 0xffc0cb,
        "plum" => 0xdda0dd,
        "powderblue" => 0xb0e0e6,
        "purple" => 0x800080,
        "rebeccapurple" => 0x663399,
        "red" => 0xff0000,
        "rosybrown" => 0xbc8f8f,
        "royalblue" => 0x4169e1,
        "saddlebrown" => 0x8b4513,
        "salmon" => 0xfa8072,
        "sandybrown" => 0xf4a460,
        "seagreen" => 0x2e8b57,
        "seashell" => 0xfff5ee,
        "sienna" => 0xa0522d,
        "silver" => 0xc0c0c0,
        "skyblue" => 0x87ceeb,
        "slateblue" => 0x6a5acd,
        "slategray" | "slategrey" => 0x708090,
        "snow" => 0xfffafa,
        "springgreen" => 0x00ff7f,
        "steelblue" => 0x4682b4,
        "tan" => 0xd2b48c,
        "teal" => 0x008080,
        "thistle" => 0xd8bfd8,
        "tomato" => 0xff6347,
        "turquoise" => 0x40e0d0,
        "violet" => 0xee82ee,
        "wheat" => 0xf5deb3,
        "white" => 0xffffff,
        "whitesmoke" => 0xf5f5f5,
        "yellow" => 0xffff00,
        "yellowgreen" => 0x9acd32,
        _ => return None,
    };
    let [_, red, green, blue] = rgb.to_be_bytes();
    Some([red, green, blue])
}

/// Sanitize a CSS-like value for safe inclusion in SVG.
///
/// Rejects values containing `url(`, `javascript:`, event-handler patterns
/// (e.g. `onclick`), and XML injection characters (`<`, `>`).
/// Returns `None` for rejected values.
#[must_use]
pub fn sanitize_style_value(value: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let lower_trimmed = lower.trim();

    let contains_url_function = |input: &str| -> bool {
        let bytes = input.as_bytes();
        let mut index = 0usize;
        while index + 3 <= bytes.len() {
            if bytes[index] == b'u' && bytes[index + 1] == b'r' && bytes[index + 2] == b'l' {
                if index > 0
                    && (bytes[index - 1].is_ascii_alphanumeric()
                        || bytes[index - 1] == b'-'
                        || bytes[index - 1] == b'_')
                {
                    index += 1;
                    continue;
                }
                let mut cursor = index + 3;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor < bytes.len() && bytes[cursor] == b'(' {
                    return true;
                }
            }
            index += 1;
        }
        false
    };

    // Reject url() values — can load external resources.
    if contains_url_function(lower_trimmed) {
        return None;
    }
    // Reject CSS comment markers to prevent obfuscated url()/javascript: payloads.
    if value.contains("/*") || value.contains("*/") {
        return None;
    }
    // Reject javascript: protocol (case-insensitive).
    if lower_trimmed.contains("javascript:") {
        return None;
    }
    // Reject event-handler attributes smuggled as values.
    if lower_trimmed.contains("onclick")
        || lower_trimmed.contains("onerror")
        || lower_trimmed.contains("onload")
        || lower_trimmed.contains("onmouseover")
    {
        return None;
    }
    // Reject XML/SVG injection characters.
    if value.contains('<') || value.contains('>') {
        return None;
    }
    // Reject CSS rule delimiters to prevent breaking out of declarations.
    if value.contains('{') || value.contains('}') {
        return None;
    }
    // Reject escape/control characters to avoid CSS escape-based bypasses.
    if value.contains('\\') || value.chars().any(|ch| ch.is_control()) {
        return None;
    }
    // Reject expression() (IE legacy XSS vector).
    if lower_trimmed.contains("expression(") {
        return None;
    }

    Some(value.trim().to_owned())
}

/// Returns `true` if `target` is a safe link target under the given sanitize mode.
#[must_use]
pub fn is_safe_link_target(target: &str, sanitize_mode: MermaidSanitizeMode) -> bool {
    let decoded = decode_percent_triplets(target);
    // Trim leading/trailing whitespace and control characters that browsers might ignore.
    let trimmed = decoded.trim_matches(|c: char| c.is_whitespace() || c.is_control());
    if trimmed.is_empty() {
        return false;
    }
    if sanitize_mode == MermaidSanitizeMode::Lenient {
        return true;
    }
    if trimmed.starts_with("//") || trimmed.starts_with("\\\\") {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();

    if let Some(colon_idx) = lower.find(':') {
        let scheme = &lower[..colon_idx];
        // Only allow explicitly safe schemes.
        // This naturally rejects any scheme that contains entities (e.g. `java&#115;cript`)
        // or whitespace (e.g. `java script`) because it won't match the strict string literals.
        matches!(scheme, "http" | "https" | "mailto" | "tel")
    } else {
        // No literal colon found, so it must be a relative path.
        // We must ensure it doesn't hide a colon via XML entities, which the browser
        // would decode and potentially treat as a dangerous scheme.
        if lower.contains("&#") || lower.contains("&colon") {
            return false;
        }
        !trimmed.is_empty()
    }
}

fn decode_percent_triplets(input: &str) -> String {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'%') {
        return input.to_owned();
    }

    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = decode_hex_nibble(bytes[index + 1]);
            let low = decode_hex_nibble(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }

        decoded.push(bytes[index]);
        index += 1;
    }

    String::from_utf8_lossy(&decoded).to_string()
}

const fn decode_hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

/// Parse a raw CSS-like property string (`"fill:#fff,stroke:#000,stroke-width:2px"`)
/// into an [`IrInlineStyle`], returning any rejected properties.
///
/// Handles both comma-separated and semicolon-separated declarations, and
/// respects parenthesised values like `rgb(1,2,3)`. Commas are only treated
/// as declaration delimiters when followed by a `key:` pair.
#[must_use]
pub fn parse_style_string_with_rejections(raw: &str) -> (IrInlineStyle, Vec<String>) {
    let mut properties = BTreeMap::new();
    let mut rejected = BTreeSet::new();
    let mut start = 0_usize;
    let mut paren_depth = 0_usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;

    let is_comma_delimiter = |raw: &str, index: usize| -> bool {
        let bytes = raw.as_bytes();
        let mut cursor = index.saturating_add(1);
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        let start = cursor;
        while cursor < bytes.len()
            && (bytes[cursor].is_ascii_alphanumeric()
                || bytes[cursor] == b'-'
                || bytes[cursor] == b'_')
        {
            cursor += 1;
        }
        if start == cursor {
            return false;
        }
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        matches!(bytes.get(cursor), Some(b':'))
    };

    let push_declaration =
        |s: &str, props: &mut BTreeMap<String, String>, rejected: &mut BTreeSet<String>| {
            let s = s.trim();
            if s.is_empty() {
                return;
            }
            if let Some(colon_pos) = s.find(':') {
                let key = s[..colon_pos].trim().to_ascii_lowercase();
                let val = s[colon_pos + 1..].trim();
                if key.is_empty() {
                    return;
                }
                if !is_allowed_style_property(&key) {
                    rejected.insert(key);
                    return;
                }
                if let Some(sanitized) = sanitize_style_value(val) {
                    props.insert(key, sanitized);
                } else {
                    rejected.insert(key);
                }
            }
        };

    for (index, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quote.is_some() => escaped = true,
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '(' if quote.is_none() => paren_depth += 1,
            ')' if quote.is_none() => paren_depth = paren_depth.saturating_sub(1),
            ';' if quote.is_none() && paren_depth == 0 => {
                push_declaration(&raw[start..index], &mut properties, &mut rejected);
                start = index + ch.len_utf8();
            }
            ',' if quote.is_none() && paren_depth == 0 && is_comma_delimiter(raw, index) => {
                push_declaration(&raw[start..index], &mut properties, &mut rejected);
                start = index + ch.len_utf8();
            }
            _ => {}
        }
    }
    push_declaration(&raw[start..], &mut properties, &mut rejected);

    (IrInlineStyle { properties }, rejected.into_iter().collect())
}

/// Parse a raw CSS-like property string (`"fill:#fff,stroke:#000,stroke-width:2px"`)
/// into an [`IrInlineStyle`].
///
/// Handles both comma-separated and semicolon-separated declarations, and
/// respects parenthesised values like `rgb(1,2,3)`.
#[must_use]
pub fn parse_style_string(raw: &str) -> IrInlineStyle {
    parse_style_string_with_rejections(raw).0
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidGlyphMode {
    #[default]
    Unicode,
    Ascii,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidRenderMode {
    #[default]
    Auto,
    CellOnly,
    Braille,
    Block,
    HalfBlock,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum DiagramPalettePreset {
    #[default]
    Default,
    Corporate,
    Neon,
    Monochrome,
    Pastel,
    HighContrast,
}

/// Named diagram palette shared by scene, SVG and raster consumers.
///
/// These are paint defaults, not font or geometry settings. Source `themeVariables` and
/// element declarations override the corresponding channels after a named palette is selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub background: &'static str,
    pub text: &'static str,
    pub node_fill: &'static str,
    pub node_stroke: &'static str,
    pub edge: &'static str,
    pub cluster_fill: &'static str,
    pub cluster_stroke: &'static str,
    pub accents: [&'static str; 8],
}

impl ThemePalette {
    /// Resolve an established theme name or alias. Unknown names leave caller defaults intact.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "default" => Self {
                background: "#ffffff",
                text: "#1e293b",
                node_fill: "#f8fafc",
                node_stroke: "#7c8da5",
                edge: "#64748b",
                cluster_fill: "#f1f5f9",
                cluster_stroke: "#cbd5e1",
                accents: mindmap::DEFAULT_BRANCH_ACCENTS,
            },
            "mermaid" | "mermaid-default" | "mermaid-classic" | "classic" => Self {
                background: "#ffffff",
                text: "#333333",
                node_fill: "#ECECFF",
                node_stroke: "#9370DB",
                edge: "#333333",
                cluster_fill: "#ffffde",
                cluster_stroke: "#aaaa33",
                accents: [
                    "#9370DB", "#ECECFF", "#ffffde", "#81B1DB", "#d4edbc", "#fce4ec", "#666666",
                    "#aaaa33",
                ],
            },
            "dark" => Self {
                background: "#0f172a",
                text: "#f8fafc",
                node_fill: "#1e293b",
                node_stroke: "#64748b",
                edge: "#94a3b8",
                cluster_fill: "rgba(30,41,59,0.6)",
                cluster_stroke: "#475569",
                // Preserve branch hue identity when switching between the default and dark themes.
                accents: [
                    "#818cf8", "#38bdf8", "#2dd4bf", "#a78bfa", "#fbbf24", "#f472b6", "#34d399",
                    "#fb7185",
                ],
            },
            "forest" => Self {
                background: "#f5f5dc",
                text: "#2d4a22",
                node_fill: "#d4edbc",
                node_stroke: "#4a7c31",
                edge: "#6b8e23",
                cluster_fill: "rgba(212,237,188,0.6)",
                cluster_stroke: "#8fbc8f",
                accents: [
                    "#228b22", "#6b8e23", "#8b4513", "#daa520", "#556b2f", "#9acd32", "#a0522d",
                    "#808000",
                ],
            },
            "neutral" => Self {
                background: "#fafafa",
                text: "#444444",
                node_fill: "#f0f0f0",
                node_stroke: "#888888",
                edge: "#666666",
                cluster_fill: "rgba(200,200,200,0.3)",
                cluster_stroke: "#aaaaaa",
                accents: [
                    "#555555", "#777777", "#999999", "#bbbbbb", "#444444", "#666666", "#888888",
                    "#aaaaaa",
                ],
            },
            "corporate" => Self {
                background: "#f8fafc",
                text: "#0f172a",
                node_fill: "#ffffff",
                node_stroke: "#cbd5e1",
                edge: "#64748b",
                cluster_fill: "rgba(241,245,249,0.5)",
                cluster_stroke: "#94a3b8",
                accents: [
                    "#2563eb", "#0284c7", "#0891b2", "#4f46e5", "#7c3aed", "#0d9488", "#059669",
                    "#4338ca",
                ],
            },
            "neon" => Self {
                background: "#0d0d0d",
                text: "#ffffff",
                node_fill: "#1a1a1a",
                node_stroke: "#00ff88",
                edge: "#ff00ff",
                cluster_fill: "rgba(0,255,136,0.1)",
                cluster_stroke: "#00ff88",
                accents: [
                    "#00ff88", "#ff00ff", "#00ffff", "#ffff00", "#ff3366", "#33ff99", "#ff6600",
                    "#9933ff",
                ],
            },
            "pastel" => Self {
                background: "#fefefe",
                text: "#5a5a5a",
                node_fill: "#fce4ec",
                node_stroke: "#f48fb1",
                edge: "#ce93d8",
                cluster_fill: "rgba(225,190,231,0.4)",
                cluster_stroke: "#e1bee7",
                accents: [
                    "#f8bbd9", "#e1bee7", "#d1c4e9", "#c5cae9", "#b3e5fc", "#b2dfdb", "#c8e6c9",
                    "#fff9c4",
                ],
            },
            "high-contrast" | "highcontrast" => Self {
                background: "#ffffff",
                text: "#000000",
                node_fill: "#ffffff",
                node_stroke: "#000000",
                edge: "#000000",
                cluster_fill: "rgba(255,255,0,0.3)",
                cluster_stroke: "#000000",
                accents: [
                    "#0000ff", "#ff0000", "#008000", "#ff00ff", "#800000", "#000080", "#008080",
                    "#800080",
                ],
            },
            "monochrome" | "mono" => Self {
                background: "#ffffff",
                text: "#000000",
                node_fill: "#ffffff",
                node_stroke: "#000000",
                edge: "#000000",
                cluster_fill: "rgba(200,200,200,0.3)",
                cluster_stroke: "#000000",
                accents: [
                    "#000000", "#333333", "#666666", "#999999", "#000000", "#333333", "#666666",
                    "#999999",
                ],
            },
            "blueprint" => Self {
                background: "#00264d",
                text: "#ffffff",
                node_fill: "#003366",
                node_stroke: "#ffffff",
                edge: "#ffffff",
                cluster_fill: "rgba(0,51,102,0.5)",
                cluster_stroke: "#66b3ff",
                accents: [
                    "#ffffff", "#99ccff", "#66b3ff", "#3399ff", "#0080ff", "#99ccff", "#cce6ff",
                    "#ffffff",
                ],
            },
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidTier {
    Compact,
    #[default]
    Normal,
    Rich,
    Auto,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidWrapMode {
    None,
    Word,
    Char,
    #[default]
    WordChar,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidLinkMode {
    Inline,
    Footnote,
    #[default]
    Off,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidSanitizeMode {
    #[default]
    Strict,
    Lenient,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidErrorMode {
    #[default]
    Panel,
    Raw,
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct MermaidConfig {
    pub enabled: bool,
    pub glyph_mode: MermaidGlyphMode,
    pub render_mode: MermaidRenderMode,
    pub tier_override: MermaidTier,
    pub max_nodes: usize,
    pub max_edges: usize,
    pub route_budget: usize,
    pub layout_iteration_budget: usize,
    pub edge_bundling: bool,
    pub edge_bundle_min_count: usize,
    pub max_label_chars: usize,
    pub max_label_lines: usize,
    pub wrap_mode: MermaidWrapMode,
    pub enable_styles: bool,
    pub enable_init_directives: bool,
    pub enable_links: bool,
    pub link_mode: MermaidLinkMode,
    pub sanitize_mode: MermaidSanitizeMode,
    pub error_mode: MermaidErrorMode,
    pub log_path: Option<String>,
    pub cache_enabled: bool,
    pub capability_profile: Option<String>,
    pub debug_overlay: bool,
    pub palette: DiagramPalettePreset,
    /// Mermaid-style theme name from `mermaid.initialize` / init directives.
    pub theme: Option<String>,
    /// Mermaid-style `themeVariables` overrides.
    pub theme_variables: BTreeMap<String, String>,
    /// Mermaid-style flowchart direction hint (`LR`, `TB`, etc.).
    pub flowchart_direction: Option<GraphDirection>,
    /// Mermaid-style flowchart curve mode (for example, `basis`, `linear`).
    pub flowchart_curve: Option<String>,
    /// Mermaid-style `flowchart.nodeSpacing` — minimum in-rank node gap, in layout units.
    pub node_spacing: Option<u32>,
    /// Mermaid-style `flowchart.rankSpacing` — minimum rank gap, in layout units.
    pub rank_spacing: Option<u32>,
    /// Mermaid-style sequence mirror actors toggle.
    pub sequence_mirror_actors: Option<bool>,
    /// Mermaid-style sequence message numbering toggle.
    pub sequence_show_sequence_numbers: Option<bool>,
    /// Render nested class namespaces hierarchically, or as explicitly declared flat groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_hierarchical_namespaces: Option<bool>,
    /// Display the numeric value of each XY bar at its value end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xy_show_data_label: Option<bool>,
    /// Place enabled XY bar labels beyond the value end instead of inside the bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xy_show_data_label_outside_bar: Option<bool>,
    /// Mermaid-style Gantt top axis toggle.
    pub gantt_top_axis: Option<bool>,
}

impl Default for MermaidConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            glyph_mode: MermaidGlyphMode::Unicode,
            render_mode: MermaidRenderMode::Braille,
            tier_override: MermaidTier::Auto,
            max_nodes: 200,
            max_edges: 400,
            route_budget: 4_000,
            layout_iteration_budget: 200,
            edge_bundling: false,
            edge_bundle_min_count: 3,
            max_label_chars: 48,
            max_label_lines: 3,
            wrap_mode: MermaidWrapMode::WordChar,
            enable_styles: true,
            enable_init_directives: false,
            enable_links: false,
            link_mode: MermaidLinkMode::Off,
            sanitize_mode: MermaidSanitizeMode::Strict,
            error_mode: MermaidErrorMode::Panel,
            log_path: None,
            cache_enabled: true,
            capability_profile: None,
            debug_overlay: false,
            palette: DiagramPalettePreset::Default,
            theme: None,
            theme_variables: BTreeMap::new(),
            flowchart_direction: None,
            flowchart_curve: None,
            node_spacing: None,
            rank_spacing: None,
            sequence_mirror_actors: None,
            sequence_show_sequence_numbers: None,
            class_hierarchical_namespaces: None,
            xy_show_data_label: None,
            xy_show_data_label_outside_bar: None,
            gantt_top_axis: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidConfigError {
    pub field: String,
    pub value: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidConfigParse {
    pub config: MermaidConfig,
    pub warnings: Vec<MermaidWarning>,
    pub errors: Vec<MermaidConfigError>,
}

/// The version of the strict, machine-readable Mermaid initialization-config contract.
///
/// The permissive `parse_mermaid_js_config_value` adapter deliberately keeps Mermaid's
/// best-effort warning behavior. Consumers that need an admission boundary should use
/// [`validate_mermaid_config_value`] against this versioned schema instead.
pub const MERMAID_CONFIG_SCHEMA_VERSION: &str = "1.0.0";

/// Result of validating Mermaid initialization JSON against the versioned config contract.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidConfigValidation {
    pub schema_version: String,
    pub errors: Vec<MermaidConfigError>,
}

impl MermaidConfigValidation {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Return the canonical JSON Schema for the strict Mermaid initialization-config contract.
///
/// This is intentionally a value, rather than a checked-in JSON artifact, so native callers,
/// the CLI, and WASM all expose precisely the same versioned contract.
#[must_use]
pub fn mermaid_config_schema() -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://frankenmermaid.dev/schema/mermaid-config/1.0.0",
        "title": "FrankenMermaid initialization config",
        "description": "Strict configuration object used by %%{init: …}%% directives and API consumers.",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "theme": { "type": "string" },
            "themeVariables": {
                "type": "object",
                "additionalProperties": { "type": ["string", "number", "boolean"] }
            },
            "class": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "hierarchicalNamespaces": {
                        "type": "boolean",
                        "description": "Draw nested namespace groups (default true); false draws only explicit namespaces with fully qualified captions."
                    }
                }
            },
            "flowchart": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "direction": {
                        "type": "string",
                        "enum": ["lr", "rl", "tb", "td", "bt"],
                        "description": "Case-insensitive layout direction: LR, RL, TB, TD, or BT."
                    },
                    "rankDir": {
                        "type": "string",
                        "enum": ["lr", "rl", "tb", "td", "bt"],
                        "description": "Case-insensitive rank direction: LR, RL, TB, TD, or BT. Alias of direction."
                    },
                    "curve": { "type": "string", "description": "Edge curve style, e.g. basis, linear, natural." },
                    "nodeSpacing": { "type": "number", "minimum": 0 },
                    "rankSpacing": { "type": "number", "minimum": 0 }
                }
            },
            "sequence": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "mirrorActors": { "type": "boolean" },
                    "showSequenceNumbers": { "type": "boolean" }
                }
            },
            "xyChart": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "showDataLabel": { "type": "boolean" },
                    "showDataLabelOutsideBar": { "type": "boolean" }
                }
            },
            "gantt": {
                "type": "object",
                "additionalProperties": false,
                "properties": { "topAxis": { "type": "boolean" } }
            },
            "securityLevel": {
                "type": "string",
                "enum": ["strict", "antiscript", "loose"],
                "description": "Case-insensitive sanitization level: strict, antiscript, or loose."
            },
            "startOnLoad": { "type": "boolean", "description": "Accepted for compatibility; currently has no runtime effect" }
        },
        "$defs": {
            "initDirective": {
                "type": "string",
                "description": "One-line Mermaid directive: %%{init: <config-object>}%%. The payload must validate against this root schema.",
                "pattern": "^%%\\\\{init:[^\\n]+}%%$"
            },
            "constraintsDirective": {
                "type": "string",
                "description": "One-line Mermaid directive: %%{constraints: <object>}%%.",
                "pattern": "^%%\\\\{constraints:[^\\n]+}%%$"
            }
        }
    })
}

/// Pretty-print the canonical config schema for text-oriented surfaces.
#[must_use]
pub fn mermaid_config_schema_json_pretty() -> String {
    serde_json::to_string_pretty(&mermaid_config_schema())
        .expect("the built-in Mermaid config schema must be serializable")
}

/// TypeScript declarations for the strict Mermaid initialization-config contract, DERIVED
/// from [`mermaid_config_schema`].
///
/// This (and [`config_reference_markdown`]) is the "generated types" half of the config
/// contract: the schema is the source of truth, and walking it here — rather than
/// hand-maintaining a parallel `.d.ts` — is what makes drift between the schema, the Rust
/// validator, and the TypeScript surface structurally impossible. Regenerate the committed
/// artifact with `fm-cli config-schema --typescript <path>`; the drift test fails closed.
#[must_use]
pub fn config_typescript_declarations() -> String {
    fn ts_type_of(property: &Value) -> String {
        if let Some(variants) = property["enum"].as_array()
            && variants.iter().all(Value::is_string)
        {
            return variants
                .iter()
                .filter_map(Value::as_str)
                .map(|v| format!("\"{v}\""))
                .collect::<Vec<_>>()
                .join(" | ");
        }
        match property["type"].as_str() {
            Some("string") => "string".into(),
            Some("number") => "number".into(),
            Some("boolean") => "boolean".into(),
            Some("object") => match property["additionalProperties"].as_object() {
                Some(inner) => {
                    format!(
                        "Record<string, {}>",
                        ts_type_of_inner(&Value::Object(inner.clone()))
                    )
                }
                None => "Record<string, unknown>".into(),
            },
            _ => "unknown".into(),
        }
    }
    fn ts_type_of_inner(property: &Value) -> String {
        match property["type"].as_array() {
            Some(variants) => variants
                .iter()
                .filter_map(Value::as_str)
                .map(|t| match t {
                    "string" => "string".to_string(),
                    "number" => "number".to_string(),
                    "boolean" => "boolean".to_string(),
                    other => other.to_string(),
                })
                .collect::<Vec<_>>()
                .join(" | "),
            None => ts_type_of(property),
        }
    }
    fn interface_name(key: &str) -> String {
        let mut out = String::new();
        for word in key.split('_') {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        }
        format!("{out}Config")
    }
    fn emit_interface<'a>(
        out: &mut String,
        name: &str,
        object: &'a Value,
        nested: &mut Vec<(String, &'a Value)>,
    ) {
        out.push_str(&format!("export interface {name} {{\n"));
        let Some(properties) = object["properties"].as_object() else {
            out.push_str("}\n\n");
            return;
        };
        for (key, property) in properties {
            if let Some(description) = property["description"].as_str() {
                for line in description.lines() {
                    out.push_str(&format!("  /** {line} */\n"));
                }
            }
            let property_type =
                if property["type"] == "object" && property["properties"].as_object().is_some() {
                    let nested_name = interface_name(key);
                    nested.push((nested_name.clone(), property));
                    nested_name
                } else {
                    ts_type_of(property)
                };
            // Every key is optional: the config object is a partial-override contract
            // (absent keys fall back to the runtime defaults), so the TS surface must say so.
            out.push_str(&format!("  {key}?: {property_type};\n"));
        }
        out.push_str("}\n\n");
    }

    let schema = mermaid_config_schema();
    let mut out = String::from(
        "// GENERATED from mermaid_config_schema() (fm-core) — do not edit by hand.\n\
         // Regenerate: fm-cli config-schema --typescript <path>\n\n",
    );
    let mut nested: Vec<(String, &Value)> = Vec::new();
    emit_interface(&mut out, "MermaidConfig", &schema, &mut nested);
    while let Some((name, object)) = nested.pop() {
        emit_interface(&mut out, &name, object, &mut nested);
    }
    for (name, def) in schema["$defs"].as_object().into_iter().flatten() {
        let type_name = name
            .split('_')
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join("");
        if let Some(description) = def["description"].as_str() {
            out.push_str(&format!("/** {description} */\n"));
        }
        out.push_str(&format!(
            "export type {type_name} = {};\n\n",
            ts_type_of(def)
        ));
    }
    out
}

/// The generated configuration reference, DERIVED from [`mermaid_config_schema`].
///
/// The README/config story for bd-6qd.4: one table per config section, walked from the
/// schema so a new key documents itself. Regenerate the committed artifact with
/// `fm-cli config-schema --reference <path>`; the drift test fails closed.
#[must_use]
pub fn config_reference_markdown() -> String {
    fn emit_property<'a>(
        out: &mut String,
        key: &str,
        property: &'a Value,
        prefix: &str,
        sections: &mut Vec<(String, &'a Value)>,
    ) {
        let dotted = if prefix.is_empty() {
            key.to_string()
        } else {
            format!("{prefix}.{key}")
        };
        let description = property["description"].as_str().unwrap_or("");
        let property_type;
        if property["type"] == "object" && property["properties"].as_object().is_some() {
            sections.push((dotted.clone(), property));
            property_type = format!("object — see [`{dotted}`](#{dotted})");
        } else if let Some(variants) = property["enum"].as_array() {
            let values = variants
                .iter()
                .filter_map(Value::as_str)
                .map(|v| format!("`{v}`"))
                .collect::<Vec<_>>()
                .join(" \\| ");
            property_type = format!("string — one of {values} (case-insensitive)");
        } else {
            property_type = match property["type"].as_str() {
                Some("string") => "string".into(),
                Some("number") => "number (minimum 0)".into(),
                Some("boolean") => "boolean".into(),
                Some("object") => "object (free-form)".into(),
                other => other.unwrap_or("unknown").to_string(),
            };
        };
        out.push_str(&format!(
            "| `{dotted}` | {property_type} | {description} |\n"
        ));
    }
    fn emit_section(out: &mut String, title: &str, object: &Value, prefix: &str) {
        out.push_str(&format!("### {title}\n\n"));
        out.push_str("| Key | Type | Notes |\n|---|---|---|\n");
        let mut sections = Vec::new();
        if let Some(properties) = object["properties"].as_object() {
            for (key, property) in properties {
                emit_property(out, key, property, prefix, &mut sections);
            }
        }
        out.push('\n');
        for (section_title, section_object) in sections {
            emit_section(out, &section_title, section_object, &section_title);
        }
    }

    let schema = mermaid_config_schema();
    let mut out = String::from(
        "<!-- GENERATED from mermaid_config_schema() (fm-core) — do not edit by hand.\n\
         Regenerate: fm-cli config-schema --reference <path> -->\n\n\
         # Mermaid initialization configuration reference\n\n\
         Strict contract for `%%{init: …}%%` payloads and API consumers (schema version 1.0.0). \
         Unknown keys are rejected with an actionable diagnostic naming the offending key. \
         String fields marked case-insensitive accept the listed spellings in any case.\n\n",
    );
    emit_section(&mut out, "Root", &schema, "");
    let defs = schema["$defs"].as_object();
    if let Some(defs) = defs {
        out.push_str("## Directive forms\n\n");
        out.push_str("These one-line directive forms embed the configuration object above:\n\n");
        for (name, def) in defs {
            let description = def["description"].as_str().unwrap_or("");
            let pattern = def["pattern"].as_str().unwrap_or("");
            out.push_str(&format!(
                "- `{name}` — {description} Pattern: `{pattern}`\n"
            ));
        }
    }
    out
}

/// Strictly validate Mermaid initialization JSON without changing the permissive parser's
/// compatibility behavior. In particular, unknown root and nested keys are validation errors,
/// not merely parser warnings.
#[must_use]
pub fn validate_mermaid_config_value(value: &Value) -> MermaidConfigValidation {
    let schema = mermaid_config_schema();
    let mut errors = parse_mermaid_js_config_value(value).errors;
    let Some(root) = value.as_object() else {
        return MermaidConfigValidation {
            schema_version: MERMAID_CONFIG_SCHEMA_VERSION.to_string(),
            errors,
        };
    };

    // The SCHEMA is the single source of truth for what validation accepts: the allowed key
    // sets and the enum memberships below are WALKED out of `mermaid_config_schema()`, so a
    // schema edit cannot drift from validation. (A hand-maintained parallel list here was how
    // the two could silently disagree; `strict_config_schema_matches_the_runtime_contract`
    // pins the agreement end to end.)
    let properties = schema["properties"]
        .as_object()
        .expect("schema has properties");

    let root_keys: Vec<&str> = properties.keys().map(String::as_str).collect();
    validate_known_config_keys(root, "", &root_keys, &mut errors);
    for (section, section_schema) in properties {
        let Some(nested) = root.get(section).and_then(Value::as_object) else {
            continue;
        };
        let Some(nested_properties) = section_schema["properties"].as_object() else {
            // A free-form object (e.g. `constraints`, `themeVariables`): the schema imposes
            // no key contract of its own, so only the projection rules apply.
            continue;
        };
        let nested_keys: Vec<&str> = nested_properties.keys().map(String::as_str).collect();
        validate_known_config_keys(nested, section, &nested_keys, &mut errors);
    }

    // Enum membership, case-insensitively, walked the same way: every `enum` in the schema is
    // the set of accepted spellings for that dotted field.
    for (field, variants) in schema_enums(&schema, "") {
        let raw = match field.split_once('.') {
            Some((section, key)) => root
                .get(section)
                .and_then(Value::as_object)
                .and_then(|obj| obj.get(key)),
            None => root.get(field.as_str()),
        };
        if let Some(raw) = raw.and_then(Value::as_str)
            && !variants
                .iter()
                .any(|value| value.as_str().is_some_and(|v| raw.eq_ignore_ascii_case(v)))
        {
            errors.push(MermaidConfigError {
                field: field.clone(),
                value: raw.to_string(),
                message: format!(
                    "must be one of {} (case-insensitive)",
                    variants
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
    }

    MermaidConfigValidation {
        schema_version: MERMAID_CONFIG_SCHEMA_VERSION.to_string(),
        errors,
    }
}

fn validate_known_config_keys(
    object: &serde_json::Map<String, Value>,
    prefix: &str,
    allowed: &[&str],
    errors: &mut Vec<MermaidConfigError>,
) {
    for (key, value) in object {
        if !allowed.contains(&key.as_str()) {
            let field = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            errors.push(MermaidConfigError {
                field,
                value: value.to_string(),
                message: "is not supported by config schema 1.0.0".to_string(),
            });
        }
    }
}

/// Every `enum` in the schema, as `(dotted-field, variants)` pairs, walked recursively so a
/// nested section added later is validated without touching this function. `prefix` carries
/// the dotted path of the object currently being walked (`""` at the root).
fn schema_enums<'a>(schema: &'a Value, prefix: &str) -> Vec<(String, &'a Vec<Value>)> {
    let mut out = Vec::new();
    let Some(properties) = schema["properties"].as_object() else {
        return out;
    };
    for (key, property) in properties {
        let field = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        if let Some(variants) = property["enum"].as_array() {
            out.push((field.clone(), variants));
        }
        if property["type"] == "object" {
            out.extend(schema_enums(property, &field));
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidThemeOverrides {
    pub theme: Option<String>,
    pub theme_variables: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidInitConfig {
    pub theme: Option<String>,
    pub theme_variables: BTreeMap<String, String>,
    pub flowchart_direction: Option<GraphDirection>,
    pub flowchart_curve: Option<String>,
    /// `flowchart.nodeSpacing` — minimum in-rank node gap, already in layout units.
    ///
    /// Whole units so this struct keeps its `Eq` derive, which the incremental layout memo relies on
    /// when it compares meta by value.
    pub node_spacing: Option<u32>,
    /// `flowchart.rankSpacing` — minimum rank gap, in layout units. See [`Self::node_spacing`].
    pub rank_spacing: Option<u32>,
    pub sequence_mirror_actors: Option<bool>,
    pub sequence_show_sequence_numbers: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class_hierarchical_namespaces: Option<bool>,
    /// Display the numeric value of each XY bar at its value end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xy_show_data_label: Option<bool>,
    /// Place enabled XY bar labels beyond the value end instead of inside the bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xy_show_data_label_outside_bar: Option<bool>,
    pub gantt_top_axis: Option<bool>,
    pub sanitize_mode: MermaidSanitizeMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidInitParse {
    pub config: MermaidInitConfig,
    pub warnings: Vec<MermaidWarning>,
    pub errors: Vec<MermaidError>,
}

#[must_use]
pub fn parse_mermaid_js_config_value(value: &Value) -> MermaidConfigParse {
    let mut parsed = MermaidConfigParse::default();
    let Some(config_obj) = value.as_object() else {
        parsed.errors.push(MermaidConfigError {
            field: "$".to_string(),
            value: value.to_string(),
            message: "Mermaid config root must be a JSON object".to_string(),
        });
        return parsed;
    };

    for (key, raw_value) in config_obj {
        match key.as_str() {
            "theme" => {
                if let Some(theme) = raw_value.as_str() {
                    parsed.config.theme = Some(theme.to_string());
                    parsed.config.palette = palette_from_theme_name(theme);
                } else {
                    push_type_error(
                        &mut parsed,
                        "theme",
                        raw_value,
                        "must be a string (for example, \"default\" or \"dark\")",
                    );
                }
            }
            "themeVariables" => {
                if let Some(theme_vars) = raw_value.as_object() {
                    for (var_key, var_value) in theme_vars {
                        if let Some(value_text) = json_scalar_to_string(var_value) {
                            parsed
                                .config
                                .theme_variables
                                .insert(var_key.clone(), value_text);
                        } else {
                            push_type_error(
                                &mut parsed,
                                &format!("themeVariables.{var_key}"),
                                var_value,
                                "must be a string, number, or boolean",
                            );
                        }
                    }
                } else {
                    push_type_error(
                        &mut parsed,
                        "themeVariables",
                        raw_value,
                        "must be an object",
                    );
                }
            }
            "class" => parse_class_config(raw_value, &mut parsed),
            "flowchart" => parse_flowchart_config(raw_value, &mut parsed),
            "sequence" => parse_sequence_config(raw_value, &mut parsed),
            "gantt" => parse_gantt_config(raw_value, &mut parsed),
            "xyChart" => parse_xychart_config(raw_value, &mut parsed),
            // Parsed by fm-parser into `IrConstraint`s. It intentionally has no entry in
            // `MermaidInitConfig`: layout constraints are diagram IR, not renderer configuration.
            "constraints" => {
                if !raw_value.is_object() {
                    push_type_error(&mut parsed, "constraints", raw_value, "must be an object");
                }
            }
            "securityLevel" => {
                if let Some(level) = raw_value.as_str() {
                    match level.to_ascii_lowercase().as_str() {
                        "strict" | "antiscript" => {
                            parsed.config.sanitize_mode = MermaidSanitizeMode::Strict;
                        }
                        "loose" => {
                            parsed.config.sanitize_mode = MermaidSanitizeMode::Lenient;
                        }
                        _ => {
                            push_warning(
                                &mut parsed,
                                format!("Unsupported securityLevel '{level}' ignored"),
                            );
                        }
                    }
                } else {
                    push_type_error(&mut parsed, "securityLevel", raw_value, "must be a string");
                }
            }
            // Common Mermaid key, but currently no equivalent runtime behavior in fm-core.
            "startOnLoad" => {
                if raw_value.is_boolean() {
                    push_warning(
                        &mut parsed,
                        "Config key 'startOnLoad' is accepted but currently ignored".to_string(),
                    );
                } else {
                    push_type_error(&mut parsed, "startOnLoad", raw_value, "must be a boolean");
                }
            }
            other => push_warning(
                &mut parsed,
                format!("Unsupported Mermaid config key '{other}' ignored"),
            ),
        }
    }

    parsed
}

#[must_use]
pub fn to_init_parse(parsed_config: MermaidConfigParse) -> MermaidInitParse {
    let init_config = MermaidInitConfig {
        theme: parsed_config.config.theme.clone(),
        theme_variables: parsed_config.config.theme_variables.clone(),
        flowchart_direction: parsed_config.config.flowchart_direction,
        flowchart_curve: parsed_config.config.flowchart_curve.clone(),
        node_spacing: parsed_config.config.node_spacing,
        rank_spacing: parsed_config.config.rank_spacing,
        sequence_mirror_actors: parsed_config.config.sequence_mirror_actors,
        sequence_show_sequence_numbers: parsed_config.config.sequence_show_sequence_numbers,
        class_hierarchical_namespaces: parsed_config.config.class_hierarchical_namespaces,
        xy_show_data_label: parsed_config.config.xy_show_data_label,
        xy_show_data_label_outside_bar: parsed_config.config.xy_show_data_label_outside_bar,
        gantt_top_axis: parsed_config.config.gantt_top_axis,
        sanitize_mode: parsed_config.config.sanitize_mode,
    };

    let errors = parsed_config
        .errors
        .into_iter()
        .map(|error| MermaidError::Parse {
            message: format!("Config field '{}': {}", error.field, error.message),
            span: Span::default(),
            expected: vec!["a valid Mermaid config value".to_string()],
        })
        .collect();

    MermaidInitParse {
        config: init_config,
        warnings: parsed_config.warnings,
        errors,
    }
}

fn parse_class_config(value: &Value, parsed: &mut MermaidConfigParse) {
    let Some(obj) = value.as_object() else {
        push_type_error(parsed, "class", value, "must be an object");
        return;
    };

    for (key, raw_value) in obj {
        match key.as_str() {
            "hierarchicalNamespaces" => {
                if let Some(enabled) = raw_value.as_bool() {
                    parsed.config.class_hierarchical_namespaces = Some(enabled);
                } else {
                    push_type_error(
                        parsed,
                        "class.hierarchicalNamespaces",
                        raw_value,
                        "must be a boolean",
                    );
                }
            }
            other => push_warning(
                parsed,
                format!("Unsupported class config key '{other}' ignored"),
            ),
        }
    }
}

fn parse_flowchart_config(value: &Value, parsed: &mut MermaidConfigParse) {
    let Some(obj) = value.as_object() else {
        push_type_error(parsed, "flowchart", value, "must be an object");
        return;
    };

    for (key, raw_value) in obj {
        match key.as_str() {
            "direction" | "rankDir" => {
                if let Some(direction_text) = raw_value.as_str() {
                    if let Some(direction) = parse_graph_direction_token(direction_text) {
                        parsed.config.flowchart_direction = Some(direction);
                    } else {
                        push_warning(
                            parsed,
                            format!("Unsupported flowchart direction '{direction_text}' ignored"),
                        );
                    }
                } else {
                    push_type_error(
                        parsed,
                        &format!("flowchart.{key}"),
                        raw_value,
                        "must be a direction string (LR, RL, TB, TD, BT)",
                    );
                }
            }
            "curve" => {
                if let Some(curve) = raw_value.as_str() {
                    parsed.config.flowchart_curve = Some(curve.to_string());
                } else {
                    push_type_error(parsed, "flowchart.curve", raw_value, "must be a string");
                }
            }
            // Mermaid's spacing options, already in layout units, so no conversion — unlike DOT's
            // `nodesep`/`ranksep`, which are inches and are converted by the DOT parser.
            "nodeSpacing" | "rankSpacing" => {
                match raw_value.as_f64() {
                    // Rejecting negatives here rather than clamping: a negative gap is not a smaller
                    // gap, it is a request the layout cannot honor, and silently reading it as 0
                    // would collapse the diagram while looking like it worked.
                    Some(number) if number.is_finite() && number >= 0.0 => {
                        let units = number.round().min(f64::from(u32::MAX)) as u32;
                        if key == "nodeSpacing" {
                            parsed.config.node_spacing = Some(units);
                        } else {
                            parsed.config.rank_spacing = Some(units);
                        }
                    }
                    _ => push_type_error(
                        parsed,
                        &format!("flowchart.{key}"),
                        raw_value,
                        "must be a non-negative number of layout units",
                    ),
                }
            }
            other => push_warning(
                parsed,
                format!("Unsupported flowchart config key '{other}' ignored"),
            ),
        }
    }
}

fn parse_xychart_config(value: &Value, parsed: &mut MermaidConfigParse) {
    let Some(obj) = value.as_object() else {
        push_type_error(parsed, "xyChart", value, "must be an object");
        return;
    };
    for (key, value) in obj {
        let option = match key.as_str() {
            "showDataLabel" => &mut parsed.config.xy_show_data_label,
            "showDataLabelOutsideBar" => &mut parsed.config.xy_show_data_label_outside_bar,
            other => {
                push_warning(
                    parsed,
                    format!("Unsupported xyChart config key '{other}' ignored"),
                );
                continue;
            }
        };
        if let Some(enabled) = value.as_bool() {
            *option = Some(enabled);
        } else {
            push_type_error(
                parsed,
                &format!("xyChart.{key}"),
                value,
                "must be a boolean",
            );
        }
    }
}

fn parse_gantt_config(value: &Value, parsed: &mut MermaidConfigParse) {
    let Some(obj) = value.as_object() else {
        push_type_error(parsed, "gantt", value, "must be an object");
        return;
    };

    for (key, raw_value) in obj {
        match key.as_str() {
            "topAxis" => {
                if let Some(enabled) = raw_value.as_bool() {
                    parsed.config.gantt_top_axis = Some(enabled);
                } else {
                    push_type_error(parsed, "gantt.topAxis", raw_value, "must be a boolean");
                }
            }
            other => push_warning(
                parsed,
                format!("Unsupported gantt config key '{other}' ignored"),
            ),
        }
    }
}

fn parse_sequence_config(value: &Value, parsed: &mut MermaidConfigParse) {
    let Some(obj) = value.as_object() else {
        push_type_error(parsed, "sequence", value, "must be an object");
        return;
    };

    for (key, raw_value) in obj {
        match key.as_str() {
            "mirrorActors" => {
                if let Some(mirror) = raw_value.as_bool() {
                    parsed.config.sequence_mirror_actors = Some(mirror);
                } else {
                    push_type_error(
                        parsed,
                        "sequence.mirrorActors",
                        raw_value,
                        "must be a boolean",
                    );
                }
            }
            "showSequenceNumbers" => {
                if let Some(show_numbers) = raw_value.as_bool() {
                    parsed.config.sequence_show_sequence_numbers = Some(show_numbers);
                } else {
                    push_type_error(
                        parsed,
                        "sequence.showSequenceNumbers",
                        raw_value,
                        "must be a boolean",
                    );
                }
            }
            other => push_warning(
                parsed,
                format!("Unsupported sequence config key '{other}' ignored"),
            ),
        }
    }
}

fn push_type_error(parsed: &mut MermaidConfigParse, field: &str, value: &Value, message: &str) {
    parsed.errors.push(MermaidConfigError {
        field: field.to_string(),
        value: value.to_string(),
        message: message.to_string(),
    });
}

fn push_warning(parsed: &mut MermaidConfigParse, message: String) {
    parsed.warnings.push(MermaidWarning {
        code: MermaidWarningCode::UnsupportedFeature,
        message,
        span: Span::default(),
    });
}

fn json_scalar_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn parse_graph_direction_token(token: &str) -> Option<GraphDirection> {
    match token.trim().to_ascii_uppercase().as_str() {
        "LR" => Some(GraphDirection::LR),
        "RL" => Some(GraphDirection::RL),
        "TB" => Some(GraphDirection::TB),
        "TD" => Some(GraphDirection::TD),
        "BT" => Some(GraphDirection::BT),
        _ => None,
    }
}

fn palette_from_theme_name(theme: &str) -> DiagramPalettePreset {
    match theme.trim().to_ascii_lowercase().as_str() {
        "corporate" => DiagramPalettePreset::Corporate,
        "neon" => DiagramPalettePreset::Neon,
        "monochrome" => DiagramPalettePreset::Monochrome,
        "pastel" => DiagramPalettePreset::Pastel,
        "highcontrast" | "high-contrast" => DiagramPalettePreset::HighContrast,
        _ => DiagramPalettePreset::Default,
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidComplexity {
    pub nodes: usize,
    pub edges: usize,
    pub labels: usize,
    pub clusters: usize,
    pub ports: usize,
    pub style_refs: usize,
    pub score: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidPressureSource {
    #[default]
    Unavailable,
    Native,
    Wasm,
}

impl MermaidPressureSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Native => "native",
            Self::Wasm => "wasm",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidPressureTier {
    #[default]
    Unknown,
    Nominal,
    Elevated,
    High,
    Critical,
}

impl MermaidPressureTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Nominal => "nominal",
            Self::Elevated => "elevated",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    #[must_use]
    pub const fn from_quantized_score(score_permille: u16, telemetry_available: bool) -> Self {
        if !telemetry_available {
            return Self::Unknown;
        }
        match score_permille {
            0..=349 => Self::Nominal,
            350..=649 => Self::Elevated,
            650..=849 => Self::High,
            _ => Self::Critical,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidPressureReport {
    pub source: MermaidPressureSource,
    pub telemetry_available: bool,
    pub conservative_fallback: bool,
    pub tier: MermaidPressureTier,
    pub quantized_score_permille: u16,
    pub cpu_pressure_permille: Option<u16>,
    pub memory_pressure_permille: Option<u16>,
    pub io_pressure_permille: Option<u16>,
    pub available_parallelism: Option<usize>,
    pub rss_mib: Option<u64>,
    pub frame_budget_ms: Option<u16>,
    pub frame_time_ms: Option<u16>,
    pub event_loop_lag_ms: Option<u16>,
    pub worker_saturation_permille: Option<u16>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidNativePressureSignals {
    pub cpu_pressure_permille: Option<u16>,
    pub memory_pressure_permille: Option<u16>,
    pub io_pressure_permille: Option<u16>,
    pub available_parallelism: Option<usize>,
    pub rss_mib: Option<u64>,
}

impl MermaidNativePressureSignals {
    #[must_use]
    pub fn sample() -> Self {
        Self {
            cpu_pressure_permille: env_permille("FM_PRESSURE_CPU_PERMILLE"),
            memory_pressure_permille: env_permille("FM_PRESSURE_MEMORY_PERMILLE"),
            io_pressure_permille: env_permille("FM_PRESSURE_IO_PERMILLE"),
            available_parallelism: env_usize("FM_PRESSURE_AVAILABLE_PARALLELISM")
                .or_else(|| std::thread::available_parallelism().ok().map(usize::from)),
            rss_mib: env_u64("FM_PRESSURE_RSS_MIB").or_else(read_process_rss_mib),
        }
    }

    #[must_use]
    pub fn into_report(self) -> MermaidPressureReport {
        let parallelism_pressure =
            self.available_parallelism
                .map(|parallelism| match parallelism {
                    0..=1 => 900,
                    2 => 700,
                    3..=4 => 450,
                    5..=8 => 250,
                    _ => 100,
                });
        let rss_pressure = self.rss_mib.map(|rss_mib| match rss_mib {
            0..=255 => 120,
            256..=511 => 320,
            512..=1023 => 560,
            1024..=2047 => 760,
            _ => 920,
        });
        let quantized_score_permille = [
            self.cpu_pressure_permille,
            self.memory_pressure_permille,
            self.io_pressure_permille,
            parallelism_pressure,
            rss_pressure,
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0);
        let telemetry_available = self.cpu_pressure_permille.is_some()
            || self.memory_pressure_permille.is_some()
            || self.io_pressure_permille.is_some()
            || self.available_parallelism.is_some()
            || self.rss_mib.is_some();
        let mut notes = Vec::new();
        if !telemetry_available {
            notes.push(String::from(
                "native telemetry unavailable; pressure tier is unknown and callers should use a conservative policy",
            ));
        }
        if self.available_parallelism.is_none() {
            notes.push(String::from("available parallelism probe unavailable"));
        }
        if self.rss_mib.is_none() {
            notes.push(String::from("rss probe unavailable"));
        }
        MermaidPressureReport {
            source: if telemetry_available {
                MermaidPressureSource::Native
            } else {
                MermaidPressureSource::Unavailable
            },
            telemetry_available,
            conservative_fallback: !telemetry_available,
            tier: MermaidPressureTier::from_quantized_score(
                quantized_score_permille,
                telemetry_available,
            ),
            quantized_score_permille,
            cpu_pressure_permille: self.cpu_pressure_permille,
            memory_pressure_permille: self.memory_pressure_permille,
            io_pressure_permille: self.io_pressure_permille,
            available_parallelism: self.available_parallelism,
            rss_mib: self.rss_mib,
            frame_budget_ms: None,
            frame_time_ms: None,
            event_loop_lag_ms: None,
            worker_saturation_permille: None,
            notes,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidWasmPressureSignals {
    pub frame_budget_ms: Option<u16>,
    pub frame_time_ms: Option<u16>,
    pub event_loop_lag_ms: Option<u16>,
    pub worker_saturation_permille: Option<u16>,
}

impl MermaidWasmPressureSignals {
    #[must_use]
    pub fn into_report(self) -> MermaidPressureReport {
        let frame_pressure = match (self.frame_budget_ms, self.frame_time_ms) {
            (Some(budget), Some(frame_time)) if budget > 0 => {
                let scaled = (u32::from(frame_time) * 1_000) / u32::from(budget);
                Some(scaled.min(1_000) as u16)
            }
            _ => None,
        };
        let lag_pressure = self
            .event_loop_lag_ms
            .map(|lag_ms| (u32::from(lag_ms) * 50).min(1_000) as u16);
        let quantized_score_permille = [
            frame_pressure,
            lag_pressure,
            self.worker_saturation_permille
                .map(|value| value.min(1_000)),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0);
        let telemetry_available = self.frame_budget_ms.is_some()
            || self.frame_time_ms.is_some()
            || self.event_loop_lag_ms.is_some()
            || self.worker_saturation_permille.is_some();
        let mut notes = Vec::new();
        if !telemetry_available {
            notes.push(String::from(
                "wasm telemetry unavailable; pressure tier is unknown and callers should use a conservative policy",
            ));
        } else if self.frame_budget_ms.is_none() || self.frame_time_ms.is_none() {
            notes.push(String::from(
                "frame budget telemetry incomplete; using event-loop and worker proxies only",
            ));
        }
        MermaidPressureReport {
            source: if telemetry_available {
                MermaidPressureSource::Wasm
            } else {
                MermaidPressureSource::Unavailable
            },
            telemetry_available,
            conservative_fallback: !telemetry_available,
            tier: MermaidPressureTier::from_quantized_score(
                quantized_score_permille,
                telemetry_available,
            ),
            quantized_score_permille,
            cpu_pressure_permille: None,
            memory_pressure_permille: None,
            io_pressure_permille: None,
            available_parallelism: None,
            rss_mib: None,
            frame_budget_ms: self.frame_budget_ms,
            frame_time_ms: self.frame_time_ms,
            event_loop_lag_ms: self.event_loop_lag_ms,
            worker_saturation_permille: self.worker_saturation_permille,
            notes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidStageBudgetLedger {
    pub stage: Cow<'static, str>,
    pub allocated_ms: u64,
    pub used_ms: u64,
    pub remaining_ms: u64,
    pub exceeded: bool,
}

impl MermaidStageBudgetLedger {
    #[must_use]
    pub fn new(stage: impl Into<Cow<'static, str>>, allocated_ms: u64) -> Self {
        Self {
            stage: stage.into(),
            allocated_ms,
            used_ms: 0,
            remaining_ms: allocated_ms,
            exceeded: false,
        }
    }

    pub const fn consume(&mut self, used_ms: u64) {
        self.used_ms = used_ms;
        self.remaining_ms = self.allocated_ms.saturating_sub(used_ms);
        self.exceeded = used_ms > self.allocated_ms;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidBudgetEvent {
    pub kind: Cow<'static, str>,
    pub stage: Option<Cow<'static, str>>,
    pub allocated_ms: Option<u64>,
    pub used_ms: Option<u64>,
    pub remaining_ms: Option<u64>,
    pub remaining_total_ms: u64,
    pub exceeded: bool,
    pub note: Option<Cow<'static, str>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidBudgetLedger {
    pub arbitration_policy: Cow<'static, str>,
    pub total_budget_ms: u64,
    pub remaining_total_ms: u64,
    pub exhausted: bool,
    pub pressure_tier: MermaidPressureTier,
    pub parse: MermaidStageBudgetLedger,
    pub layout: MermaidStageBudgetLedger,
    pub render: MermaidStageBudgetLedger,
    pub notes: Vec<String>,
    pub events: Vec<MermaidBudgetEvent>,
}

impl Default for MermaidBudgetLedger {
    fn default() -> Self {
        Self::new(&MermaidNativePressureSignals::default().into_report())
    }
}

/// The per-stage time split a [`MermaidBudgetLedger`] plans at construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlannedStageBudgets {
    parse_ms: u64,
    layout_ms: u64,
    render_ms: u64,
}

impl MermaidBudgetLedger {
    const ARBITRATION_POLICY: &'static str = "parse_first_then_layout_heavy_then_render_tail";
    const EXPECTED_EVENT_CAPACITY: usize = 12;

    #[must_use]
    pub fn new(pressure: &MermaidPressureReport) -> Self {
        Self::new_with_event_capacity(pressure, Self::EXPECTED_EVENT_CAPACITY)
    }

    /// The stage split as *planned*, before any stage has been measured.
    ///
    /// A pure function of the pressure tier's total budget: same tier in, same split out, on any
    /// host, under any load. Everything that can reach rendered output reads the split from here
    /// rather than from [`Self::layout`] / [`Self::render`], whose `allocated_ms` is rebalanced
    /// from the MEASURED parse time — see [`Self::rebalance_after_parse`].
    const fn planned_stage_budgets(total_budget_ms: u64) -> PlannedStageBudgets {
        let parse_ms = total_budget_ms.div_ceil(5);
        let render_ms = total_budget_ms.div_ceil(5);
        let layout_ms = total_budget_ms
            .saturating_sub(parse_ms)
            .saturating_sub(render_ms);
        PlannedStageBudgets {
            parse_ms,
            layout_ms,
            render_ms,
        }
    }

    const fn total_budget_for(tier: MermaidPressureTier) -> u64 {
        match tier {
            MermaidPressureTier::Unknown | MermaidPressureTier::High => 120,
            MermaidPressureTier::Nominal => 250,
            MermaidPressureTier::Elevated => 180,
            MermaidPressureTier::Critical => 80,
        }
    }

    fn new_with_event_capacity(pressure: &MermaidPressureReport, event_capacity: usize) -> Self {
        let total_budget_ms = Self::total_budget_for(pressure.tier);
        let PlannedStageBudgets {
            parse_ms: parse_budget_ms,
            layout_ms: layout_budget_ms,
            render_ms: render_budget_ms,
        } = Self::planned_stage_budgets(total_budget_ms);
        let mut notes = Vec::new();
        if pressure.conservative_fallback {
            notes.push(String::from(
                "telemetry unavailable; broker used conservative global budget defaults",
            ));
        }
        let mut ledger = Self {
            arbitration_policy: Cow::Borrowed(Self::ARBITRATION_POLICY),
            total_budget_ms,
            remaining_total_ms: total_budget_ms,
            exhausted: false,
            pressure_tier: pressure.tier,
            parse: MermaidStageBudgetLedger::new("parse", parse_budget_ms),
            layout: MermaidStageBudgetLedger::new("layout", layout_budget_ms),
            render: MermaidStageBudgetLedger::new("render", render_budget_ms),
            notes,
            events: Vec::with_capacity(event_capacity),
        };
        ledger.push_stage_event(
            "allocate",
            "parse",
            ledger.parse.allocated_ms,
            ledger.parse.used_ms,
            ledger.parse.remaining_ms,
            ledger.parse.exceeded,
            None,
        );
        ledger.push_stage_event(
            "allocate",
            "layout",
            ledger.layout.allocated_ms,
            ledger.layout.used_ms,
            ledger.layout.remaining_ms,
            ledger.layout.exceeded,
            None,
        );
        ledger.push_stage_event(
            "allocate",
            "render",
            ledger.render.allocated_ms,
            ledger.render.used_ms,
            ledger.render.remaining_ms,
            ledger.render.exceeded,
            None,
        );
        if pressure.conservative_fallback {
            ledger.events.push(MermaidBudgetEvent {
                kind: Cow::Borrowed("policy_note"),
                stage: None,
                allocated_ms: None,
                used_ms: None,
                remaining_ms: None,
                remaining_total_ms: ledger.snapshot_remaining_total_ms(),
                exceeded: false,
                note: Some(Cow::Borrowed(
                    "telemetry unavailable; broker used conservative global budget defaults",
                )),
            });
        }
        ledger
    }

    pub fn record_parse(&mut self, used_ms: u64) {
        self.parse.consume(used_ms);
        self.push_stage_event(
            "consume",
            "parse",
            self.parse.allocated_ms,
            self.parse.used_ms,
            self.parse.remaining_ms,
            self.parse.exceeded,
            None,
        );
        self.rebalance_after_parse();
        self.finish_stage_accounting();
    }

    pub fn record_layout(&mut self, used_ms: u64) {
        self.layout.consume(used_ms);
        self.push_stage_event(
            "consume",
            "layout",
            self.layout.allocated_ms,
            self.layout.used_ms,
            self.layout.remaining_ms,
            self.layout.exceeded,
            None,
        );
        self.finish_stage_accounting();
    }

    pub fn record_render(&mut self, used_ms: u64) {
        self.render.consume(used_ms);
        self.push_stage_event(
            "consume",
            "render",
            self.render.allocated_ms,
            self.render.used_ms,
            self.render.remaining_ms,
            self.render.exceeded,
            None,
        );
        self.finish_stage_accounting();
    }

    /// Layout time guardrail, in milliseconds.
    ///
    /// Derived from the PLANNED layout share, never from [`Self::layout`]`.allocated_ms`. The
    /// distinction is the whole point: `allocated_ms` is rebalanced from the measured parse time,
    /// so deriving a guardrail from it makes the layout guardrail — and through it the selected
    /// algorithm, the geometry, and the output bytes — a function of how busy the host happened to
    /// be. Two renders of the same document on the same binary would then disagree.
    #[must_use]
    pub fn layout_time_budget_ms(&self) -> usize {
        usize::try_from(
            Self::planned_stage_budgets(self.total_budget_ms)
                .layout_ms
                .max(1),
        )
        .unwrap_or(usize::MAX)
    }

    /// Layout iteration guardrail. Planned-share derived, for the reason on
    /// [`Self::layout_time_budget_ms`].
    #[must_use]
    pub fn layout_iteration_budget(&self, default_budget: usize) -> usize {
        scale_budget(
            default_budget,
            Self::planned_stage_budgets(self.total_budget_ms).layout_ms,
            250,
        )
    }

    /// Edge-routing operation guardrail. Planned-share derived, for the reason on
    /// [`Self::layout_time_budget_ms`].
    #[must_use]
    pub fn route_budget(&self, default_budget: usize) -> usize {
        scale_budget(
            default_budget,
            Self::planned_stage_budgets(self.total_budget_ms).layout_ms,
            250,
        )
    }

    /// Whether the caller should drop decorative render work (theme, shadows).
    ///
    /// Planned-share derived, for the reason on [`Self::layout_time_budget_ms`]: this one selects
    /// a different THEME in the CLI, so a measured-time input here changes output bytes directly.
    #[must_use]
    pub const fn should_simplify_render(&self) -> bool {
        matches!(
            self.pressure_tier,
            MermaidPressureTier::High | MermaidPressureTier::Critical
        ) || Self::planned_stage_budgets(self.total_budget_ms).render_ms <= 24
    }

    /// Re-split what the total budget has left after the measured parse.
    ///
    /// This is ACCOUNTING, and it is reported as such: it records that a slow parse left less room
    /// for the stages that follow. It must not be read by anything that can change rendered
    /// output, because `parse.used_ms` is measured wall time — the guardrail accessors above
    /// deliberately read the planned split instead.
    fn rebalance_after_parse(&mut self) {
        let remaining_total = self.total_budget_ms.saturating_sub(self.parse.used_ms);
        let render_budget_ms = remaining_total.div_ceil(4);
        let layout_budget_ms = remaining_total.saturating_sub(render_budget_ms);
        self.layout.allocated_ms = layout_budget_ms;
        self.layout.remaining_ms = layout_budget_ms;
        self.render.allocated_ms = render_budget_ms;
        self.render.remaining_ms = render_budget_ms;
        self.push_stage_event(
            "rebalance",
            "layout",
            self.layout.allocated_ms,
            self.layout.used_ms,
            self.layout.remaining_ms,
            self.layout.exceeded,
            Some("layout share increased after parse arbitration"),
        );
        self.push_stage_event(
            "rebalance",
            "render",
            self.render.allocated_ms,
            self.render.used_ms,
            self.render.remaining_ms,
            self.render.exceeded,
            Some("render tail budget recalculated after parse arbitration"),
        );
    }

    fn finish_stage_accounting(&mut self) {
        let used_total = self
            .parse
            .used_ms
            .saturating_add(self.layout.used_ms)
            .saturating_add(self.render.used_ms);
        self.remaining_total_ms = self.total_budget_ms.saturating_sub(used_total);
        self.exhausted = used_total > self.total_budget_ms;
        self.events.push(MermaidBudgetEvent {
            kind: Cow::Borrowed("accounting"),
            stage: None,
            allocated_ms: None,
            used_ms: Some(used_total),
            remaining_ms: None,
            remaining_total_ms: self.snapshot_remaining_total_ms(),
            exceeded: self.exhausted,
            note: Some(Cow::Borrowed(if self.exhausted {
                "global budget exhausted"
            } else {
                "global budget accounting updated"
            })),
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn push_stage_event(
        &mut self,
        kind: &'static str,
        stage: &'static str,
        allocated_ms: u64,
        used_ms: u64,
        remaining_ms: u64,
        exceeded: bool,
        note: Option<&'static str>,
    ) {
        self.events.push(MermaidBudgetEvent {
            kind: Cow::Borrowed(kind),
            stage: Some(Cow::Borrowed(stage)),
            allocated_ms: Some(allocated_ms),
            used_ms: Some(used_ms),
            remaining_ms: Some(remaining_ms),
            remaining_total_ms: self.snapshot_remaining_total_ms(),
            exceeded,
            note: note.map(Cow::Borrowed),
        });
    }

    const fn snapshot_remaining_total_ms(&self) -> u64 {
        self.total_budget_ms
            .saturating_sub(self.current_used_total_ms())
    }

    const fn current_used_total_ms(&self) -> u64 {
        self.parse
            .used_ms
            .saturating_add(self.layout.used_ms)
            .saturating_add(self.render.used_ms)
    }
}

fn scale_budget(default_budget: usize, allocated_ms: u64, baseline_ms: u64) -> usize {
    let numerator = (default_budget as u128)
        .saturating_mul(u128::from(allocated_ms.max(1)))
        .div_ceil(u128::from(baseline_ms.max(1)));
    numerator.max(1).min(usize::MAX as u128) as usize
}

fn env_permille(key: &str) -> Option<u16> {
    env_u16(key).map(|value| value.min(1_000))
}

fn env_u16(key: &str) -> Option<u16> {
    std::env::var(key).ok()?.trim().parse().ok()
}

fn env_u64(key: &str) -> Option<u64> {
    std::env::var(key).ok()?.trim().parse().ok()
}

fn env_usize(key: &str) -> Option<usize> {
    std::env::var(key).ok()?.trim().parse().ok()
}

fn read_process_rss_mib() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest
                .split_whitespace()
                .find_map(|token| token.parse::<u64>().ok())?;
            return Some(kib.div_ceil(1024));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidFidelity {
    Rich,
    #[default]
    Normal,
    Compact,
    Outline,
}

/// User-selectable quality mode that biases degradation thresholds.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidQualityMode {
    /// Full quality, no degradation even under pressure.
    QualityFirst,
    /// Default: degrade when budgets are exceeded.
    #[default]
    Auto,
    /// Trade quality for speed when budget pressure is Elevated or higher.
    Balanced,
    /// Aggressively degrade to minimize latency.
    LatencyFirst,
}

impl MermaidQualityMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QualityFirst => "quality-first",
            Self::Auto => "auto",
            Self::Balanced => "balanced",
            Self::LatencyFirst => "latency-first",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct MermaidDegradationPlan {
    pub target_fidelity: MermaidFidelity,
    pub hide_labels: bool,
    pub collapse_clusters: bool,
    pub simplify_routing: bool,
    pub reduce_decoration: bool,
    pub force_glyph_mode: Option<MermaidGlyphMode>,
}

impl MermaidDegradationPlan {
    /// Returns true if any degradation operator is active.
    #[must_use]
    pub const fn is_degraded(&self) -> bool {
        !matches!(
            self.target_fidelity,
            MermaidFidelity::Normal | MermaidFidelity::Rich
        ) || self.hide_labels
            || self.collapse_clusters
            || self.simplify_routing
            || self.reduce_decoration
            || self.force_glyph_mode.is_some()
    }

    /// Produce a human-readable explanation of what degradation was applied and why.
    #[must_use]
    pub fn explain(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.is_degraded() {
            lines.push(String::from(
                "No degradation applied; rendering at full quality.",
            ));
            return lines;
        }
        lines.push(String::from("Degraded rendering active:"));
        if self.reduce_decoration {
            lines.push(String::from(
                "  - Decoration reduced: shadows, gradients, and glow effects disabled.",
            ));
        }
        if self.simplify_routing {
            lines.push(String::from(
                "  - Edge routing simplified to reduce layout computation.",
            ));
        }
        if self.force_glyph_mode.is_some() {
            lines.push(String::from(
                "  - Terminal output forced to ASCII glyphs for faster rendering.",
            ));
        }
        match self.target_fidelity {
            MermaidFidelity::Compact => {
                lines.push(String::from(
                    "  - Fidelity downgraded to Compact (reduced detail).",
                ));
            }
            MermaidFidelity::Outline => {
                lines.push(String::from(
                    "  - Fidelity downgraded to Outline (skeleton only).",
                ));
            }
            _ => {}
        }
        if self.collapse_clusters {
            lines.push(String::from("  - Cluster/subgraph boundaries collapsed."));
        }
        if self.hide_labels {
            lines.push(String::from("  - Non-essential labels hidden."));
        }
        lines.push(String::from(
            "Remediation: reduce diagram complexity, lower pressure (close competing processes), or use --quality-mode=quality-first to force full quality.",
        ));
        lines
    }
}

/// A named degradation operator that can be applied to reduce rendering cost.
///
/// Operators are ordered by cost-effectiveness: cheap quality reductions first,
/// expensive structural changes last. The ordering is deterministic and stable.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum DegradationOperator {
    /// Disable gradient fills and drop shadows.
    ReduceDecoration,
    /// Switch edge routing from orthogonal/spline to simplified straight lines.
    SimplifyRouting,
    /// Force ASCII glyph mode in terminal rendering.
    ForceAsciiGlyphs,
    /// Drop fidelity from Rich/Normal to Compact.
    DowngradeToCompact,
    /// Collapse cluster/subgraph boundaries (render as flat).
    CollapseClusters,
    /// Elide non-essential labels (keep only node IDs).
    HideLabels,
    /// Drop fidelity to Outline (skeleton only).
    DowngradeToOutline,
}

impl DegradationOperator {
    /// Canonical ordering: lower index = applied first (cheapest quality loss).
    /// This ordering is the tie-break rule for determinism.
    #[must_use]
    pub const fn ordinal(self) -> u8 {
        match self {
            Self::ReduceDecoration => 0,
            Self::SimplifyRouting => 1,
            Self::ForceAsciiGlyphs => 2,
            Self::DowngradeToCompact => 3,
            Self::CollapseClusters => 4,
            Self::HideLabels => 5,
            Self::DowngradeToOutline => 6,
        }
    }

    /// All operators in canonical order (cheapest first).
    #[must_use]
    pub const fn all_in_order() -> [Self; 7] {
        [
            Self::ReduceDecoration,
            Self::SimplifyRouting,
            Self::ForceAsciiGlyphs,
            Self::DowngradeToCompact,
            Self::CollapseClusters,
            Self::HideLabels,
            Self::DowngradeToOutline,
        ]
    }

    /// Apply this operator to a mutable degradation plan.
    pub const fn apply(self, plan: &mut MermaidDegradationPlan) {
        match self {
            Self::ReduceDecoration => plan.reduce_decoration = true,
            Self::SimplifyRouting => plan.simplify_routing = true,
            Self::ForceAsciiGlyphs => {
                plan.force_glyph_mode = Some(MermaidGlyphMode::Ascii);
            }
            Self::DowngradeToCompact => {
                if matches!(
                    plan.target_fidelity,
                    MermaidFidelity::Rich | MermaidFidelity::Normal
                ) {
                    plan.target_fidelity = MermaidFidelity::Compact;
                }
            }
            Self::CollapseClusters => plan.collapse_clusters = true,
            Self::HideLabels => plan.hide_labels = true,
            Self::DowngradeToOutline => {
                plan.target_fidelity = MermaidFidelity::Outline;
            }
        }
    }
}

/// Input signals that drive degradation operator selection.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct DegradationContext {
    pub pressure_tier: MermaidPressureTier,
    pub route_budget_exceeded: bool,
    pub layout_budget_exceeded: bool,
    pub time_budget_exceeded: bool,
    pub node_limit_exceeded: bool,
    pub edge_limit_exceeded: bool,
}

/// Deterministically select and apply degradation operators based on context.
///
/// The selection algorithm applies operators in canonical order (cheapest first)
/// until all budget/limit violations are addressed. The result is always the same
/// for the same input — no randomness, no timing dependence.
#[must_use]
pub fn compute_degradation_plan(ctx: &DegradationContext) -> MermaidDegradationPlan {
    let mut plan = MermaidDegradationPlan::default();
    #[allow(clippy::collection_is_never_read)]
    let mut applied = Vec::new();

    let any_budget_exceeded =
        ctx.route_budget_exceeded || ctx.layout_budget_exceeded || ctx.time_budget_exceeded;

    // Walk operators in canonical order; apply each if its trigger condition is met.
    for op in DegradationOperator::all_in_order() {
        let should_apply = match op {
            DegradationOperator::ReduceDecoration => {
                any_budget_exceeded
                    || matches!(
                        ctx.pressure_tier,
                        MermaidPressureTier::High | MermaidPressureTier::Critical
                    )
            }
            DegradationOperator::SimplifyRouting => ctx.route_budget_exceeded,
            DegradationOperator::ForceAsciiGlyphs | DegradationOperator::DowngradeToCompact => {
                any_budget_exceeded
            }
            DegradationOperator::CollapseClusters => ctx.node_limit_exceeded && any_budget_exceeded,
            DegradationOperator::HideLabels => ctx.node_limit_exceeded && ctx.time_budget_exceeded,
            DegradationOperator::DowngradeToOutline => {
                matches!(ctx.pressure_tier, MermaidPressureTier::Critical)
                    && ctx.time_budget_exceeded
            }
        };
        if should_apply {
            op.apply(&mut plan);
            applied.push(op);
        }
    }
    plan
}

/// Compute the degradation plan and return the list of applied operators for audit.
#[must_use]
pub fn compute_degradation_plan_with_trace(
    ctx: &DegradationContext,
) -> (MermaidDegradationPlan, Vec<DegradationOperator>) {
    let mut plan = MermaidDegradationPlan::default();
    let mut applied = Vec::new();

    let any_budget_exceeded =
        ctx.route_budget_exceeded || ctx.layout_budget_exceeded || ctx.time_budget_exceeded;

    for op in DegradationOperator::all_in_order() {
        let should_apply = match op {
            DegradationOperator::ReduceDecoration => {
                any_budget_exceeded
                    || matches!(
                        ctx.pressure_tier,
                        MermaidPressureTier::High | MermaidPressureTier::Critical
                    )
            }
            DegradationOperator::SimplifyRouting => ctx.route_budget_exceeded,
            DegradationOperator::ForceAsciiGlyphs | DegradationOperator::DowngradeToCompact => {
                any_budget_exceeded
            }
            DegradationOperator::CollapseClusters => ctx.node_limit_exceeded && any_budget_exceeded,
            DegradationOperator::HideLabels => ctx.node_limit_exceeded && ctx.time_budget_exceeded,
            DegradationOperator::DowngradeToOutline => {
                matches!(ctx.pressure_tier, MermaidPressureTier::Critical)
                    && ctx.time_budget_exceeded
            }
        };
        if should_apply {
            op.apply(&mut plan);
            applied.push(op);
        }
    }
    (plan, applied)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct MermaidGuardReport {
    pub complexity: MermaidComplexity,
    pub label_chars_over: usize,
    pub label_lines_over: usize,
    pub node_limit_exceeded: bool,
    pub edge_limit_exceeded: bool,
    pub label_limit_exceeded: bool,
    pub route_budget_exceeded: bool,
    pub layout_budget_exceeded: bool,
    pub limits_exceeded: bool,
    pub budget_exceeded: bool,
    pub route_ops_estimate: usize,
    pub layout_iterations_estimate: usize,
    pub layout_time_estimate_ms: usize,
    pub layout_requested_algorithm: Option<String>,
    pub layout_selected_algorithm: Option<String>,
    pub guard_reason: Option<String>,
    pub observability: MermaidObservabilityIds,
    pub pressure: MermaidPressureReport,
    pub budget_broker: MermaidBudgetLedger,
    pub degradation: MermaidDegradationPlan,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidLayoutDecisionAlternative {
    pub algorithm: String,
    pub selected: bool,
    pub available_for_diagram: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidDecisionWeight {
    pub key: String,
    pub value_permille: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MermaidDecisionTrafficLight {
    Green,
    Amber,
    Red,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MermaidDecisionConstraintStatus {
    Satisfied,
    Relaxed,
    Violated,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidDecisionTrafficLightLevel {
    pub status: MermaidDecisionTrafficLight,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidDecisionPlainEnglishLevel {
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidDecisionConstraintCheck {
    pub key: String,
    pub status: MermaidDecisionConstraintStatus,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidDecisionConstraintLevel {
    pub summary: String,
    pub checks: Vec<MermaidDecisionConstraintCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidDecisionPosteriorLevel {
    pub summary: String,
    pub decision_mode: String,
    pub confidence_permille: u16,
    pub selected_expected_loss_permille: u32,
    pub state_posterior: Vec<MermaidDecisionWeight>,
    pub expected_loss: Vec<MermaidDecisionWeight>,
    pub alternatives: Vec<MermaidLayoutDecisionAlternative>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidLayoutDecisionExplanation {
    pub level_0_traffic_light: MermaidDecisionTrafficLightLevel,
    pub level_1_plain_english: MermaidDecisionPlainEnglishLevel,
    pub level_2_constraint_checks: MermaidDecisionConstraintLevel,
    pub level_3_full_posterior: MermaidDecisionPosteriorLevel,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidLayoutDecisionRecord {
    pub kind: String,
    pub trace_id: TraceId,
    pub decision_id: DecisionId,
    pub policy_id: PolicyId,
    #[serde(with = "schema_version_semver")]
    pub schema_version: SchemaVersion,
    pub requested_algorithm: String,
    pub selected_algorithm: String,
    pub capability_unavailable: bool,
    pub decision_mode: String,
    pub dispatch_reason: String,
    pub guard_reason: String,
    pub fallback_applied: bool,
    pub confidence_permille: u16,
    pub selected_expected_loss_permille: u32,
    pub node_count: usize,
    pub edge_count: usize,
    pub crossing_count: usize,
    pub reversed_edges: usize,
    pub estimated_layout_time_ms: usize,
    pub estimated_layout_iterations: usize,
    pub estimated_route_ops: usize,
    pub pressure_source: MermaidPressureSource,
    pub pressure_tier: MermaidPressureTier,
    pub budget_total_ms: u64,
    pub budget_exhausted: bool,
    pub state_posterior: Vec<MermaidDecisionWeight>,
    pub expected_loss: Vec<MermaidDecisionWeight>,
    pub alternatives: Vec<MermaidLayoutDecisionAlternative>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidLayoutDecisionLedger {
    pub entries: Vec<MermaidLayoutDecisionRecord>,
}

impl MermaidLayoutDecisionLedger {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn primary_explanation(&self) -> Option<MermaidLayoutDecisionExplanation> {
        self.entries
            .first()
            .map(MermaidLayoutDecisionRecord::explanation)
    }

    ///
    /// # Errors
    ///
    /// Returns a `serde_json::Error` if any entry cannot be serialized.
    pub fn to_jsonl(&self) -> serde_json::Result<String> {
        let mut lines = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            lines.push(serde_json::to_string(entry)?);
        }
        Ok(lines.join("\n"))
    }
}

impl MermaidLayoutDecisionRecord {
    #[must_use]
    pub fn explanation(&self) -> MermaidLayoutDecisionExplanation {
        MermaidLayoutDecisionExplanation {
            level_0_traffic_light: MermaidDecisionTrafficLightLevel {
                status: self.traffic_light_status(),
                summary: self.traffic_light_summary(),
            },
            level_1_plain_english: MermaidDecisionPlainEnglishLevel {
                summary: self.plain_english_summary(),
            },
            level_2_constraint_checks: MermaidDecisionConstraintLevel {
                summary: self.constraint_summary(),
                checks: self.constraint_checks(),
            },
            level_3_full_posterior: MermaidDecisionPosteriorLevel {
                summary: self.posterior_summary(),
                decision_mode: self.decision_mode.clone(),
                confidence_permille: self.confidence_permille,
                selected_expected_loss_permille: self.selected_expected_loss_permille,
                state_posterior: self.state_posterior.clone(),
                expected_loss: self.expected_loss.clone(),
                alternatives: self.alternatives.clone(),
                notes: self.notes.clone(),
            },
        }
    }

    fn traffic_light_status(&self) -> MermaidDecisionTrafficLight {
        if self.fallback_applied || self.capability_unavailable || self.budget_exhausted {
            MermaidDecisionTrafficLight::Red
        } else if self.confidence_permille < 700
            || matches!(
                self.pressure_tier,
                MermaidPressureTier::Elevated
                    | MermaidPressureTier::High
                    | MermaidPressureTier::Critical
            )
        {
            MermaidDecisionTrafficLight::Amber
        } else {
            MermaidDecisionTrafficLight::Green
        }
    }

    fn traffic_light_summary(&self) -> String {
        match self.traffic_light_status() {
            MermaidDecisionTrafficLight::Green => format!(
                "'{}' is a stable choice: no fallback was needed and guardrails stayed within budget.",
                self.selected_algorithm
            ),
            MermaidDecisionTrafficLight::Amber => {
                if self.confidence_permille < 700 {
                    format!(
                        "'{}' is plausible but not decisive: confidence is {} permille and operators should review the alternatives.",
                        self.selected_algorithm, self.confidence_permille
                    )
                } else {
                    format!(
                        "'{}' was selected under {} runtime pressure, so the decision should be treated as cautious rather than final.",
                        self.selected_algorithm,
                        self.pressure_tier.as_str()
                    )
                }
            }
            MermaidDecisionTrafficLight::Red => {
                if self.fallback_applied {
                    format!(
                        "Guardrails forced a fallback to '{}' because {}.",
                        self.selected_algorithm,
                        humanize_decision_text(&self.guard_reason)
                    )
                } else if self.capability_unavailable {
                    format!(
                        "The requested layout could not run on this diagram, so '{}' was substituted.",
                        self.selected_algorithm
                    )
                } else {
                    format!(
                        "The budget envelope was exhausted, so '{}' should be treated as an emergency-safe decision.",
                        self.selected_algorithm
                    )
                }
            }
        }
    }

    fn plain_english_summary(&self) -> String {
        let dispatch_reason = humanize_decision_text(&self.dispatch_reason);
        let guard_reason = humanize_decision_text(&self.guard_reason);
        if self.requested_algorithm == "auto" {
            format!(
                "Auto layout chose '{}' because {}. The runtime guard finished with {}.",
                self.selected_algorithm, dispatch_reason, guard_reason
            )
        } else if self.requested_algorithm == self.selected_algorithm {
            format!(
                "The requested '{}' layout was available for this diagram, so frankenmermaid kept it. The runtime guard finished with {}.",
                self.selected_algorithm, guard_reason
            )
        } else {
            format!(
                "frankenmermaid switched from '{}' to '{}' because {}. The runtime guard finished with {}.",
                self.requested_algorithm, self.selected_algorithm, dispatch_reason, guard_reason
            )
        }
    }

    fn constraint_summary(&self) -> String {
        if self.fallback_applied || self.budget_exhausted {
            String::from(
                "One or more runtime constraints had to be relaxed to keep the render safe.",
            )
        } else {
            String::from(
                "The requested decision constraints were satisfied without a runtime fallback.",
            )
        }
    }

    fn constraint_checks(&self) -> Vec<MermaidDecisionConstraintCheck> {
        let requested_algorithm_status = if self.requested_algorithm == self.selected_algorithm {
            MermaidDecisionConstraintStatus::Satisfied
        } else if self.capability_unavailable {
            MermaidDecisionConstraintStatus::Violated
        } else {
            MermaidDecisionConstraintStatus::Relaxed
        };
        let budget_status = if self.budget_exhausted {
            MermaidDecisionConstraintStatus::Violated
        } else if self.fallback_applied {
            MermaidDecisionConstraintStatus::Relaxed
        } else {
            MermaidDecisionConstraintStatus::Satisfied
        };
        let pressure_status = if matches!(
            self.pressure_tier,
            MermaidPressureTier::High | MermaidPressureTier::Critical
        ) {
            MermaidDecisionConstraintStatus::Relaxed
        } else {
            MermaidDecisionConstraintStatus::Satisfied
        };
        let confidence_status = if self.confidence_permille >= 700 {
            MermaidDecisionConstraintStatus::Satisfied
        } else {
            MermaidDecisionConstraintStatus::Relaxed
        };

        vec![
            MermaidDecisionConstraintCheck {
                key: String::from("requested_algorithm"),
                status: requested_algorithm_status,
                detail: format!(
                    "requested '{}', selected '{}'",
                    self.requested_algorithm, self.selected_algorithm
                ),
            },
            MermaidDecisionConstraintCheck {
                key: String::from("runtime_budget"),
                status: budget_status,
                detail: format!(
                    "guard reason '{}' with budget exhausted={}",
                    humanize_decision_text(&self.guard_reason),
                    self.budget_exhausted
                ),
            },
            MermaidDecisionConstraintCheck {
                key: String::from("pressure_tier"),
                status: pressure_status,
                detail: format!(
                    "pressure source '{}' reported tier '{}'",
                    self.pressure_source.as_str(),
                    self.pressure_tier.as_str()
                ),
            },
            MermaidDecisionConstraintCheck {
                key: String::from("confidence"),
                status: confidence_status,
                detail: format!(
                    "selector confidence={} permille; selected expected loss={} permille",
                    self.confidence_permille, self.selected_expected_loss_permille
                ),
            },
        ]
    }

    fn posterior_summary(&self) -> String {
        format!(
            "'{}' won in {} with confidence {} permille and expected loss {} permille.",
            self.selected_algorithm,
            humanize_decision_text(&self.decision_mode),
            self.confidence_permille,
            self.selected_expected_loss_permille
        )
    }
}

fn humanize_decision_text(value: &str) -> String {
    value.replace('_', " ")
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum MermaidFallbackAction {
    #[default]
    Ignore,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidFallbackPolicy {
    pub unsupported_diagram: MermaidFallbackAction,
    pub unsupported_directive: MermaidFallbackAction,
    pub unsupported_style: MermaidFallbackAction,
    pub unsupported_link: MermaidFallbackAction,
    pub unsupported_feature: MermaidFallbackAction,
}

impl Default for MermaidFallbackPolicy {
    fn default() -> Self {
        Self {
            unsupported_diagram: MermaidFallbackAction::Error,
            unsupported_directive: MermaidFallbackAction::Warn,
            unsupported_style: MermaidFallbackAction::Warn,
            unsupported_link: MermaidFallbackAction::Warn,
            unsupported_feature: MermaidFallbackAction::Warn,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidValidation {
    pub warnings: Vec<MermaidWarning>,
    pub errors: Vec<MermaidError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidCompatibilityReport {
    pub diagram_support: MermaidSupportLevel,
    pub warnings: Vec<MermaidWarning>,
    pub fatal: bool,
}

/// A source-level request for edge routing, expressed so both dialects can reach it.
///
/// Only the two shapes the layout engine implements (`EdgeRouting::Orthogonal` and
/// `EdgeRouting::Spline`). Mermaid names many curve families and DOT several spline modes; both
/// collapse onto these two rather than promising distinctions the renderer cannot draw.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum MermaidEdgeRoutingHint {
    /// Manhattan segments: Mermaid `linear`/`step*`, DOT `ortho`/`polyline`/`line`.
    Orthogonal,
    /// Smoothed corners: Mermaid `basis`/`cardinal`/`natural`/`monotone*`, DOT `curved`/`spline`.
    Curved,
}

impl MermaidEdgeRoutingHint {
    /// Map Mermaid's `flowchart.curve` name onto a routing shape.
    ///
    /// `None` for an unrecognized name, deliberately: `curve` has always accepted any string, and
    /// rejecting unknown names here would turn a tolerated input into a changed layout.
    #[must_use]
    pub fn from_mermaid_curve(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "linear" | "step" | "stepbefore" | "stepafter" => Some(Self::Orthogonal),
            "basis" | "cardinal" | "catmullrom" | "natural" | "monotonex" | "monotoney"
            | "bumpx" | "bumpy" => Some(Self::Curved),
            _ => None,
        }
    }

    /// Map DOT's `splines` value onto a routing shape.
    ///
    /// `polyline` and `line` mean straight segments, which this engine has no separate mode for, so
    /// they take the orthogonal path — the nearer of the two — rather than being silently curved.
    #[must_use]
    pub fn from_dot_splines(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ortho" | "polyline" | "line" | "false" | "none" => Some(Self::Orthogonal),
            "curved" | "spline" | "true" | "compound" => Some(Self::Curved),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MermaidDiagramMeta {
    pub diagram_type: DiagramType,
    pub direction: GraphDirection,
    pub support_level: MermaidSupportLevel,
    pub parse_mode: MermaidParseMode,
    /// The TOP-LEVEL block-beta `columns N`.
    pub block_beta_columns: Option<usize>,
    /// `columns N` written inside a block-beta group, as `(subgraph index, N)`: it shapes only
    /// that group's own grid. Folding it into [`Self::block_beta_columns`] let a nested
    /// `columns 2` resize the whole diagram.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub block_beta_group_columns: Vec<(usize, usize)>,
    /// Requested minimum gap between nodes within a rank, in layout units.
    ///
    /// A source-level HINT that overrides the engine default when present; `None` means "use the
    /// default". Whole units on purpose: this struct is `Eq` so the incremental layout memo can
    /// compare it by value, and sub-unit spacing has no observable effect on a layout whose
    /// coordinates are measured in whole units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_spacing: Option<u32>,
    /// Requested minimum gap between ranks, in layout units. See [`Self::node_spacing`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank_spacing: Option<u32>,
    /// How the source asked for edges to be routed — Mermaid `flowchart.curve` or DOT `splines`.
    /// `None` means "use the engine default".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_routing: Option<MermaidEdgeRoutingHint>,
    pub init: MermaidInitParse,
    pub theme_overrides: MermaidThemeOverrides,
    pub c4_show_legend: bool,
    pub guard: MermaidGuardReport,
    /// Visible diagram title from front matter `title:` or inline `title ...` directives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Whether [`Self::title`] came from the `---` front matter rather than a `title ...` statement.
    ///
    /// ⚠️ THE TWO SPELLINGS ARE NOT INTERCHANGEABLE UPSTREAM, WHICH IS WHY THIS IS RECORDED.
    /// Renderers must not treat "there is a title" as the whole question: mermaid 11.15.0 draws the
    /// front-matter title for `flowchart`, `class`, `gitgraph` and `requirement` but ignores a
    /// `title` STATEMENT there, and does the exact opposite for `block`, `kanban`, `timeline` and
    /// every C4 variant, which draw the statement and ignore the front matter. Measured per
    /// (family, form) in Chromium 151 against the pinned bundle. Collapsing the two forms into one
    /// flag would get four families wrong whichever way it collapsed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_from_front_matter: bool,
    /// Accessibility title from `accTitle: ...` directive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acc_title: Option<String>,
    /// Accessibility description from `accDescr: ...` or `accDescr { ... }` directive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acc_descr: Option<String>,
}

/// Severity level for diagnostics.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default, PartialOrd, Ord)]
pub enum DiagnosticSeverity {
    /// Informational hint (e.g., "consider using...")
    Hint,
    /// Something that works but could be improved
    #[default]
    Info,
    /// Potential issue that was auto-recovered
    Warning,
    /// Serious issue that may affect output quality
    Error,
}

impl DiagnosticSeverity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hint => "hint",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }

    #[must_use]
    pub const fn emoji(self) -> &'static str {
        match self {
            Self::Hint => "💡",
            Self::Info => "ℹ️",
            Self::Warning => "⚠️",
            Self::Error => "❌",
        }
    }
}

/// Category of diagnostic for filtering and grouping.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum DiagnosticCategory {
    /// Lexer/tokenization issues
    Lexer,
    /// Parser/syntax issues
    #[default]
    Parser,
    /// Semantic/validation issues
    Semantic,
    /// Recovery action was taken
    Recovery,
    /// Intent inference was performed
    Inference,
    /// Compatibility with mermaid-js
    Compatibility,
}

impl DiagnosticCategory {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lexer => "lexer",
            Self::Parser => "parser",
            Self::Semantic => "semantic",
            Self::Recovery => "recovery",
            Self::Inference => "inference",
            Self::Compatibility => "compatibility",
        }
    }
}

/// A diagnostic message with rich context for error reporting and recovery.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Diagnostic {
    /// Severity of the diagnostic
    pub severity: DiagnosticSeverity,
    /// Category for filtering/grouping
    pub category: DiagnosticCategory,
    /// Human-readable message
    pub message: String,
    /// Source location where the issue occurred
    pub span: Option<Span>,
    /// Suggested fix or action
    pub suggestion: Option<String>,
    /// What was expected (for parse errors)
    pub expected: Vec<String>,
    /// What was found (for parse errors)
    pub found: Option<String>,
    /// Related diagnostics (e.g., "also defined here")
    pub related: Vec<RelatedDiagnostic>,
    /// Machine-readable rule identifier (e.g., "classdef-not-applied")
    pub rule_id: Option<String>,
}

/// A related diagnostic location (e.g., "also defined at...")
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RelatedDiagnostic {
    pub message: String,
    pub span: Span,
}

impl Diagnostic {
    /// Create a new diagnostic with the given severity and message.
    #[must_use]
    pub fn new(severity: DiagnosticSeverity, message: impl Into<String>) -> Self {
        Self {
            severity,
            message: message.into(),
            ..Default::default()
        }
    }

    /// Create an error diagnostic.
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(DiagnosticSeverity::Error, message)
    }

    /// Create a warning diagnostic.
    #[must_use]
    pub fn warning(message: impl Into<String>) -> Self {
        Self::new(DiagnosticSeverity::Warning, message)
    }

    /// Create an info diagnostic.
    #[must_use]
    pub fn info(message: impl Into<String>) -> Self {
        Self::new(DiagnosticSeverity::Info, message)
    }

    /// Create a hint diagnostic.
    #[must_use]
    pub fn hint(message: impl Into<String>) -> Self {
        Self::new(DiagnosticSeverity::Hint, message)
    }

    /// Set the category.
    #[must_use]
    pub const fn with_category(mut self, category: DiagnosticCategory) -> Self {
        self.category = category;
        self
    }

    /// Set the source span.
    #[must_use]
    pub const fn with_span(mut self, span: Span) -> Self {
        self.span = Some(span);
        self
    }

    /// Set the suggestion.
    #[must_use]
    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }

    /// Set what was expected.
    #[must_use]
    pub fn with_expected(mut self, expected: Vec<String>) -> Self {
        self.expected = expected;
        self
    }

    /// Set what was found.
    #[must_use]
    pub fn with_found(mut self, found: impl Into<String>) -> Self {
        self.found = Some(found.into());
        self
    }

    /// Add a related diagnostic.
    #[must_use]
    pub fn with_related(mut self, message: impl Into<String>, span: Span) -> Self {
        self.related.push(RelatedDiagnostic {
            message: message.into(),
            span,
        });
        self
    }

    /// Set the machine-readable rule identifier.
    #[must_use]
    pub fn with_rule_id(mut self, rule_id: impl Into<String>) -> Self {
        self.rule_id = Some(rule_id.into());
        self
    }

    /// Check if this is an error-level diagnostic.
    #[must_use]
    pub const fn is_error(&self) -> bool {
        matches!(self.severity, DiagnosticSeverity::Error)
    }

    /// Check if this is a warning-level diagnostic.
    #[must_use]
    pub const fn is_warning(&self) -> bool {
        matches!(self.severity, DiagnosticSeverity::Warning)
    }
}

/// Stable, machine-readable diagnostics payload schema for automation surfaces.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct StructuredDiagnostic {
    pub error_code: String,
    pub severity: String,
    pub message: String,
    pub span: Option<Span>,
    pub source_line: Option<usize>,
    pub source_column: Option<usize>,
    pub rule_id: Option<String>,
    pub confidence: Option<f32>,
    pub remediation_hint: Option<String>,
}

impl StructuredDiagnostic {
    #[must_use]
    pub fn from_diagnostic(diagnostic: &Diagnostic) -> Self {
        let (source_line, source_column) = diagnostic.span.map_or((None, None), |span| {
            (
                Some(span.start.line as usize),
                Some(span.start.col as usize),
            )
        });

        Self {
            error_code: format!("mermaid/diag/{}", diagnostic.category.as_str()),
            severity: diagnostic.severity.as_str().to_string(),
            message: diagnostic.message.clone(),
            span: diagnostic.span,
            source_line,
            source_column,
            rule_id: None,
            confidence: None,
            remediation_hint: diagnostic.suggestion.clone(),
        }
    }

    #[must_use]
    pub fn from_warning(warning: &MermaidWarning) -> Self {
        Self {
            error_code: warning.code.as_str().to_string(),
            severity: DiagnosticSeverity::Warning.as_str().to_string(),
            message: warning.message.clone(),
            span: Some(warning.span),
            source_line: Some(warning.span.start.line as usize),
            source_column: Some(warning.span.start.col as usize),
            rule_id: None,
            confidence: None,
            remediation_hint: None,
        }
    }

    #[must_use]
    pub fn from_error(error: &MermaidError) -> Self {
        let span = error.span();
        let remediation_hint = match error {
            MermaidError::Parse { expected, .. } if !expected.is_empty() => {
                Some(format!("Expected one of: {}", expected.join(", ")))
            }
            _ => None,
        };

        Self {
            error_code: error.code().as_str().to_string(),
            severity: DiagnosticSeverity::Error.as_str().to_string(),
            message: error.to_string(),
            span: Some(span),
            source_line: Some(span.start.line as usize),
            source_column: Some(span.start.col as usize),
            rule_id: None,
            confidence: None,
            remediation_hint,
        }
    }

    #[must_use]
    pub fn with_rule_id(mut self, rule_id: impl Into<String>) -> Self {
        self.rule_id = Some(rule_id.into());
        self
    }

    #[must_use]
    pub const fn with_confidence(mut self, confidence: f32) -> Self {
        self.confidence = Some(confidence);
        self
    }

    #[must_use]
    pub fn with_remediation_hint(mut self, remediation_hint: impl Into<String>) -> Self {
        self.remediation_hint = Some(remediation_hint.into());
        self
    }

    #[must_use]
    pub fn severity_rank(&self) -> u8 {
        match self.severity.as_str() {
            "hint" => 1,
            "info" => 2,
            "warning" => 3,
            "error" => 4,
            _ => 0,
        }
    }
}

// ── Sequence-diagram metadata ──────────────────────────────────────────

/// Position of a note relative to participant lifelines.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum NotePosition {
    LeftOf,
    RightOf,
    Over,
}

/// Kind of interaction fragment (combined fragment) in a sequence diagram.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum FragmentKind {
    Loop,
    Alt,
    Opt,
    Par,
    Critical,
    Break,
    Rect,
}

/// Lifecycle event kind for participant creation/destruction.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum LifecycleEventKind {
    Create,
    Destroy,
}

/// An activation bar on a participant lifeline.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrActivation {
    pub participant: IrNodeId,
    pub start_edge: usize,
    pub end_edge: usize,
    pub depth: usize,
    /// Positions between steps in [`IrSequenceMeta::timeline`] at which the activation opens
    /// and closes. These retain boundaries before the first message and around notes or fragment
    /// headers. Either boundary may equal `timeline.len()`.
    ///
    /// Absent for message-only sequences and programmatic IR that uses the edge anchors above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_range: Option<std::ops::Range<usize>>,
}

/// A note attached to one or more participant lifelines.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrSequenceNote {
    pub position: NotePosition,
    pub participants: Vec<IrNodeId>,
    pub text: String,
    /// Index into `ir.edges` indicating which message this note appears after.
    /// Used for vertical positioning in the layout.
    #[serde(default)]
    pub after_edge: usize,
}

/// One alternative section inside an `Alt` fragment.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FragmentAlternative {
    pub label: String,
    pub start_edge: usize,
    pub end_edge: usize,
}

/// One step of a sequence diagram in SOURCE order (see [`IrSequenceMeta::timeline`]).
///
/// The steps carry no indices because order implies them: the k-th `Message` is `ir.edges[k]`, the
/// k-th `Note` is `notes[k]`, and the k-th `Close` is `fragments[k]` (fragments are stored in the
/// order they close); an `Else` belongs to the innermost open fragment.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum IrSequenceStep {
    Message,
    Note,
    Open,
    Else,
    Close,
}

/// A combined-fragment (interaction operand) spanning a range of messages.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrSequenceFragment {
    pub kind: FragmentKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub start_edge: usize,
    pub end_edge: usize,
    pub alternatives: Vec<FragmentAlternative>,
    pub children: Vec<usize>,
}

/// A named group of participants (rendered as a box around lifelines).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrParticipantGroup {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub participants: Vec<IrNodeId>,
}

/// A participant creation or destruction event at a specific message index.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrLifecycleEvent {
    pub kind: LifecycleEventKind,
    pub participant: IrNodeId,
    pub at_edge: usize,
}

/// A named section in a Gantt chart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrGanttSection {
    pub name: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum GanttTaskType {
    #[default]
    Normal,
    Critical,
    Done,
    Active,
    Milestone,
}

/// Every tag a gantt task carries, as mermaid carries them: four INDEPENDENT flags (bd-124ew).
///
/// `:crit, done` is a completed task on the critical path, and mermaid keeps both — its gantt db
/// threads `active` / `done` / `crit` / `milestone` through to the renderer as separate fields. A
/// single enum can only keep the last tag the parser recognised, so the critical marking vanished
/// from a bar that was also `done`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
pub struct GanttTaskFlags {
    pub crit: bool,
    pub done: bool,
    pub active: bool,
    pub milestone: bool,
}

impl GanttTaskFlags {
    /// The single visual type the bar fill is chosen from.
    ///
    /// DERIVED, so the flags stay the one source of truth. The precedence reproduces what the old
    /// last-tag-wins parser produced for every single-tag row, which is what keeps the goldens
    /// still: a lone tag maps to itself, and `Normal` when there is none. What changes is only that
    /// a combination no longer DISCARDS the other tags — they remain readable on the flags, and the
    /// renderer draws a critical border and names every tag in the accessible label.
    #[must_use]
    pub const fn primary_type(self) -> GanttTaskType {
        if self.milestone {
            GanttTaskType::Milestone
        } else if self.done {
            GanttTaskType::Done
        } else if self.active {
            GanttTaskType::Active
        } else if self.crit {
            GanttTaskType::Critical
        } else {
            GanttTaskType::Normal
        }
    }

    /// Every CSS class this task's tags earn, most general first.
    ///
    /// ALL of them, not just the primary type's: `:crit, done` is `gantt-critical gantt-done`, which
    /// is how mermaid applies its own classes and what lets an author's `classDef` reach either.
    #[must_use]
    pub fn css_classes(self) -> Vec<&'static str> {
        let mut classes = Vec::new();
        if self.crit {
            classes.push("gantt-critical");
        }
        if self.done {
            classes.push("gantt-done");
        }
        if self.active {
            classes.push("gantt-active");
        }
        if self.milestone {
            classes.push("gantt-milestone");
        }
        classes
    }

    /// The tags appended to a bar's accessible name, in a fixed order.
    ///
    /// The bar's tags are carried ONLY by its fill colour, so a reader who cannot see the colour has
    /// no other source for them — which is exactly why dropping `crit` from a done task mattered
    /// twice over.
    #[must_use]
    pub fn accessible_suffix(self) -> String {
        let mut suffix = String::new();
        for (flag, name) in [
            (self.crit, "critical"),
            (self.active, "active"),
            (self.done, "done"),
            (self.milestone, "milestone"),
        ] {
            if flag {
                suffix.push_str(", ");
                suffix.push_str(name);
            }
        }
        suffix
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum GanttDate {
    /// A date (`YYYY-MM-DD`) or a wall-clock timestamp (`YYYY-MM-DDTHH:mm:ss.SSS`).
    /// Timestamps are normalized without consulting a host timezone or the current date.
    Absolute(String),
    AfterTask(String),
    /// End at the earliest start among the named tasks, without inclusive-end adjustment.
    UntilTasks(Vec<String>),
    DurationDays(u32),
    /// An exact fixed duration for hours, minutes, seconds, milliseconds and fractional days.
    /// Keeping milliseconds integral avoids rounding short tasks out of the shared schedule.
    DurationMilliseconds(u64),
    /// Calendar months, preserving the starting day where possible and clamping at month end.
    DurationMonths(u32),
    /// Calendar years, with February 29 clamped to February 28 in a non-leap target year.
    DurationYears(u32),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum GanttExclude {
    Weekends,
    /// A recurring excluded weekday, numbered Sunday = 0 through Saturday = 6.
    Weekday(u8),
    Dates(Vec<String>),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum GanttTickInterval {
    Millisecond,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

/// A single Gantt task with parsed scheduling metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrGanttTask {
    pub node: IrNodeId,
    pub section_idx: usize,
    pub meta: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<GanttDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<GanttDate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<f32>,
    #[serde(default, skip_serializing_if = "is_default_gantt_task_flags")]
    /// The task's tags. `task_type` is derived from these via `GanttTaskFlags::primary_type`;
    /// these are the source of truth, so a combination like `:crit, done` keeps both (bd-124ew).
    pub flags: GanttTaskFlags,
}

/// Gantt-diagram-specific metadata that extends the generic IR.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrGanttMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub axis_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_interval: Option<GanttTickInterval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub today_marker_style: Option<String>,
    /// When enabled, Mermaid draws an additional axis above the task rows; the bottom axis remains.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub top_axis: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inclusive_end_dates: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekday_start: Option<u8>,
    /// First of the two weekend days: Friday = 5 or Saturday = 6 (the default).
    /// This is independent of `weekday_start`, which controls weekly axis ticks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekend_start: Option<u8>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excludes: Vec<GanttExclude>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<IrGanttSection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<IrGanttTask>,
}

impl IrGanttMeta {
    /// The recurring nonworking days as a seven-bit mask, with Sunday in bit zero.
    /// Invalid programmatic weekday values are ignored, and an invalid weekend start uses
    /// the Saturday/Sunday default. Explicit date exclusions remain in `excludes`.
    #[must_use]
    pub fn excluded_weekday_mask(&self) -> u8 {
        let weekend_start = if self.weekend_start == Some(5) { 5 } else { 6 };
        self.excludes.iter().fold(0, |mask, exclusion| {
            mask | match exclusion {
                GanttExclude::Weekends => (1 << weekend_start) | (1 << ((weekend_start + 1) % 7)),
                GanttExclude::Weekday(day) if *day < 7 => 1 << *day,
                GanttExclude::Weekday(_) | GanttExclude::Dates(_) => 0,
            }
        })
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_gantt_task_flags(value: &GanttTaskFlags) -> bool {
    !value.crit && !value.done && !value.active && !value.milestone
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum IrXySeriesKind {
    #[default]
    Bar,
    Line,
    Area,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrXyAxis {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub categories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrXySeries {
    pub kind: IrXySeriesKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nodes: Vec<IrNodeId>,
}

/// A `radar-beta` diagram: one closed curve per series over a wheel of axes (bd-sk4dv).
///
/// MEASURED against the pinned mermaid 11.15.0 bundle in Chromium 151
/// (`scratchpad/radar_probe.mjs`). The facts this shape has to carry:
///
/// * The wheel is 700x700 with its origin at the CENTRE and an outer radius of 300.
/// * Axis `i` of `n` points at `-90 + i * 360/n` degrees, so axis 0 is straight up and the rest
///   run clockwise. Four axes measured exactly `-90, 0, 90, 180`.
/// * A value maps to a radius by `(v - min) / (max - min) * 300`. `min` defaults to 0 and `max`
///   to the largest value in the document, which is why `{1,2,3}` and `{2,4,6}` render
///   BYTE-IDENTICALLY — the scale is a pure ratio, not an absolute.
/// * ⚠️ `min` IS PART OF THE FORMULA, not a display bound. `min 1` over `{1,2,3}` measurably puts
///   the first vertex at the ORIGIN, which `v / max` cannot produce.
/// * The graticule is `ticks` rings at `300 * i / ticks`, defaulting to 5 (measured 60, 120, 180,
///   240, 300).
///
/// Note `radar-beta` is the only spelling: a bare `radar` is REJECTED upstream.
/// A `venn-beta` diagram: its sets, the overlap regions it declares, and text placed in regions.
///
/// Read from the pinned mermaid 11.15.0 `vennDB`, whose rules this carries:
///
/// * a set's SIZE is the area its circle should have — `set A:20`, default 10;
/// * a `union` names two or more ALREADY-DECLARED sets and the area their overlap should have,
///   defaulting to `10 / k²` for a k-way union; its set ids are kept SORTED, as upstream sorts them,
///   so `union B,A` and `union A,B` name one region;
/// * a pair of sets that no union names is meant to be DISJOINT — upstream hands venn.js no area for
///   it, which venn.js lays out as zero overlap.
///
/// Each set is a circle node in `ir.nodes` and each labelled union / text entry a text-block node;
/// the indices here tie them back to their region, which is what the layout needs to place them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrVennMeta {
    /// Every `set`, in declaration order.
    pub sets: Vec<IrVennSet>,
    /// Every `union`, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unions: Vec<IrVennUnion>,
    /// Every `text` entry, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub texts: Vec<IrVennText>,
}

/// One `venn-beta` set: a circle whose area is `size`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrVennSet {
    /// The identifier the source used (`A` in `set A["Alpha"]`).
    pub id: String,
    /// Index of the set's circle in `ir.nodes`.
    pub node: usize,
    pub size: f64,
}

/// One `venn-beta` union: the region where every one of `sets` overlaps.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrVennUnion {
    /// Member set ids, sorted.
    pub sets: Vec<String>,
    pub size: f64,
    /// Index in `ir.nodes` of the region's label, when the union declared one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_node: Option<usize>,
}

/// One `venn-beta` text entry, drawn inside the region `sets` names.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrVennText {
    /// The region's set ids, sorted.
    pub sets: Vec<String>,
    /// The entry's own identifier (`id` in `text A id["label"]`).
    pub id: String,
    /// Index of the entry's text-block node in `ir.nodes`.
    pub node: usize,
}

/// A `wardley-beta` map, read with the pinned mermaid 11.15.0 `wardleyDb` rules.
///
/// Every drawn piece is an ordinary IR node — component dots, pipeline squares, sourcing rings,
/// inertia bars, labels, notes, annotation markers, stage and axis captions — and links, trends,
/// pipeline evolution links and (de)accelerators are ordinary edges, so every backend draws the map
/// from node boxes and edge routes alone. This meta is only what the LAYOUT needs to put each piece
/// where upstream's `wardleyRenderer` does.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrWardleyMeta {
    /// Canvas size: `size [w, h]`, else upstream's 900 × 600.
    pub width: f32,
    pub height: f32,
    /// Map positions: evolution (`x`) and visibility (`y`) as percentages, 0–100.
    pub points: Vec<IrWardleyPoint>,
    /// Every placed node, and the point it hangs off.
    pub marks: Vec<IrWardleyMark>,
    /// Stage captions in order, with each stage's span along evolution as fractions 0–1.
    pub stages: Vec<IrWardleyStage>,
    /// Pipelines; upstream re-centres the parent over its members.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pipelines: Vec<IrWardleyPipeline>,
    /// Index in `ir.clusters` of the chart frame.
    pub frame_cluster: usize,
    /// Indices in `ir.nodes` of the `Evolution` and `Visibility` axis captions.
    pub axis_nodes: [usize; 2],
}

/// A position on a `wardley-beta` map, in percent.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct IrWardleyPoint {
    pub x: f32,
    pub y: f32,
}

/// One node placed relative to a [`IrWardleyPoint`]; `dx`/`dy` are pixel offsets.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct IrWardleyMark {
    pub node: usize,
    pub point: usize,
    pub kind: IrWardleyMarkKind,
    pub dx: f32,
    pub dy: f32,
}

/// How a [`IrWardleyMark`] sits on its point.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum IrWardleyMarkKind {
    /// A component dot (radius 6), centred.
    Dot,
    /// A pipeline parent's square, centred.
    Square,
    /// A sourcing-strategy ring (radius 12), centred.
    Ring,
    /// The market symbol inside its ring, centred.
    Market,
    /// An inertia bar, centred `dx` to the right.
    Inertia,
    /// Text whose START sits at the offset point, on its baseline.
    Label,
    /// Text CENTRED on the offset point.
    Caption,
    /// A numbered annotation marker (radius 10), centred.
    Annotation,
    /// The annotations list box: top-left at the point, kept inside the chart.
    AnnotationsBox,
    /// An invisible edge endpoint at the offset point.
    Ghost,
    /// An evolution trend's end: invisible, and its arrow stops 8px short, as upstream's does.
    Target,
}

/// One `wardley-beta` evolution stage caption.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct IrWardleyStage {
    pub node: usize,
    pub start: f32,
    pub end: f32,
}

/// An `eventmodeling` diagram, read with the pinned mermaid 11.15.0 `eventmodeling` db rules.
///
/// Every timeframe is a box node and every swimlane a cluster; the flow between frames is ordinary
/// edges. This meta carries what the LAYOUT needs: the lanes top to bottom and, per frame in
/// source order, its box and lane — upstream places each box from the previous one.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrEventModelMeta {
    /// Swimlane clusters (indices into `ir.clusters`), top to bottom.
    pub lanes: Vec<usize>,
    /// Timeframes in source order: `(box node, index into lanes)`.
    pub frames: Vec<(usize, usize)>,
}

/// One `wardley-beta` pipeline: its parent's point, its members' points, and its box cluster.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrWardleyPipeline {
    pub point: usize,
    pub members: Vec<usize>,
    pub cluster: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrRadarMeta {
    /// Axis names in declaration order, which is also the order they are placed clockwise.
    pub axes: Vec<IrRadarAxis>,
    /// One closed curve per series.
    pub curves: Vec<IrRadarCurve>,
    /// Declared `min`, the value that maps to the origin. Absent means 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// Declared `max`, the value that maps to the outer ring. Absent means the largest value seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Declared `ticks`, the number of graticule rings. Absent means 5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticks: Option<u32>,
    /// Whether the graticule is drawn as rings or as polygons.
    pub graticule: RadarGraticule,
    /// Whether the per-curve legend is drawn. `showLegend false` suppresses it.
    pub show_legend: bool,
}

/// ⚠️ HAND-WRITTEN BECAUSE `show_legend` MUST DEFAULT TO TRUE. Deriving `Default` gives `false`,
/// which is the opposite of upstream: the legend is drawn unless the document writes
/// `showLegend false` (measured — suppressing it is what removes the series name from the output).
/// A derived default would have silently dropped the legend from every radar that did not ask for
/// it, which is exactly the diagram that wants one.
impl Default for IrRadarMeta {
    fn default() -> Self {
        Self {
            axes: Vec::new(),
            curves: Vec::new(),
            min: None,
            max: None,
            ticks: None,
            graticule: RadarGraticule::default(),
            show_legend: true,
        }
    }
}

impl IrRadarMeta {
    /// The value that maps to the origin.
    #[must_use]
    pub fn scale_min(&self) -> f64 {
        self.min.unwrap_or(0.0)
    }

    /// The value that maps to the outer ring: the declared `max`, else the largest value present.
    ///
    /// Falls back to `scale_min() + 1.0` rather than to 0 when there is nothing to measure, so the
    /// denominator in [`Self::radius_fraction`] can never be zero and a valueless document draws a
    /// collapsed curve instead of a NaN one.
    #[must_use]
    pub fn scale_max(&self) -> f64 {
        if let Some(max) = self.max {
            return max;
        }
        let observed = self
            .curves
            .iter()
            .flat_map(|curve| curve.values.iter().copied())
            .fold(f64::NEG_INFINITY, f64::max);
        if observed.is_finite() {
            observed
        } else {
            self.scale_min() + 1.0
        }
    }

    /// Where `value` sits between the origin (0.0) and the outer ring (1.0).
    #[must_use]
    pub fn radius_fraction(&self, value: f64) -> f64 {
        let min = self.scale_min();
        let span = self.scale_max() - min;
        if span <= 0.0 {
            return 0.0;
        }
        ((value - min) / span).clamp(0.0, 1.0)
    }

    /// Ring count, defaulting to the 5 upstream draws.
    #[must_use]
    pub fn tick_count(&self) -> u32 {
        self.ticks.filter(|&t| t > 0).unwrap_or(5)
    }
}

/// One axis of a radar wheel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrRadarAxis {
    /// The identifier, as written.
    pub id: String,
    /// The `axis a["Alpha"]` display label, when one was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub span: Span,
}

impl IrRadarAxis {
    /// What is drawn beside the axis: the display label if present, else the identifier.
    #[must_use]
    pub fn display(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.id)
    }
}

/// One series: a value per axis, drawn as a closed curve.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrRadarCurve {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub values: Vec<f64>,
    pub span: Span,
}

impl IrRadarCurve {
    /// What the legend shows: the display label if present, else the identifier.
    #[must_use]
    pub fn display(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.id)
    }
}

/// How a radar's background grid is drawn.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RadarGraticule {
    /// Concentric rings — upstream's default.
    #[default]
    Circle,
    /// Concentric n-gons through the axis points, from `graticule polygon`.
    ///
    /// ⚠️ THIS ALSO CHANGES THE CURVE. Measured: in polygon mode the series is emitted as a
    /// `<polygon>` of straight segments, not as the smoothed path circle mode draws. The option
    /// reads like it is only about the background and is not.
    Polygon,
}

/// A `treemap` diagram: a tree whose leaf values become rectangle AREAS (bd-9ghyo).
///
/// MEASURED against the pinned mermaid 11.15.0 bundle in Chromium 151
/// (`scratchpad/treemap_probe.mjs`). The facts this shape has to carry:
///
/// * Leaves are laid out so AREA is proportional to value. Two leaves of 10 and 20 in a 960x310
///   box came out 313x310 and 637x310 — areas 97030 and 197470, a ratio of 2.035 against the
///   nominal 2.0, the difference being the 10px gutter between them.
/// * Children are drawn LARGEST FIRST. Source order `A: 10` then `B: 20` renders B leftmost.
/// * An internal node's value is the SUM of its descendants — `10.5` + `4.25` displayed `14.75`
///   on the section header, never a declared number of its own.
/// * Nesting is by INDENTATION, and it is relative: two-space and four-space indentation of the
///   same document produced byte-identical output.
///
/// Stored as a flat arena with parent/child indices rather than a nested `Box` tree: the layout
/// walks it depth-first and the renderer walks it in the same order, so an index is a stable name
/// for a node that both passes can agree on without cloning subtrees.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrTreemapMeta {
    /// Every node, in DOCUMENT order.
    pub nodes: Vec<IrTreemapItem>,
    /// Indices of the outermost nodes.
    pub roots: Vec<usize>,
}

impl IrTreemapMeta {
    /// The value of node `index`: its own if it declared one, otherwise the sum of its descendants.
    ///
    /// ⚠️ NOT `children.map(value).sum()` — that is only correct one level down. A section whose
    /// children are themselves sections has no leaf children at all, and the shallow sum would make
    /// it zero. The deep-nest case measured upstream (`R` > `G` > `H` > `x: 5`) shows every one of
    /// those three headers displaying `5`, which only a recursive sum produces.
    ///
    /// A node that declared its own value is a LEAF even when the document indents lines beneath
    /// it: upstream measurably draws `"Root": 99` with an indented `"A": 10` as two SIBLING leaves
    /// totalling 109, not as a parent of 99 containing a child of 10.
    #[must_use]
    pub fn value_of(&self, index: usize) -> f64 {
        let Some(item) = self.nodes.get(index) else {
            return 0.0;
        };
        if let Some(value) = item.value {
            return value;
        }
        item.children.iter().map(|&c| self.value_of(c)).sum()
    }
}

/// One node of an [`IrTreemapMeta`] tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrTreemapItem {
    /// The quoted label. mermaid REQUIRES the quotes: `Root` unquoted is a parse error
    /// ("Expecting token of type 'EOF'"), measured against the pinned bundle.
    pub label: String,
    /// The declared value, present only on a leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    /// Nesting depth, 0 for an outermost node.
    pub depth: u32,
    /// Index of the enclosing node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    /// Indices of enclosed nodes, in document order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<usize>,
    /// `:::class` names attached to this node.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    /// Where the declaring line was.
    pub span: Span,
}

impl IrTreemapItem {
    /// Is this node drawn as a filled rectangle rather than a titled container?
    ///
    /// Keyed on the DECLARED VALUE, not on `children.is_empty()`, because upstream keys on it too:
    /// `"Root": 99` followed by indented lines is drawn as a leaf.
    #[must_use]
    pub const fn is_leaf(&self) -> bool {
        self.value.is_some() || self.children.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrXyChartMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub x_axis: IrXyAxis,
    #[serde(default)]
    pub y_axis: IrXyAxis,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<IrXySeries>,
    /// `xychart-beta horizontal`: categories run DOWN the left side and values ACROSS, so bars grow
    /// rightward. Upstream's horizontal orchestrator puts the category (x) axis on the left and the
    /// value (y) axis along the top; every backend reads this one flag so they agree.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub horizontal: bool,
}

/// One directive-scoped range of numbered sequence messages.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrSequenceAutonumberRange {
    /// First message edge numbered by this directive.
    pub start_edge: usize,
    /// First edge after this range when a later directive closes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_edge: Option<usize>,
    /// Number assigned to `start_edge`.
    pub start: u32,
    /// Number added for each later edge in the range.
    pub increment: u32,
}

/// Sequence-diagram-specific metadata that extends the generic IR.
///
/// Captures all advanced sequence constructs (activations, notes, fragments,
/// participant groups, lifecycle events, autonumbering) that do not fit in the
/// generic node/edge model.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IrSequenceMeta {
    pub autonumber: bool,
    #[serde(
        default = "default_sequence_autonumber_start",
        skip_serializing_if = "is_default_sequence_autonumber_start"
    )]
    pub autonumber_start: u32,
    #[serde(
        default = "default_sequence_autonumber_increment",
        skip_serializing_if = "is_default_sequence_autonumber_increment"
    )]
    pub autonumber_increment: u32,
    /// Directive-scoped numbering ranges. An empty list preserves legacy whole-diagram numbering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub autonumber_ranges: Vec<IrSequenceAutonumberRange>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hide_footbox: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activations: Vec<IrActivation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<IrSequenceNote>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fragments: Vec<IrSequenceFragment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub participant_groups: Vec<IrParticipantGroup>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lifecycle_events: Vec<IrLifecycleEvent>,
    /// Messages, notes and fragment boundaries in source order, so a note gets its own row and a
    /// fragment holding only notes still encloses them. Edge indices alone cannot say whether a
    /// note between two messages sits inside a `rect` that closes there or the `critical` that
    /// opens there. Empty when the diagram has no notes or fragments, or for a hand-built IR, in
    /// which case layout falls back to one row per message.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub timeline: Vec<IrSequenceStep>,
}

const fn default_sequence_autonumber_start() -> u32 {
    1
}

const fn default_sequence_autonumber_increment() -> u32 {
    1
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_sequence_autonumber_start(value: &u32) -> bool {
    *value == default_sequence_autonumber_start()
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_default_sequence_autonumber_increment(value: &u32) -> bool {
    *value == default_sequence_autonumber_increment()
}

impl Default for IrSequenceMeta {
    fn default() -> Self {
        Self {
            autonumber: false,
            autonumber_start: default_sequence_autonumber_start(),
            autonumber_increment: default_sequence_autonumber_increment(),
            autonumber_ranges: Vec::new(),
            hide_footbox: false,
            activations: Vec::new(),
            notes: Vec::new(),
            fragments: Vec::new(),
            participant_groups: Vec::new(),
            lifecycle_events: Vec::new(),
            timeline: Vec::new(),
        }
    }
}

impl IrSequenceMeta {
    #[must_use]
    pub fn autonumber_value(&self, edge_index: usize) -> Option<u64> {
        if !self.autonumber_ranges.is_empty() {
            return self
                .autonumber_ranges
                .iter()
                .find(|range| {
                    edge_index >= range.start_edge
                        && range.end_edge.is_none_or(|end_edge| edge_index < end_edge)
                })
                .map(|range| {
                    u64::from(range.start)
                        + (edge_index - range.start_edge) as u64 * u64::from(range.increment)
                });
        }

        if !self.autonumber {
            return None;
        }

        Some(
            u64::from(self.autonumber_start)
                + (edge_index as u64) * u64::from(self.autonumber_increment),
        )
    }
}

/// A single slice in a pie chart.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrPieSlice {
    pub label: String,
    /// Authored quantity, retained at the precision used by Mermaid/JavaScript numbers.
    pub value: f64,
}

impl IrPieSlice {
    /// Finite, nonnegative quantity used for both painted area and displayed values.
    #[must_use]
    pub fn nonnegative_value(&self) -> f64 {
        if self.value.is_finite() && self.value > 0.0 {
            self.value
        } else {
            0.0
        }
    }

    /// Shortest round-trip value, using scientific notation for extreme magnitudes so a
    /// valid tiny or large quantity cannot create a hundreds-of-characters-wide legend.
    #[must_use]
    pub fn value_label(&self) -> String {
        let value = self.nonnegative_value();
        if value != 0.0 && !(1e-6..1e21).contains(&value) {
            format!("{value:e}")
        } else {
            value.to_string()
        }
    }

    /// The same label is measured, painted and used as the slice's accessible name.
    #[must_use]
    pub fn legend_label(&self, show_data: bool) -> String {
        if show_data {
            format!("{} [{}]", self.label, self.value_label())
        } else {
            self.label.clone()
        }
    }
}

/// Pie-chart-specific metadata that extends the generic IR.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrPieMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub show_data: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slices: Vec<IrPieSlice>,
}

impl IrPieMeta {
    /// Source-order shares for every backend. Ordinary totals use direct f64 arithmetic;
    /// overflowing totals are accumulated relative to their largest finite value. No epsilon
    /// floor is used, so subnormal positive quantities keep their actual proportions.
    pub fn slice_fractions(&self) -> impl ExactSizeIterator<Item = f64> + '_ {
        let total = self
            .slices
            .iter()
            .map(IrPieSlice::nonnegative_value)
            .sum::<f64>();
        let (scale, total) = if total.is_finite() {
            (1.0, total)
        } else {
            let scale = self
                .slices
                .iter()
                .map(IrPieSlice::nonnegative_value)
                .fold(0.0_f64, f64::max);
            let total = self
                .slices
                .iter()
                .map(|slice| slice.nonnegative_value() / scale)
                .sum::<f64>();
            (scale, total)
        };
        self.slices.iter().map(move |slice| {
            if total > 0.0 {
                (slice.nonnegative_value() / scale) / total
            } else {
                0.0
            }
        })
    }
}

/// Serde adapters that render integer-like map keys as STRING keys.
///
/// ⚠️ WITHOUT THIS THE WASM `parse()` API FAILS OUTRIGHT for any diagram carrying such a map.
/// `fm-wasm` serializes with `serde_wasm_bindgen::Serializer::new().serialize_maps_as_objects(true)`
/// — required, because the published TS contract declares `Record<string, …>` and the default JS
/// `Map` output silently broke consumers (bd-tm1q7). That serializer rejects a non-string map key
/// with `Map key is not a string and cannot be an object key`, so `parse()` threw for EVERY gitGraph
/// and for EVERY diagram using a markdown label, while `renderSvg` on the same input succeeded.
///
/// ⚠️ AND NO NATIVE SERIALIZER REPRODUCES THAT CONSTRAINT, which is why this cannot be guarded by an
/// ordinary Rust test: `serde_json` and `toml` both stringify integer keys silently (verified —
/// `toml` emits `[commit_lanes]\n0 = 0`). The boundary guard is
/// `scripts/headtohead/wasm_parse_conformance.mjs`, which drives the built bundle.
///
/// The emitted JSON is unchanged: `serde_json` already wrote these keys as strings, so this makes
/// the WASM path agree with the native one rather than altering the wire format.
pub mod string_keyed_map {
    use super::{BTreeMap, IrLabelId};
    use serde::de::{Deserialize, Deserializer, Error as _};
    use serde::ser::{Serialize, SerializeMap, Serializer};

    /// A map key that can round-trip through a JSON object key.
    pub trait KeyAsString: Sized + Ord {
        /// Render as an object key.
        fn to_key(&self) -> String;
        /// Parse back from an object key.
        fn from_key(key: &str) -> Option<Self>;
    }

    impl KeyAsString for usize {
        fn to_key(&self) -> String {
            self.to_string()
        }
        fn from_key(key: &str) -> Option<Self> {
            key.parse().ok()
        }
    }

    impl KeyAsString for IrLabelId {
        fn to_key(&self) -> String {
            self.0.to_string()
        }
        fn from_key(key: &str) -> Option<Self> {
            key.parse().ok().map(IrLabelId)
        }
    }

    /// Serialize `map` with each key rendered by [`KeyAsString::to_key`].
    pub fn serialize<K, V, S>(map: &BTreeMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        K: KeyAsString,
        V: Serialize,
        S: Serializer,
    {
        let mut out = serializer.serialize_map(Some(map.len()))?;
        for (key, value) in map {
            out.serialize_entry(&key.to_key(), value)?;
        }
        out.end()
    }

    /// Deserialize a map whose keys were rendered by [`KeyAsString::to_key`].
    pub fn deserialize<'de, K, V, D>(deserializer: D) -> Result<BTreeMap<K, V>, D::Error>
    where
        K: KeyAsString,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let raw = BTreeMap::<String, V>::deserialize(deserializer)?;
        raw.into_iter()
            .map(|(key, value)| {
                K::from_key(&key)
                    .map(|parsed| (parsed, value))
                    .ok_or_else(|| D::Error::custom(format!("invalid map key: {key}")))
            })
            .collect()
    }
}

/// Git-graph-specific metadata that extends the generic IR.
///
/// Branch membership also reaches the renderer as a `git-branch-N` CSS class, but that index is
/// taken modulo the eight-colour palette, so it cannot be used to place commits: two branches nine
/// apart would land in the same lane. This carries the unwrapped lane index that layout needs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrGitGraphMeta {
    /// Branch names in first-seen order; a name's position is its lane index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub branches: Vec<String>,
    /// Lane index per commit node, keyed by the node's index in [`MermaidDiagramIr::nodes`].
    /// Commits absent from the map belong to lane 0.
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "string_keyed_map"
    )]
    pub commit_lanes: BTreeMap<usize, usize>,
}

impl IrGitGraphMeta {
    /// Lane index for the commit stored at `node_index`.
    #[must_use]
    pub fn lane_of(&self, node_index: usize) -> usize {
        self.commit_lanes.get(&node_index).copied().unwrap_or(0)
    }
}

/// The display name mermaid gives a requirement's type (bd-…req).
///
/// ⚠️ THE KEYWORD IS NOT THE LABEL. mermaid keeps a `RequirementType` table mapping each authored
/// keyword to a spaced, title-cased string, and draws THAT:
///
/// ```text
///   requirement            -> Requirement
///   functionalRequirement  -> Functional Requirement
///   interfaceRequirement   -> Interface Requirement
///   performanceRequirement -> Performance Requirement
///   physicalRequirement    -> Physical Requirement
///   designConstraint       -> Design Constraint
/// ```
///
/// Transcribed from the pinned 11.15.0 bundle's own `this.RequirementType = {…}`, and confirmed
/// against its db: `functionalRequirement LoginReq { … }` stores `type: "Functional Requirement"`.
/// We drew the raw keyword, so a reader saw `functionalRequirement` where mermaid shows
/// `Functional Requirement`.
///
/// An unrecognised keyword is returned unchanged rather than mangled — a future mermaid type this
/// table has not learned yet should still display what the author wrote.
#[must_use]
pub fn requirement_type_display(raw: &str) -> &str {
    match raw.trim() {
        "requirement" => "Requirement",
        "functionalRequirement" => "Functional Requirement",
        "interfaceRequirement" => "Interface Requirement",
        "performanceRequirement" => "Performance Requirement",
        "physicalRequirement" => "Physical Requirement",
        "designConstraint" => "Design Constraint",
        // ⚠️ NOT A REQUIREMENT TYPE, AND DELIBERATELY IN THIS TABLE. An `element` block is the other
        // kind of node a requirement diagram declares, and mermaid does not run it through the table
        // above at all — it draws a hardcoded literal, capitalised:
        //
        // ```text
        //   u ? $u(m, `&lt;&lt;${n.type}&gt;&gt;`, …)      // a requirement: its display name
        //     : $u(m, "&lt;&lt;Element&gt;&gt;", …)         // an element: this exact string
        // ```
        //
        // We echoed the authored keyword and drew `<<element>>`. Routing it here keeps ONE place
        // that answers "what goes inside the angles", which is what stopped the requirement half
        // drifting; a second branch in the renderer would be a place for the two to disagree.
        "element" => "Element",
        other => other,
    }
}

/// The display name mermaid draws for a requirement's `risk:` keyword.
///
/// ```text
///   high -> High      medium -> Medium      low -> Low
/// ```
///
/// ⚠️ A TABLE, NOT A CAPITALISATION. We echoed the author's keyword, so `risk: high` drew
/// `Risk: high` where mermaid draws `Risk: High`. The obvious repair — upper-case the first letter —
/// is WRONG, and one measurement says so: `risk: HIGH` draws `Risk: High` upstream, and `risk: hIgH`
/// does too, which a first-letter transform renders `HIGH` and `HIgH`. mermaid parses the keyword
/// into an enum and prints the enum's own name, so the author's casing is discarded entirely. Both
/// measured in Chromium 151 against the pinned 11.15.0 bundle.
///
/// Matching is case-insensitive for that reason. An unrecognised keyword is returned unchanged:
/// mermaid's grammar rejects one outright (`risk: bogus` is a parse error there), and this parser's
/// contract is best-effort recovery, so the author's own text is a better answer than an invented
/// one. That divergence is deliberate and is pinned in the conformance test.
#[must_use]
pub fn requirement_risk_display(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "high" => "High",
        "medium" => "Medium",
        "low" => "Low",
        _ => trimmed,
    }
}

/// The display name mermaid draws for a requirement's `verifymethod:` keyword.
///
/// ```text
///   analysis -> Analysis    inspection -> Inspection
///   test     -> Test        demonstration -> Demonstration
/// ```
///
/// Same shape and same reasoning as [`requirement_risk_display`]: a table keyed case-insensitively,
/// because `verifymethod: TEST` draws `Verification: Test` upstream and a first-letter transform
/// would leave `TEST`. Unrecognised keywords pass through unchanged.
#[must_use]
pub fn requirement_verify_method_display(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "analysis" => "Analysis",
        "inspection" => "Inspection",
        "test" => "Test",
        "demonstration" => "Demonstration",
        _ => trimmed,
    }
}

/// Requirement-diagram-specific metadata for a node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrRequirementNodeMeta {
    /// The requirement category (e.g., "requirement", "functionalRequirement").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement_type: Option<String>,
    /// Unique identifier from the `id:` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req_id: Option<String>,
    /// Human-readable text from the `text:` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Risk level from the `risk:` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<String>,
    /// Verification method from the `verifymethod:` field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_method: Option<String>,
    /// An ELEMENT's `type:` field — `element E { type: simulation }` (bd-qdmn).
    ///
    /// Distinct from [`Self::requirement_type`], which is the KEYWORD a requirement was declared
    /// with (`requirement`, `functionalRequirement`, …). This is a value the author writes inside an
    /// `element` block, and until bd-qdmn there was no field for it, so the parser dropped it and no
    /// renderer could draw it — all three "agreed" by showing nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_type: Option<String>,
    /// An ELEMENT's `docRef:` field — a pointer to the document the element stands for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doc_ref: Option<String>,
}

/// The semantic role of a measured requirement-card row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequirementCardRowKind {
    Stereotype,
    Name,
    Id,
    Text,
    Risk,
    Verification,
    ElementType,
    DocRef,
}

/// One complete row, with its center measured from the card's top edge.
#[derive(Debug, Clone, PartialEq)]
pub struct RequirementCardRow {
    pub text: String,
    pub center_y: f32,
    pub font_size: f32,
    pub kind: RequirementCardRowKind,
}

/// The same requirement content and geometry for layout and every graphical backend.
///
/// Long requirements grow vertically, preserving every field and authored space. Rendering
/// never decides which rows fit: the complete stack determines the node's size first.
#[derive(Debug, Clone, PartialEq)]
pub struct RequirementCardLayout {
    pub rows: Vec<RequirementCardRow>,
    pub width: f32,
    pub height: f32,
    pub padding: f32,
    pub header_height: f32,
}

impl RequirementCardLayout {
    #[must_use]
    pub fn new(
        meta: &IrRequirementNodeMeta,
        name: &str,
        metrics: &FontMetrics,
        width: Option<f32>,
        declared_font_size: Option<&str>,
    ) -> Self {
        let declared_font_size = declared_font_size.and_then(|raw| {
            raw.trim()
                .trim_end_matches("px")
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|size| size.is_finite() && *size > 0.0 && *size <= 512.0)
        });
        let font_size = declared_font_size.unwrap_or(metrics.font_size());
        let body_font = declared_font_size.unwrap_or((font_size * 0.85).max(8.0));
        let padding = font_size;
        let mut sections = Vec::with_capacity(8);
        if let Some(kind) = meta.requirement_type.as_deref() {
            sections.push((
                format!("<<{}>>", requirement_type_display(kind)),
                body_font,
                RequirementCardRowKind::Stereotype,
            ));
        }
        sections.push((name.to_owned(), font_size, RequirementCardRowKind::Name));
        for (prefix, value, kind) in [
            ("ID: ", meta.req_id.as_deref(), RequirementCardRowKind::Id),
            ("Text: ", meta.text.as_deref(), RequirementCardRowKind::Text),
            (
                "Risk: ",
                meta.risk.as_deref().map(requirement_risk_display),
                RequirementCardRowKind::Risk,
            ),
            (
                "Verification: ",
                meta.verify_method
                    .as_deref()
                    .map(requirement_verify_method_display),
                RequirementCardRowKind::Verification,
            ),
            (
                "Type: ",
                meta.element_type.as_deref(),
                RequirementCardRowKind::ElementType,
            ),
            (
                "Doc Ref: ",
                meta.doc_ref.as_deref(),
                RequirementCardRowKind::DocRef,
            ),
        ] {
            if let Some(value) = value {
                sections.push((format!("{prefix}{value}"), body_font, kind));
            }
        }
        let natural_width = sections
            .iter()
            .map(|(text, size, _)| {
                metrics.estimate_preserved_width(text, *size, metrics.avg_char_width()) * 1.12
                    + 2.0 * padding
            })
            .fold(font_size * 12.0, f32::max)
            .min(font_size * 25.0);
        let width = width
            .filter(|width| width.is_finite() && *width > 2.0 * padding)
            .unwrap_or(natural_width);
        // The allowance also leaves room for the emphasized heading in actual system fonts.
        let available = ((width - 2.0 * padding) / 1.12).max(font_size);
        let mut rows = Vec::new();
        let mut cursor = padding;
        let mut header_height = padding;
        for (text, size, kind) in sections {
            let row_metrics = FontMetrics::new(FontMetricsConfig {
                font_size: size,
                ..metrics.config().clone()
            });
            let pitch = size * metrics.config().line_height.max(1.3);
            for text in row_metrics.wrap_preserved_to_width(&text, available) {
                rows.push(RequirementCardRow {
                    text,
                    center_y: cursor + pitch * 0.5,
                    font_size: size,
                    kind,
                });
                cursor += pitch;
            }
            if kind == RequirementCardRowKind::Name {
                header_height = cursor + padding * 0.5;
                cursor += padding;
            }
        }
        Self {
            rows,
            width,
            height: cursor + padding,
            padding,
            header_height,
        }
    }

    /// Fit a previously measured box by tightening row spacing, never shrinking fonts or
    /// omitting content. This keeps a compact layout readable when the renderer's default
    /// line-height differs. A box too small for the minimum readable pitch is left unchanged.
    #[must_use]
    pub fn fit_to_height(mut self, height: f32) -> Self {
        if !height.is_finite() || height >= self.height {
            return self;
        }
        let Some(header_end) = self
            .rows
            .iter()
            .rposition(|row| row.kind == RequirementCardRowKind::Name)
        else {
            return self;
        };
        let total_font_size: f32 = self.rows.iter().map(|row| row.font_size).sum();
        let pitch = (height - 3.0 * self.padding) / total_font_size;
        if !pitch.is_finite() || pitch < 1.3 - 0.0001 {
            return self;
        }
        let mut cursor = self.padding;
        for (index, row) in self.rows.iter_mut().enumerate() {
            let line_height = row.font_size * pitch.max(1.3);
            row.center_y = cursor + line_height * 0.5;
            cursor += line_height;
            if index == header_end {
                self.header_height = cursor + self.padding * 0.5;
                cursor += self.padding;
            }
        }
        self.height = cursor + self.padding;
        self
    }
}

/// Requirement risk is a semantic fill fallback; author styles take precedence.
#[must_use]
pub fn requirement_risk_fill(meta: &IrRequirementNodeMeta) -> Option<&'static str> {
    match meta.risk.as_deref()?.trim().to_ascii_lowercase().as_str() {
        "high" => Some("#fca5a5"),
        "medium" => Some("#fde68a"),
        "low" => Some("#bbf7d0"),
        _ => None,
    }
}

/// A data point in a quadrant chart with normalized [0, 1] coordinates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IrQuadrantPoint {
    pub label: String,
    pub x: f32,
    pub y: f32,
    /// Per-point styling: `A: [0.3, 0.6] radius: 12, color: #f30, stroke-color: #000,
    /// stroke-width: 2px`, or the same keys from a `classDef` the point names with `:::class`.
    /// `None` keeps the theme's appearance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<IrQuadrantPointStyle>,
}

/// The four styling keys a quadrant point accepts upstream. The point's own clause wins over its
/// class, key by key, as upstream merges them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrQuadrantPointStyle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stroke_width: Option<f32>,
}

/// Quadrant-chart-specific metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct IrQuadrantMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_axis_left: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x_axis_right: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_axis_bottom: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y_axis_top: Option<String>,
    /// Labels for the four quadrants: [Q1 top-right, Q2 top-left, Q3 bottom-left, Q4 bottom-right].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quadrant_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub points: Vec<IrQuadrantPoint>,
}

// ── State diagram note ────────────────────────────────────────────────

/// A note attached to a node by name.
///
/// Named for the state diagrams it was introduced for, but since bd-1fw3 it is the note channel
/// for CLASS diagrams too: `note for Duck "can swim"` lands here with `position` fixed to
/// `"right"`, which is where mermaid puts a class note. One channel rather than a parallel
/// `IrClassNote` because layout and the renderer would otherwise need a second copy of placement
/// and drawing code that is identical in every respect except the field it reads.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrStateNote {
    /// Target state or class name the note is attached to.
    pub target: String,
    /// Position relative to the target: `"right"` or `"left"`.
    pub position: String,
    /// Note text content (may be multi-line).
    pub text: String,
    pub span: Span,
}

// ── packet-beta bit ranges ─────────────────────────────────────────────

/// One `start-end: "Label"` field of a `packet-beta` diagram, linked back to the node it interned.
///
/// The bit range is the diagram's coordinate system, not decoration: a field's width IS its bit
/// count and its horizontal position IS its start bit. Carrying the range in the IR is what lets
/// layout derive geometry from it; before this existed the range survived only as a
/// `packet-bits-N` CSS class and a `[start-end]` suffix glued onto the label, so layout sized the
/// box from the label text and a 4-bit field could render wider than a 6-bit one (bd-51tz).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrPacketField {
    /// The node this field interned, so layout never has to re-derive the association by index.
    pub node: IrNodeId,
    /// First bit of the range, inclusive.
    pub start_bit: u32,
    /// Last bit of the range, inclusive. Equals `start_bit` for a single-bit field.
    pub end_bit: u32,
}

impl IrPacketField {
    /// Number of bits the field spans. Always at least 1 — the parser rejects reversed ranges.
    #[must_use]
    pub const fn bit_count(&self) -> u32 {
        self.end_bit.saturating_sub(self.start_bit) + 1
    }
}

/// `packet-beta`-specific metadata that extends the generic IR.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrPacketMeta {
    /// Declared fields in source order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<IrPacketField>,
}

/// A Kanban column's work-in-progress limit. Zero is meaningful and distinct from an
/// unlimited column; a limit must not be encoded as a grid span.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrKanbanColumn {
    pub cluster: IrClusterId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wip_limit: Option<usize>,
}

/// Authored card details, separate from CSS classes so punctuation, Unicode, and casing
/// survive parsing and can be measured and drawn by every renderer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrKanbanCard {
    pub node: IrNodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
}

/// Kanban columns and cards in declaration order, linked to the shared graph identities.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct IrKanbanMeta {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<IrKanbanColumn>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<IrKanbanCard>,
}

/// The semantic role of a complete, measured Kanban card row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KanbanCardRowKind {
    Title,
    Assigned,
    Priority,
    Ticket,
    Tag,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KanbanCardRow {
    pub text: String,
    pub center_y: f32,
    pub font_size: f32,
    pub kind: KanbanCardRowKind,
}

/// Complete card content shared by measurement and every renderer. Long metadata wraps
/// without losing authored spaces, Unicode, or fields; it grows the card vertically.
#[derive(Debug, Clone, PartialEq)]
pub struct KanbanCardLayout {
    pub rows: Vec<KanbanCardRow>,
    pub width: f32,
    pub height: f32,
    pub padding: f32,
}

impl KanbanCardLayout {
    #[must_use]
    pub fn new(
        meta: Option<&IrKanbanCard>,
        name: &str,
        metrics: &FontMetrics,
        width: Option<f32>,
        declared_font_size: Option<&str>,
    ) -> Self {
        let declared_font_size = declared_font_size.and_then(|raw| {
            raw.trim()
                .trim_end_matches("px")
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|size| size.is_finite() && *size > 0.0 && *size <= 512.0)
        });
        let font_size = declared_font_size.unwrap_or(metrics.font_size());
        let detail_size = declared_font_size.unwrap_or((font_size * 0.85).max(8.0));
        let padding = font_size;
        let mut sections = vec![(name.to_owned(), font_size, KanbanCardRowKind::Title)];
        if let Some(meta) = meta {
            for (prefix, value, kind) in [
                (
                    "Assigned: ",
                    meta.assigned.as_deref(),
                    KanbanCardRowKind::Assigned,
                ),
                (
                    "Priority: ",
                    meta.priority.as_deref(),
                    KanbanCardRowKind::Priority,
                ),
                (
                    "Ticket: ",
                    meta.ticket.as_deref(),
                    KanbanCardRowKind::Ticket,
                ),
            ] {
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    sections.push((format!("{prefix}{value}"), detail_size, kind));
                }
            }
            for tag in &meta.tags {
                if !tag.is_empty() {
                    sections.push((format!("Tag: {tag}"), detail_size, KanbanCardRowKind::Tag));
                }
            }
        }
        let natural_width = sections
            .iter()
            .map(|(text, size, _)| {
                metrics.estimate_preserved_width(text, *size, metrics.avg_char_width()) * 1.12
                    + 2.0 * padding
            })
            .fold((font_size * 10.0).max(144.0), f32::max)
            .min((font_size * 24.0).max(144.0));
        let width = width
            .filter(|width| width.is_finite() && *width > 2.0 * padding)
            .unwrap_or(natural_width);
        let available = ((width - 2.0 * padding) / 1.12).max(font_size);
        let mut rows = Vec::new();
        let mut cursor = padding;
        let mut in_details = false;
        for (text, size, kind) in sections {
            if kind != KanbanCardRowKind::Title && !in_details {
                cursor += padding * 0.5;
                in_details = true;
            }
            let row_metrics = FontMetrics::new(FontMetricsConfig {
                font_size: size,
                ..metrics.config().clone()
            });
            // A common pitch prevents differing surface defaults from overflowing a measured
            // card. Authored font sizes still apply to every row in the style cascade.
            let pitch = size * 1.4;
            for text in row_metrics.wrap_preserved_to_width(&text, available) {
                rows.push(KanbanCardRow {
                    text,
                    center_y: cursor + pitch * 0.5,
                    font_size: size,
                    kind,
                });
                cursor += pitch;
            }
        }
        Self {
            rows,
            width,
            height: (cursor + padding).max(42.0),
            padding,
        }
    }
}

/// Occupancy of a rendered Kanban lane. An explicit zero limit is still a limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KanbanColumnStatus {
    pub card_count: usize,
    pub wip_limit: Option<usize>,
}

impl KanbanColumnStatus {
    #[must_use]
    pub fn is_over_limit(self) -> bool {
        self.wip_limit.is_some_and(|limit| self.card_count > limit)
    }

    #[must_use]
    pub fn label(self) -> String {
        self.wip_limit.map_or_else(
            || {
                format!(
                    "{} card{}",
                    self.card_count,
                    if self.card_count == 1 { "" } else { "s" },
                )
            },
            |limit| {
                format!(
                    "WIP: {} / {limit}{}",
                    self.card_count,
                    if self.is_over_limit() {
                        " (over limit)"
                    } else {
                        ""
                    },
                )
            },
        )
    }
}

/// Priority supplies a semantic fill only when an author has not supplied one.
#[must_use]
pub fn kanban_priority_fill(ir: &MermaidDiagramIr, node_index: usize) -> Option<&'static str> {
    if ir.diagram_type != DiagramType::Kanban {
        return None;
    }
    let priority = ir
        .kanban_card(node_index)
        .and_then(|card| card.priority.as_deref());
    if let Some(priority) = priority {
        return match priority.trim().to_ascii_lowercase().as_str() {
            "high" | "critical" => Some("#fca5a5"),
            "medium" => Some("#fde68a"),
            "low" => Some("#bbf7d0"),
            _ => None,
        };
    }
    ir.nodes
        .get(node_index)?
        .classes
        .iter()
        .find_map(|class| match class.as_str() {
            "kanban-priority-high" | "kanban-priority-critical" => Some("#fca5a5"),
            "kanban-priority-medium" => Some("#fde68a"),
            "kanban-priority-low" => Some("#bbf7d0"),
            _ => None,
        })
}

// ── Main IR container ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct MermaidDiagramIr {
    pub diagram_type: DiagramType,
    pub direction: GraphDirection,
    pub nodes: Vec<IrNode>,
    pub edges: Vec<IrEdge>,
    pub ports: Vec<IrPort>,
    pub clusters: Vec<IrCluster>,
    pub graph: MermaidGraphIr,
    pub labels: Vec<IrLabel>,
    #[serde(
        default,
        skip_serializing_if = "BTreeMap::is_empty",
        with = "string_keyed_map"
    )]
    pub label_markup: BTreeMap<IrLabelId, Vec<IrLabelSegment>>,
    pub constraints: Vec<IrConstraint>,
    /// Style references from `classDef`, `style`, and `linkStyle` directives.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_refs: Vec<IrStyleRef>,
    /// Parsed `classDef` definitions (structured key-value properties).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub style_defs: Vec<IrStyleDef>,
    pub meta: MermaidDiagramMeta,
    /// Raw presentation-deck directives, resolved after parsing so deck edits do not change graph IR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deck: Option<Box<IrDeck>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence_meta: Option<IrSequenceMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gantt_meta: Option<IrGanttMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xy_chart_meta: Option<IrXyChartMeta>,
    /// The `treemap` tree, when this is a treemap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub treemap_meta: Option<IrTreemapMeta>,
    /// The `radar-beta` wheel, when this is a radar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radar_meta: Option<IrRadarMeta>,
    /// The `venn-beta` sets and regions, when this is a Venn diagram.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venn_meta: Option<IrVennMeta>,
    /// The `wardley-beta` map placements, when this is a Wardley map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wardley_meta: Option<Box<IrWardleyMeta>>,
    /// The `eventmodeling` lanes and timeframe order, when this is an event model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_model_meta: Option<IrEventModelMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pie_meta: Option<IrPieMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quadrant_meta: Option<IrQuadrantMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packet_meta: Option<IrPacketMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kanban_meta: Option<IrKanbanMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_graph_meta: Option<IrGitGraphMeta>,
    /// Notes attached to state diagram nodes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state_notes: Vec<IrStateNote>,
    pub diagnostics: Vec<Diagnostic>,
}

impl MermaidDiagramIr {
    /// Resolve the exact graph-caption text without changing the author's IR label.
    ///
    /// Technology is normalized by the parser along with ordinary labels. Brackets and C4
    /// dynamic numbering belong to presentation and are applied once here. A technology-only
    /// relationship still has a caption even when the author left its primary label empty.
    #[must_use]
    pub fn graph_edge_caption(&self, edge_index: usize) -> Option<GraphEdgeCaption<'_>> {
        let edge = self.edges.get(edge_index)?;
        let label = edge.label.and_then(|id| self.labels.get(id.0));
        let technology = edge
            .extras
            .as_deref()
            .and_then(|extras| extras.technology.as_deref())
            .filter(|technology| !technology.trim().is_empty())
            .map(|technology| format!("[{technology}]"));
        if label.is_none() && technology.is_none() {
            return None;
        }
        let text = label.map_or("", |label| label.text.as_str());
        let label = if self.diagram_type == DiagramType::C4Dynamic {
            Cow::Owned(format!("{}: {text}", edge_index + 1))
        } else {
            Cow::Borrowed(text)
        };
        Some(GraphEdgeCaption { label, technology })
    }

    /// The declared title if this diagram's family draws it, in the spelling the author used.
    ///
    /// ⚠️ ONE TABLE FOR EVERY BACKEND, BECAUSE THERE WERE THREE COPIES OF THIS RULE AND ALL THREE
    /// WERE WRONG THE SAME WAY. `fm-render-svg`, `fm-render-canvas` and `fm-render-term` each
    /// answered "draw it whenever `meta.title` is set", so every surface put a title on families
    /// mermaid leaves bare. Fixing one and leaving the others is the inert-guard shape this repo has
    /// been bitten by before, so the decision lives here and the backends call it.
    ///
    /// ⚠️ IT IS A (FAMILY, SPELLING) QUESTION, NOT A FAMILY ONE. mermaid 11.15.0 draws the
    /// `---\ntitle: …\n---` block and a `title …` statement for DIFFERENT, nearly complementary sets
    /// of families. Measured for both forms in Chromium 151 against the pinned bundle:
    ///
    /// ```text
    ///                       title STATEMENT   front-matter title:
    ///   flowchart class gitgraph requirement        no                yes
    ///   block kanban timeline C4 (all variants)     yes               NO
    ///   sequence state er packet treemap radar
    ///     journey gantt pie xychart quadrant        yes               yes
    ///   mindmap architecture sankey info             —                no
    /// ```
    ///
    /// A backend that renders a family's title inside its own chart furniture (a pie's caption, an
    /// xychart's header) must still suppress this one itself, or the text is drawn twice — that part
    /// is genuinely backend-specific and stays with the backend.
    #[must_use]
    pub fn declared_title_if_drawn(&self) -> Option<&str> {
        let from_front_matter = self.meta.title_from_front_matter;
        let family_draws_title = match self.meta.diagram_type {
            DiagramType::Sequence
            | DiagramType::State
            | DiagramType::Er
            | DiagramType::PacketBeta
            | DiagramType::Treemap
            | DiagramType::Radar
            // `title …` is drawn above the circles upstream (`venn-title`).
            | DiagramType::Venn
            // Upstream draws it centred in the top padding (`wardley-title`).
            | DiagramType::Wardley
            | DiagramType::Journey
            | DiagramType::Gantt
            | DiagramType::XyChart
            | DiagramType::Pie
            | DiagramType::QuadrantChart => true,
            DiagramType::Flowchart
            | DiagramType::Class
            | DiagramType::GitGraph
            | DiagramType::Requirement => from_front_matter,
            DiagramType::BlockBeta
            | DiagramType::Kanban
            | DiagramType::Timeline
            | DiagramType::C4Context
            | DiagramType::C4Container
            | DiagramType::C4Component
            | DiagramType::C4Dynamic
            | DiagramType::C4Deployment => !from_front_matter,
            DiagramType::Mindmap
            | DiagramType::ArchitectureBeta
            | DiagramType::Sankey
            | DiagramType::Info
            // The effect line IS the title upstream (`setDiagramTitle(root)`), drawn once inside the
            // fish head; a second banner would repeat it.
            | DiagramType::Ishikawa
            // The grammar accepts `title …` and the renderer never draws it.
            | DiagramType::TreeView
            // Likewise: `eventmodeling`'s renderer draws swimlanes, boxes and arrows only.
            | DiagramType::EventModeling => false,
            // Not a mermaid family — our own fallback when detection failed. An author who wrote a
            // title still gets it, the same best-effort contract the rest of this path keeps.
            DiagramType::Unknown => true,
        };
        family_draws_title
            .then_some(self.meta.title.as_deref())
            .flatten()
    }

    #[must_use]
    pub fn empty(diagram_type: DiagramType) -> Self {
        Self {
            diagram_type,
            direction: GraphDirection::TB,
            nodes: Vec::new(),
            edges: Vec::new(),
            ports: Vec::new(),
            clusters: Vec::new(),
            graph: MermaidGraphIr::default(),
            labels: Vec::new(),
            label_markup: BTreeMap::new(),
            constraints: Vec::new(),
            style_refs: Vec::new(),
            style_defs: Vec::new(),
            meta: MermaidDiagramMeta {
                diagram_type,
                direction: GraphDirection::TB,
                support_level: diagram_type.support_level(),
                parse_mode: MermaidParseMode::Compat,
                block_beta_columns: None,
                block_beta_group_columns: Vec::new(),
                node_spacing: None,
                rank_spacing: None,
                edge_routing: None,
                init: MermaidInitParse::default(),
                theme_overrides: MermaidThemeOverrides::default(),
                c4_show_legend: false,
                guard: MermaidGuardReport::default(),
                title: None,
                title_from_front_matter: false,
                acc_title: None,
                acc_descr: None,
            },
            deck: None,
            sequence_meta: None,
            gantt_meta: None,
            xy_chart_meta: None,
            treemap_meta: None,
            radar_meta: None,
            venn_meta: None,
            wardley_meta: None,
            event_model_meta: None,
            pie_meta: None,
            quadrant_meta: None,
            packet_meta: None,
            kanban_meta: None,
            git_graph_meta: None,
            state_notes: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    /// Pre-size internal vectors for the estimated graph cardinalities.
    ///
    /// Call this after constructing an empty IR if you know the approximate
    /// number of nodes, edges, and labels. Avoids repeated `Vec` reallocation
    /// during incremental graph construction.
    pub fn reserve_capacity(&mut self, nodes: usize, edges: usize, labels: usize) {
        self.nodes.reserve(nodes);
        self.edges.reserve(edges);
        self.labels.reserve(labels);
        self.graph.nodes.reserve(nodes);
        self.graph.edges.reserve(edges);
    }

    /// Add a diagnostic to this IR.
    pub fn add_diagnostic(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.push(diagnostic);
    }

    /// Add multiple diagnostics.
    pub fn add_diagnostics(&mut self, diagnostics: impl IntoIterator<Item = Diagnostic>) {
        self.diagnostics.extend(diagnostics);
    }

    /// Check if there are any error-level diagnostics.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_error)
    }

    /// Check if there are any warning-level diagnostics.
    #[must_use]
    pub fn has_warnings(&self) -> bool {
        self.diagnostics.iter().any(Diagnostic::is_warning)
    }

    /// Count diagnostics by severity.
    #[must_use]
    pub fn diagnostic_counts(&self) -> DiagnosticCounts {
        let mut counts = DiagnosticCounts::default();
        for diag in &self.diagnostics {
            match diag.severity {
                DiagnosticSeverity::Hint => counts.hints += 1,
                DiagnosticSeverity::Info => counts.infos += 1,
                DiagnosticSeverity::Warning => counts.warnings += 1,
                DiagnosticSeverity::Error => counts.errors += 1,
            }
        }
        counts
    }

    /// Get diagnostics filtered by severity.
    #[must_use]
    pub fn diagnostics_by_severity(&self, severity: DiagnosticSeverity) -> Vec<&Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == severity)
            .collect()
    }

    /// Get diagnostics filtered by category.
    #[must_use]
    pub fn diagnostics_by_category(&self, category: DiagnosticCategory) -> Vec<&Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.category == category)
            .collect()
    }

    /// Find a node by ID, returning its index.
    #[must_use]
    pub fn find_node_index(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|n| n.id == id)
    }

    /// Find a node by ID.
    #[must_use]
    pub fn find_node(&self, id: &str) -> Option<&IrNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    #[must_use]
    pub fn node(&self, node_id: IrNodeId) -> Option<&IrNode> {
        self.nodes.get(node_id.0)
    }

    /// Typed metadata for this card occurrence, independent of authored display text.
    #[must_use]
    pub fn kanban_card(&self, node_index: usize) -> Option<&IrKanbanCard> {
        if self.diagram_type != DiagramType::Kanban {
            return None;
        }
        let cards = &self.kanban_meta.as_ref()?.cards;
        cards
            .get(node_index)
            .filter(|card| card.node.0 == node_index)
            .or_else(|| cards.iter().find(|card| card.node.0 == node_index))
    }

    /// Count cards using the layout's first-owning-lane rule. Invalid or repeated member
    /// references cannot inflate WIP, and a card claimed by two lanes is counted only once.
    #[must_use]
    pub fn kanban_column_status(&self, cluster_index: usize) -> Option<KanbanColumnStatus> {
        if self.diagram_type != DiagramType::Kanban {
            return None;
        }
        let cluster = self.clusters.get(cluster_index)?;
        let earlier_members: std::collections::BTreeSet<_> = self.clusters[..cluster_index]
            .iter()
            .flat_map(|cluster| cluster.members.iter().map(|member| member.0))
            .collect();
        let members: std::collections::BTreeSet<_> = cluster
            .members
            .iter()
            .map(|member| member.0)
            .filter(|index| *index < self.nodes.len() && !earlier_members.contains(index))
            .collect();
        let wip_limit = self.kanban_meta.as_ref().and_then(|meta| {
            meta.columns
                .iter()
                .find(|column| column.cluster.0 == cluster_index)
                .and_then(|column| column.wip_limit)
        });
        Some(KanbanColumnStatus {
            card_count: members.len(),
            wip_limit,
        })
    }

    /// The text a node actually DRAWS: its explicit label, else its id, else nothing (bd-3cj8v).
    ///
    /// ⚠️ ONE RULE, THREE CALLERS. fm-layout sizes the node box from this and fm-render-svg draws
    /// from it at two sites; when they disagree the box is measured for one string and painted with
    /// another. They previously each carried their own copy of the shape match below, and layout's
    /// copy dropped even an EXPLICIT label for a filled circle while the renderer's kept it — so a
    /// `commit type: REVERSE tag: "v1"` was sized empty and painted with text.
    ///
    /// ⚠️ THE SUPPRESSION IS ABOUT ORNAMENT NODES, NOT ABOUT SHAPES — and the shape alone cannot
    /// tell you which is which. See [`Self::is_textless_ornament_node`].
    #[must_use]
    pub fn node_display_text<'a>(&'a self, node: &'a IrNode) -> &'a str {
        if self.is_textless_ornament_node(node) {
            return "";
        }
        node.label
            .and_then(|label_id| self.labels.get(label_id.0))
            .map_or(node.id.as_str(), |label| label.text.as_str())
    }

    /// Resolve the authored font cascade for one node against a surface's base metrics.
    ///
    /// This is the single typography boundary shared by layout and every graphical renderer.
    /// Keeping it on the IR prevents a classDef or inline font edit from being measured with one
    /// face and painted with another.
    #[must_use]
    pub fn effective_node_font_metrics<'a>(
        &self,
        node_index: usize,
        base: &'a FontMetrics,
    ) -> Cow<'a, FontMetrics> {
        let style = self.resolved_node_style(node_index);
        base.with_style_overrides(
            style.get("font-size").map(String::as_str),
            style.get("font-family").map(String::as_str),
        )
        .map_or(Cow::Borrowed(base), Cow::Owned)
    }

    /// Measure the widest authored row for one IR label.
    #[must_use]
    pub fn label_multiline_width(&self, label_id: IrLabelId, metrics: &FontMetrics) -> Option<f32> {
        self.labels
            .get(label_id.0)
            .map(|label| metrics.estimate_multiline_width(&label.text))
    }

    /// Measure the complete authored height for one IR label.
    #[must_use]
    pub fn label_height(&self, label_id: IrLabelId, metrics: &FontMetrics) -> Option<f32> {
        self.labels
            .get(label_id.0)
            .map(|label| metrics.estimate_height(&label.text))
    }

    /// Wrap one IR label to a requested width without changing the stored source text.
    #[must_use]
    pub fn wrap_label_to_width(
        &self,
        label_id: IrLabelId,
        metrics: &FontMetrics,
        max_width: f32,
    ) -> Option<Vec<String>> {
        self.labels
            .get(label_id.0)
            .map(|label| metrics.wrap_to_width(&label.text, max_width))
    }

    /// Truncate one IR label to a requested width without changing the stored source text.
    #[must_use]
    pub fn truncate_label_to_width(
        &self,
        label_id: IrLabelId,
        metrics: &FontMetrics,
        max_width: f32,
    ) -> Option<String> {
        self.labels
            .get(label_id.0)
            .map(|label| metrics.truncate_to_width(&label.text, max_width))
    }

    /// Compose a readable paragraph before generic nodes are sized and routed.
    ///
    /// Flowchart, state and mindmap labels use an 18-em text column, so a sentence grows its card
    /// vertically instead of making the whole graph several screens wide. The caller supplies
    /// the effective node font metrics, including authored size and family overrides. Short
    /// labels remain borrowed; wrapped labels preserve every character, explicit line break,
    /// and joined glyph. Short prose balances its existing rows to avoid orphan words and
    /// unnecessarily wide cards. The authored IR text is never changed.
    ///
    /// Specialized cards and diagram families have their own measured text compositions.
    #[must_use]
    pub fn node_layout_text<'a>(&'a self, node: &'a IrNode, metrics: &FontMetrics) -> Cow<'a, str> {
        let text = self.node_display_text(node);
        if !matches!(
            self.diagram_type,
            DiagramType::Flowchart | DiagramType::State | DiagramType::Mindmap
        ) || node.class_meta.is_some()
            || node.c4_meta.is_some()
            || node.requirement_meta.is_some()
            || !node.members.is_empty()
        {
            return Cow::Borrowed(text);
        }

        let max_width = metrics.font_size() * 18.0;
        if metrics.estimate_preserved_width(text, metrics.font_size(), metrics.avg_char_width())
            <= max_width
        {
            Cow::Borrowed(text)
        } else {
            Cow::Owned(metrics.wrap_balanced_to_width(text, max_width).join("\n"))
        }
    }

    /// Whether `node` is a pure ornament — a glyph whose generated id must never be displayed.
    ///
    /// Two families draw these shapes as bare marks, and BOTH are confirmed against pinned
    /// mermaid 11.15.0 rather than assumed:
    ///
    /// - state `[*]` start/end and `<<fork>>`/`<<join>>` bars carry generated ids (`__state_start`)
    ///   that are internal plumbing;
    /// - a flowchart `junction` (`f-circ`) is a 7px dot — mermaid's handler opens with a literal
    ///   `t.label = ""`, discarding the text its own db reports for the node.
    ///
    /// ⚠️ GITGRAPH IS THE EXCEPTION, and keying this off the SHAPE alone is what hid that. gitGraph
    /// maps `type: REVERSE` to a filled circle and `type: HIGHLIGHT` to a double circle purely to
    /// style the dot, while mermaid still draws the commit label — its renderer is
    /// `.append("text").attr("class","commit-label").text(t.id)` for every commit type. Sharing the
    /// shapes made those commits inherit an ornament rule and emit an EMPTY `<text>`, so the id of
    /// every reverted and highlighted commit vanished from our output (bd-3cj8v).
    ///
    /// The diagram type is what separates a styled commit from a bare mark; the shape never could.
    #[must_use]
    pub fn is_textless_ornament_node(&self, node: &IrNode) -> bool {
        if self.diagram_type == DiagramType::GitGraph {
            return false;
        }
        // The sequence parser uses HorizontalBar as a routing fallback for a declared queue.
        // Its shared participant symbol has a caption; it is not a state fork/join ornament.
        if self.diagram_type == DiagramType::Sequence
            && node.shape == NodeShape::HorizontalBar
            && node
                .classes
                .iter()
                .any(|class| class == "sequence-participant-queue")
        {
            return false;
        }
        // Every unlabelled node of a Wardley map is a mark — a dot, ring, bar or edge endpoint —
        // whose generated id is plumbing; its text is a separate label node.
        if self.diagram_type == DiagramType::Wardley {
            return node.label.is_none();
        }
        match node.shape {
            NodeShape::FilledCircle | NodeShape::HorizontalBar => true,
            NodeShape::DoubleCircle => node.label.is_none(),
            // A state diagram's `<<choice>>`: mermaid draws a bare diamond, not the state's id.
            NodeShape::Diamond => self.diagram_type == DiagramType::State && node.label.is_none(),
            _ => false,
        }
    }

    #[must_use]
    pub fn graph_node(&self, node_id: IrNodeId) -> Option<&IrGraphNode> {
        self.graph.node(node_id)
    }

    #[must_use]
    pub fn graph_subgraph(&self, subgraph_id: IrSubgraphId) -> Option<&IrSubgraph> {
        self.graph.subgraph(subgraph_id)
    }

    #[must_use]
    pub fn resolve_endpoint_node(&self, endpoint: IrEndpoint) -> Option<IrNodeId> {
        endpoint.resolved_node_id(&self.ports)
    }

    #[must_use]
    pub fn graph_incident_edges(&self, node_id: IrNodeId) -> Vec<&IrGraphEdge> {
        self.graph
            .edges
            .iter()
            .filter(|edge| {
                self.resolve_endpoint_node(edge.from) == Some(node_id)
                    || self.resolve_endpoint_node(edge.to) == Some(node_id)
            })
            .collect()
    }

    #[must_use]
    pub fn graph_outgoing_edges(&self, node_id: IrNodeId) -> Vec<&IrGraphEdge> {
        self.graph
            .edges
            .iter()
            .filter(|edge| self.resolve_endpoint_node(edge.from) == Some(node_id))
            .collect()
    }

    #[must_use]
    pub fn graph_incoming_edges(&self, node_id: IrNodeId) -> Vec<&IrGraphEdge> {
        self.graph
            .edges
            .iter()
            .filter(|edge| self.resolve_endpoint_node(edge.to) == Some(node_id))
            .collect()
    }

    #[must_use]
    pub fn graph_neighbors(&self, node_id: IrNodeId) -> Vec<IrNodeId> {
        let mut neighbors = Vec::new();

        for edge in self.graph_incident_edges(node_id) {
            let Some(from) = self.resolve_endpoint_node(edge.from) else {
                continue;
            };
            let Some(to) = self.resolve_endpoint_node(edge.to) else {
                continue;
            };

            let candidate = if from == node_id { to } else { from };
            if !neighbors.contains(&candidate) {
                neighbors.push(candidate);
            }
        }

        neighbors
    }

    /// Resolve a node's author styles, from least to most specific: the `default` class,
    /// explicitly assigned classes, `style` directives, then the node's own inline properties.
    ///
    /// The implicit default applies to nodes, including nodes with named classes. It does not
    /// style edges or clusters. Raw class references are a fallback for callers that construct
    /// IR without running [`Self::populate_structured_styles`].
    #[must_use]
    pub fn resolved_node_style(&self, node_index: usize) -> BTreeMap<String, String> {
        let mut merged = self.declared_node_style(node_index);
        if let Some(inline) = self
            .nodes
            .get(node_index)
            .and_then(|node| node.inline_style.as_ref())
        {
            merged.extend(inline.properties.clone());
        }
        merged
    }

    // Excludes inline_style because populate_structured_styles stores its own derived result
    // there. Re-populating after a declaration changes must not reapply the previous result.
    fn declared_node_style(&self, node_index: usize) -> BTreeMap<String, String> {
        let mut merged = BTreeMap::new();
        let Some(node) = self.nodes.get(node_index) else {
            return merged;
        };

        let mut merge_class = |name: &str| {
            if let Some(def) = self.style_defs.iter().find(|def| def.name == name) {
                merged.extend(def.properties.clone());
            } else {
                for reference in &self.style_refs {
                    if let IrStyleTarget::Class(class_name) = &reference.target
                        && class_name == name
                    {
                        merged.extend(parse_style_string(&reference.style).properties);
                    }
                }
            }
        };
        // Mermaid 11.15.0 flowDb compiles ['default', 'node', ...vertex.classes]. The default
        // remains a base layer when a named class overrides only some of its properties.
        merge_class("default");
        for class_name in &node.classes {
            merge_class(class_name);
        }

        for reference in &self.style_refs {
            if let IrStyleTarget::Node(target) = reference.target
                && target == IrNodeId(node_index)
            {
                merged.extend(parse_style_string(&reference.style).properties);
            }
        }
        merged
    }

    /// Populate [`style_defs`](Self::style_defs) and per-node/edge
    /// [`inline_style`](IrNode::inline_style) fields from the raw
    /// [`style_refs`](Self::style_refs).
    ///
    /// Call this after parsing is complete.  It is idempotent — calling it
    /// twice produces the same result.
    pub fn populate_structured_styles(&mut self) {
        // 1. Build classDef definitions.
        let mut defs: BTreeMap<String, IrStyleDef> = BTreeMap::new();
        for sr in &self.style_refs {
            if let IrStyleTarget::Class(ref name) = sr.target {
                let parsed = parse_style_string(&sr.style);
                defs.entry(name.clone())
                    .and_modify(|existing| {
                        existing.properties.extend(parsed.properties.clone());
                    })
                    .or_insert_with(|| IrStyleDef {
                        name: name.clone(),
                        properties: parsed.properties,
                        span: sr.span,
                    });
            }
        }
        self.style_defs = defs.into_values().collect();

        // 2. Apply declarations in the same order used by renderers: default class, named
        // classes, then direct node styles. Do not merge the previous derived inline result.
        for node_idx in 0..self.nodes.len() {
            let merged = self.declared_node_style(node_idx);
            if !merged.is_empty() {
                self.nodes[node_idx].inline_style =
                    Some(Box::new(IrInlineStyle { properties: merged }));
            }
        }

        // 3. Apply per-edge styles (default → indexed → source inline), matching the renderers.
        // The parser also stores semantic paint here: replacing it makes a UML realization lose
        // its dashed line merely because the document supplies a default edge color.
        let mut default_link_style = BTreeMap::new();
        for sr in &self.style_refs {
            if sr.target == IrStyleTarget::LinkDefault {
                let parsed = parse_style_string(&sr.style);
                default_link_style.extend(parsed.properties);
            }
        }

        for (edge_idx, edge) in self.edges.iter_mut().enumerate() {
            let mut merged = default_link_style.clone();

            for sr in &self.style_refs {
                if let IrStyleTarget::Link(link_idx) = sr.target
                    && link_idx == edge_idx
                {
                    let parsed = parse_style_string(&sr.style);
                    merged.extend(parsed.properties);
                }
            }

            let has_provenance = edge
                .extras
                .as_deref()
                .is_some_and(|extras| extras.style_provenance.is_some());
            if merged.is_empty() && !has_provenance {
                continue;
            }

            let current = edge
                .inline_style
                .take()
                .map_or_else(BTreeMap::new, |style| style.properties);
            let previous = edge
                .extras
                .as_deref_mut()
                .and_then(|extras| extras.style_provenance.take());
            let source_inline = if let Some(mut previous) = previous {
                // Callers can edit the public inline map between populations. Keep changed/new
                // values as source overrides, but do not freeze unchanged inherited values.
                previous
                    .source_inline
                    .retain(|key, _| current.contains_key(key));
                for (key, value) in current {
                    let prior = previous
                        .source_inline
                        .get(&key)
                        .or_else(|| previous.inherited.get(&key));
                    if prior != Some(&value) {
                        previous.source_inline.insert(key, value);
                    }
                }
                previous.source_inline
            } else {
                current
            };

            merged.retain(|key, _| !source_inline.contains_key(key));
            if merged.is_empty() {
                // Nothing is inherited now, so the inline map alone records all its sources.
                edge.inline_style = (!source_inline.is_empty()).then(|| {
                    Box::new(IrInlineStyle {
                        properties: source_inline,
                    })
                });
                if edge
                    .extras
                    .as_deref()
                    .is_some_and(|extras| *extras == IrEdgeExtras::default())
                {
                    edge.extras = None;
                }
                continue;
            }

            let inherited = merged.clone();
            merged.extend(source_inline.clone());
            edge.extras_mut().style_provenance = Some(Box::new(IrEdgeStyleProvenance {
                source_inline,
                inherited,
            }));
            edge.inline_style = Some(Box::new(IrInlineStyle { properties: merged }));
        }
    }

    /// Lower the diagram's [`IrConstraint`] entries into a validated
    /// [`crate::constraints::ConstraintSet`] with automatic conflict detection.
    #[must_use]
    pub fn constraint_set(&self) -> crate::constraints::ConstraintSet {
        use crate::constraints::{
            AlignAxis, AlignConstraint, ConstraintStrength, LayoutConstraint, OrderConstraint,
            OrderRelation, PinConstraint, SpacingConstraint, SpacingDimension,
        };

        let mut set = crate::constraints::ConstraintSet::new();
        let horizontal_rank = matches!(self.direction, GraphDirection::TB | GraphDirection::BT);
        for constraint in &self.constraints {
            match constraint {
                IrConstraint::SameRank { node_ids, .. } => {
                    set.add(LayoutConstraint::Align(AlignConstraint {
                        nodes: node_ids.clone(),
                        axis: if horizontal_rank {
                            AlignAxis::Horizontal
                        } else {
                            AlignAxis::Vertical
                        },
                        strength: ConstraintStrength::Hard,
                    }));
                }
                IrConstraint::MinLength { min_len, .. } => {
                    set.add(LayoutConstraint::Spacing(SpacingConstraint {
                        dimension: SpacingDimension::Rank,
                        min_value: *min_len as f32,
                    }));
                }
                IrConstraint::Pin { node_id, x, y, .. } => {
                    set.add(LayoutConstraint::Pin(PinConstraint {
                        node: node_id.clone(),
                        x: *x as f32,
                        y: *y as f32,
                    }));
                }
                IrConstraint::OrderInRank { node_ids, .. } => {
                    let relation = if horizontal_rank {
                        OrderRelation::LeftOf
                    } else {
                        OrderRelation::Above
                    };
                    for pair in node_ids.windows(2) {
                        set.add(LayoutConstraint::Order(OrderConstraint {
                            subject: pair[0].clone(),
                            relation,
                            reference: pair[1].clone(),
                            min_gap: 1.0,
                            strength: ConstraintStrength::Hard,
                        }));
                    }
                }
                IrConstraint::NonOverlap { gap, .. } => {
                    set.add(LayoutConstraint::Spacing(SpacingConstraint {
                        dimension: SpacingDimension::Node,
                        min_value: *gap as f32,
                    }));
                }
            }
        }
        set
    }

    /// Build a compact Compressed Sparse Row ([`crate::succinct::CsrGraph`]) adjacency structure
    /// from the diagram's resolved node edges.
    #[must_use]
    pub fn csr_graph(&self, directed: bool) -> crate::succinct::CsrGraph {
        let edges: Vec<(usize, usize)> = self
            .edges
            .iter()
            .filter_map(|edge| {
                let from = self.resolve_endpoint_node(edge.from)?.0;
                let to = self.resolve_endpoint_node(edge.to)?.0;
                Some((from, to))
            })
            .collect();
        crate::succinct::CsrGraph::from_edges(self.nodes.len(), &edges, directed)
    }

    /// Compute forward reachability from `start` as a compact [`crate::succinct::BitVector`]
    /// with $O(1)$ `rank`/`select` support.
    #[must_use]
    pub fn reachability_bitvector(&self, start: IrNodeId) -> crate::succinct::BitVector {
        let csr = self.csr_graph(true);
        let mut bv = crate::succinct::BitVector::new(self.nodes.len());
        if start.0 >= self.nodes.len() {
            bv.build_rank();
            return bv;
        }
        let mut stack = vec![start.0];
        bv.set(start.0);
        while let Some(curr) = stack.pop() {
            for &next in csr.neighbors(curr) {
                let next_idx = next as usize;
                if next_idx < self.nodes.len() && !bv.get(next_idx) {
                    bv.set(next_idx);
                    stack.push(next_idx);
                }
            }
        }
        bv.build_rank();
        bv
    }

    /// Build a [`crate::quotient_filter::QuotientFilter`] over `(from, to, arrow)` edge keys and
    /// return `(filter, exact_duplicate_count)` (`bd-jh9zp`).
    #[inline]
    #[must_use]
    pub fn edge_quotient_filter(&self) -> (crate::quotient_filter::QuotientFilter, usize) {
        let mut filter =
            crate::quotient_filter::QuotientFilter::with_capacity(self.edges.len().max(1));
        if self.edges.is_empty() {
            return (filter, 0);
        }
        let mut exact_seen = FxHashSet::default();
        let mut duplicates = 0;
        for edge in &self.edges {
            let Some(from) = self.resolve_endpoint_node(edge.from) else {
                continue;
            };
            let Some(to) = self.resolve_endpoint_node(edge.to) else {
                continue;
            };
            let key = (from.0, to.0, edge.arrow);
            if filter.may_contain(&key) && !exact_seen.insert(key) {
                duplicates += 1;
            } else {
                filter.insert(&key);
                exact_seen.insert(key);
            }
        }
        (filter, duplicates)
    }

    /// Count duplicate parallel edges `(from, to, arrow)` using a [`crate::quotient_filter::QuotientFilter`]
    /// fast path backed by exact verification on probable hits.
    #[must_use]
    pub fn duplicate_edge_count(&self) -> usize {
        if self.edges.len() < 2 {
            return 0;
        }
        self.edge_quotient_filter().1
    }

    /// Return edge quotient filter telemetry `(duplicate_count, load_factor, false_positive_rate,
    /// quotient_bits, remainder_bits, table_size)` (`bd-jh9zp`).
    #[inline]
    #[must_use]
    pub fn edge_filter_metrics(&self) -> (usize, f64, f64, u32, u32, usize) {
        let (filter, duplicates) = self.edge_quotient_filter();
        (
            duplicates,
            filter.load_factor(),
            filter.false_positive_rate(),
            filter.quotient_bits(),
            filter.remainder_bits(),
            filter.table_size(),
        )
    }

    /// Build a string-keyed Adaptive Radix Tree ([`crate::art::StringArt`]) indexing all node IDs.
    #[must_use]
    pub fn node_prefix_index(&self) -> crate::art::StringArt<IrNodeId> {
        let mut index = crate::art::StringArt::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if !node.id.is_empty() {
                index.insert(&node.id, IrNodeId(idx));
            }
        }
        index
    }

    /// Exact node lookup by identifier using [`Self::node_prefix_index`] (`bd-jh9zp`).
    #[inline]
    #[must_use]
    pub fn lookup_node_by_id_art(&self, id: &str) -> Option<IrNodeId> {
        self.node_prefix_index().get(id).copied()
    }

    /// Return all `(node_id, IrNodeId)` pairs in lexicographical order using
    /// [`crate::art::StringArt::to_sorted_vec`] (`bd-jh9zp`).
    #[inline]
    #[must_use]
    pub fn sorted_node_ids_art(&self) -> Vec<(String, IrNodeId)> {
        self.node_prefix_index()
            .to_sorted_vec()
            .into_iter()
            .map(|(k, &v)| (k, v))
            .collect()
    }

    /// Return all [`IrNodeId`]s whose identifier starts with `prefix`, ordered by node index,
    /// using [`Self::node_prefix_index`].
    #[must_use]
    pub fn nodes_with_prefix(&self, prefix: &str) -> Vec<IrNodeId> {
        let index = self.node_prefix_index();
        let mut matches: Vec<IrNodeId> = index
            .prefix_search(prefix)
            .into_iter()
            .map(|(_, &node_id)| node_id)
            .collect();
        matches.sort_unstable_by_key(|id| id.0);
        matches.dedup();
        matches
    }

    /// Number of framed ancestors for each cluster, indexed by [`IrClusterId`].
    ///
    /// Renderers use this structural depth to distinguish nested surfaces without assigning
    /// arbitrary colors to identifiers. Unframed subgraphs do not add a visual layer. Missing
    /// hierarchy entries remain at depth zero; malformed parent cycles terminate at the same
    /// safe fallback. Iterative memoization visits each subgraph once, including deep nesting.
    #[must_use]
    pub fn cluster_nesting_depths(&self) -> Vec<usize> {
        let subgraphs = &self.graph.subgraphs;
        let mut result = vec![0; self.clusters.len()];
        let mut depths = vec![None; subgraphs.len()];
        let mut active = vec![false; subgraphs.len()];
        let mut chain = Vec::new();

        for start in 0..subgraphs.len() {
            if depths[start].is_some() {
                continue;
            }
            let mut current = Some(start);
            while let Some(index) = current.filter(|&index| index < subgraphs.len()) {
                if depths[index].is_some() || active[index] {
                    break;
                }
                active[index] = true;
                chain.push(index);
                current = subgraphs[index].parent.map(|parent| parent.0);
            }

            let cycle = current.is_some_and(|index| active.get(index) == Some(&true));
            let mut depth = current
                .and_then(|index| depths.get(index).copied().flatten().map(|d| (index, d)))
                .map_or(0, |(index, depth)| {
                    depth
                        + usize::from(
                            subgraphs[index]
                                .cluster
                                .is_some_and(|id| id.0 < result.len()),
                        )
                });
            while let Some(index) = chain.pop() {
                active[index] = false;
                depths[index] = Some(depth);
                if let Some(cluster) = subgraphs[index].cluster
                    && let Some(slot) = result.get_mut(cluster.0)
                {
                    *slot = depth;
                    if !cycle {
                        depth += 1;
                    }
                }
            }
        }
        result
    }

    /// Find nodes that belong to *all* specified `cluster_indices` using worst-case-optimal
    /// [`crate::leapfrog::leapfrog_join`].
    #[must_use]
    pub fn shared_cluster_members(&self, cluster_indices: &[usize]) -> Vec<IrNodeId> {
        use crate::leapfrog::{SortedRelation, leapfrog_join};

        if cluster_indices.is_empty() {
            return Vec::new();
        }
        let mut relations = Vec::with_capacity(cluster_indices.len());
        for &cluster_idx in cluster_indices {
            let Some(cluster) = self.clusters.get(cluster_idx) else {
                return Vec::new();
            };
            let members: Vec<u64> = cluster.members.iter().map(|id| id.0 as u64).collect();
            relations.push(SortedRelation::from_unsorted(&members));
        }
        let refs: Vec<&SortedRelation> = relations.iter().collect();
        leapfrog_join(&refs)
            .into_iter()
            .map(|id| IrNodeId(id as usize))
            .collect()
    }

    /// Find top-level nodes that do not belong to any cluster using [`crate::leapfrog::leapfrog_anti_join`].
    #[must_use]
    pub fn unclustered_nodes(&self) -> Vec<IrNodeId> {
        use crate::leapfrog::{SortedRelation, leapfrog_anti_join};

        let all_ids: Vec<u64> = (0..self.nodes.len() as u64).collect();
        let base = SortedRelation::new(all_ids);
        let exclusions: Vec<SortedRelation> = self
            .clusters
            .iter()
            .filter(|c| !c.members.is_empty())
            .map(|c| {
                let members: Vec<u64> = c.members.iter().map(|id| id.0 as u64).collect();
                SortedRelation::from_unsorted(&members)
            })
            .collect();
        let refs: Vec<&SortedRelation> = exclusions.iter().collect();
        leapfrog_anti_join(&base, &refs)
            .into_iter()
            .map(|id| IrNodeId(id as usize))
            .collect()
    }

    /// Extract all alignment constraints declared on this diagram (`bd-3616r`).
    #[inline]
    #[must_use]
    pub fn alignment_constraints(&self) -> Vec<crate::constraints::AlignConstraint> {
        self.constraint_set()
            .alignments()
            .into_iter()
            .cloned()
            .collect()
    }

    /// Return the succinct CSR edge count (directed or undirected) for this diagram (`bd-5ben5`).
    #[inline]
    #[must_use]
    pub fn succinct_edge_count(&self, directed: bool) -> usize {
        self.csr_graph(directed).num_edges()
    }

    /// Compute the sorted union of outgoing neighbor [`IrNodeId`]s for the given `node_ids`
    /// using [`crate::leapfrog::leapfrog_union`] (`bd-5ben5`).
    #[inline]
    #[must_use]
    pub fn union_outgoing_neighbors_leapfrog(&self, node_ids: &[IrNodeId]) -> Vec<IrNodeId> {
        use crate::leapfrog::{SortedRelation, leapfrog_union};

        if node_ids.is_empty() {
            return Vec::new();
        }
        let csr = self.csr_graph(true);
        let relations: Vec<SortedRelation> = node_ids
            .iter()
            .map(|id| {
                let neighbors: Vec<u64> =
                    csr.neighbors(id.0).iter().map(|&n| u64::from(n)).collect();
                SortedRelation::from_unsorted(&neighbors)
            })
            .collect();
        let refs: Vec<&SortedRelation> = relations.iter().collect();
        leapfrog_union(&refs)
            .into_iter()
            .map(|id| IrNodeId(id as usize))
            .collect()
    }

    #[must_use]
    pub fn source_map(&self) -> MermaidSourceMap {
        let entry_capacity = self.nodes.len() + self.edges.len() + self.clusters.len();
        self.source_map_with_entry_capacity(entry_capacity)
    }

    fn source_map_with_entry_capacity(&self, entry_capacity: usize) -> MermaidSourceMap {
        let mut entries = Vec::with_capacity(entry_capacity);

        for (index, node) in self.nodes.iter().enumerate() {
            if node.span_primary.is_unknown() {
                continue;
            }

            entries.push(MermaidSourceMapEntry {
                kind: MermaidSourceMapKind::Node,
                index,
                element_id: mermaid_node_element_id(&node.id, index),
                source_id: (!node.id.is_empty()).then(|| node.id.clone()),
                span: node.span_primary,
            });
        }

        for (index, edge) in self.edges.iter().enumerate() {
            if edge.span.is_unknown() {
                continue;
            }

            entries.push(MermaidSourceMapEntry {
                kind: MermaidSourceMapKind::Edge,
                index,
                element_id: mermaid_edge_element_id(index),
                source_id: None,
                span: edge.span,
            });
        }

        for (index, cluster) in self.clusters.iter().enumerate() {
            if cluster.span.is_unknown() {
                continue;
            }

            entries.push(MermaidSourceMapEntry {
                kind: MermaidSourceMapKind::Cluster,
                index,
                element_id: mermaid_cluster_element_id(index),
                source_id: Some(cluster.id.0.to_string()),
                span: cluster.span,
            });
        }

        MermaidSourceMap {
            diagram_type: self.diagram_type,
            entries,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MermaidSourceMapKind {
    Node,
    Edge,
    Cluster,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidSourceMapEntry {
    pub kind: MermaidSourceMapKind,
    pub index: usize,
    pub element_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    pub span: Span,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MermaidSourceMap {
    pub diagram_type: DiagramType,
    pub entries: Vec<MermaidSourceMapEntry>,
}

// ── Graph deck directives ──────────────────────────────────────────────

/// Raw presentation-deck definition from a `%%{deck: …}%%` directive.
///
/// Selectors stay unresolved because directives are parsed before the diagram body. Semantic
/// validation and manifest construction resolve them against the completed diagram instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct IrDeck {
    pub title: Option<String>,
    pub options: IrDeckOptions,
    /// Deck-scoped tooltips keyed by authored node id. A `BTreeMap` keeps serialized output stable.
    pub tips: BTreeMap<String, String>,
    pub slides: Vec<IrDeckSlide>,
    pub overview: IrDeckOverview,
    /// Span of the first deck directive block for deck-level diagnostics.
    pub span: Span,
}

/// Deck-wide camera and playback settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrDeckOptions {
    pub fit_margin: f32,
    pub zoom_max: f32,
    pub dim_opacity: f32,
    pub auto_advance_ms: u32,
}

impl Default for IrDeckOptions {
    fn default() -> Self {
        Self {
            fit_margin: 150.0,
            zoom_max: 1.4,
            dim_opacity: 0.07,
            auto_advance_ms: 0,
        }
    }
}

/// One authored presentation scene over the diagram.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct IrDeckSlide {
    pub id: String,
    /// Defaults to `id` when the directive is parsed.
    pub title: String,
    pub caption: String,
    /// Presenter-only speaker notes, included in the portable manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Unresolved node or subgraph selectors in authored order.
    pub nodes: Vec<String>,
    pub reveal: IrDeckReveal,
    pub edges: IrDeckEdgePolicy,
    pub fit_margin: Option<f32>,
    pub zoom_max: Option<f32>,
    pub span: Span,
}

/// How a slide exposes its resolved node members.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub enum IrDeckReveal {
    #[default]
    None,
    Auto,
    Groups(Vec<Vec<String>>),
}

/// Which edges a slide includes after its node selectors resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum IrDeckEdgePolicy {
    #[default]
    Induced,
    Touching,
    None,
}

/// Overview-scene configuration for a presentation deck.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrDeckOverview {
    pub enabled: bool,
    pub title: String,
    pub caption: String,
    pub tour: bool,
}

impl Default for IrDeckOverview {
    fn default() -> Self {
        Self {
            enabled: true,
            title: "Overview".to_string(),
            caption: String::new(),
            tour: true,
        }
    }
}

// ── Deck manifest (the renderer-agnostic presentation contract) ────────

/// The deck manifest schema version. Semver-as-string so external players can gate; within
/// the 1.x line every change is ADDITIVE ONLY — removing or renaming a field is a major bump.
/// 1.1.0 added `nodeGeometry` and `edgeEndpoints` (the morphing-runtime joins).
pub const DECK_MANIFEST_SCHEMA_VERSION: &str = "1.1.0";

/// A rectangle in SVG viewBox space, rounded to two decimals at build time.
///
/// ViewBox space — not raw layout space — because the runtime pins the rendered SVG so one
/// user unit equals one CSS pixel; manifest consumers never re-derive the renderer's private
/// padding/title/legend offsets.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct DeckRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Deck-wide presentation knobs, resolved from the directive (defaults applied).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckManifestOptions {
    /// ViewBox-space padding the runtime applies around a slide's tight `bounds` when fitting.
    pub fit_margin: f32,
    /// Maximum CSS pixels per SVG user unit when fitting (caps how far a tiny slide zooms in).
    pub zoom_max: f32,
    /// Opacity for elements outside the current scene, already clamped to [0, 1].
    pub dim_opacity: f32,
    /// Kiosk autoplay interval in milliseconds; 0 disables autoplay.
    pub auto_advance_ms: u32,
}

impl Default for DeckManifestOptions {
    fn default() -> Self {
        Self {
            fit_margin: 150.0,
            zoom_max: 1.4,
            dim_opacity: 0.07,
            auto_advance_ms: 0,
        }
    }
}

/// One member node of a slide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckManifestNode {
    /// Index into the IR's `nodes` vector.
    pub index: usize,
    /// The author's node id (what `data-id` carries in the SVG).
    pub source_id: String,
    /// The stable SVG element id (`fm-node-{sanitized}-{index}`) — the join key with the SVG.
    pub element_id: String,
    /// Reveal step: 0 = visible from slide entry, k reveals on the k-th advance.
    pub step: usize,
    /// Merged tooltip: the deck's `tips` entry wins over IR interaction tooltip; `None` when
    /// neither exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
}

/// One included edge of a slide (derived by the slide's edge policy, never authored).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckManifestEdge {
    /// Index into the IR's `edges` vector.
    pub index: usize,
    /// The stable SVG element id (`fm-edge-{index}`).
    pub element_id: String,
    /// Derived step: max of its endpoints' steps (on-slide endpoint only for touching edges).
    pub step: usize,
    /// `true` when the far endpoint is off-slide (`edges: "touching"`): runtimes render it at
    /// half-dim and it never influences the slide's camera bounds.
    pub touching: bool,
}

/// One included cluster of a slide (any cluster with at least one member node on the slide).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckManifestCluster {
    /// Index into the layout's cluster list.
    pub index: usize,
    /// The stable SVG element id (`fm-cluster-{index}`).
    pub element_id: String,
    /// Derived step: min of its in-slide members' steps (a cluster box appears with its first
    /// member, never as an empty box).
    pub step: usize,
    /// `true` when EVERY member of the cluster is on the slide — only such clusters steer the
    /// camera; partially-contained ones render half-dim as context.
    pub camera_contained: bool,
}

/// Precomputed reveal list for one step, in the exact stagger order runtimes replay: nodes by
/// (rank, node index), then edges by index, then clusters by index.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckManifestStep {
    /// 1-based step number (step 0 elements are visible at slide entry and appear in no list).
    pub step: usize,
    pub element_ids: Vec<String>,
}

/// One slide scene: membership, reveal steps, and the tight camera rectangle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckManifestSlide {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub caption: String,
    /// Presenter-only speaker notes, included in the portable manifest.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// TIGHT union (viewBox space) of member node boxes, fully-contained cluster boxes, and
    /// induced-edge points. The runtime applies `fit_margin`/`zoom_max` itself because the fit
    /// depends on the viewer's pixel viewport, which the engine cannot know.
    pub bounds: DeckRect,
    /// Resolved margin for this slide (slide override or deck default).
    pub fit_margin: f32,
    /// Resolved zoom cap for this slide (slide override or deck default).
    pub zoom_max: f32,
    /// Member nodes, sorted by IR node index.
    pub nodes: Vec<DeckManifestNode>,
    /// Included edges, sorted by IR edge index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<DeckManifestEdge>,
    /// Included clusters, sorted by layout cluster index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clusters: Vec<DeckManifestCluster>,
    /// Highest step number; 0 means the slide has no reveals.
    pub max_step: usize,
    /// Per-step reveal lists for steps 1..=max_step (every list non-empty by construction).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<DeckManifestStep>,
}

/// The two endpoint node element ids of one rendered edge — the join that lets a morphing
/// runtime redraw the edge live between its endpoints' animated positions (graphcon-deck
/// parity: edges follow their nodes every frame instead of staying baked into static paths).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckEdgeEndpoints {
    /// Element id of the source node (`fm-node-{sanitized}-{index}`).
    pub from_element_id: String,
    /// Element id of the target node.
    pub to_element_id: String,
}

/// The auto-appended overview scene: the whole diagram, optionally with a window-replay tour.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeckManifestOverview {
    pub enabled: bool,
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub caption: String,
    /// Replay each slide's `bounds` window with an animated border rect; slide rects double as
    /// a clickable table of contents.
    pub tour: bool,
}

impl Default for DeckManifestOverview {
    fn default() -> Self {
        Self {
            enabled: true,
            title: "Overview".to_string(),
            caption: String::new(),
            tour: true,
        }
    }
}

/// The renderer-agnostic presentation contract (epic bd-z7g6k, schema bd-3f8ox).
///
/// Produced in the SAME parse+layout invocation as the SVG it addresses, so the `element_id`
/// join keys cannot drift. Deterministic by construction: a pure function of (source, config)
/// with `BTreeMap` collections, index-sorted lists, and 2-decimal coordinate rounding —
/// byte-identical across runs and safe to commit as a golden artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeckManifest {
    /// [`DECK_MANIFEST_SCHEMA_VERSION`]; additive-only within 1.x.
    pub schema_version: String,
    /// Always `"frankenmermaid"` — lets multi-tool players identify the producer.
    pub generator: String,
    pub diagram_type: DiagramType,
    /// Deck title from the directive, when authored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The rendered SVG's full viewBox — equals the `viewBox` attribute on the paired SVG.
    pub view_box: DeckRect,
    pub options: DeckManifestOptions,
    pub slides: Vec<DeckManifestSlide>,
    pub overview: DeckManifestOverview,
    /// elementId → ids of the slides containing that element, in slide order. Powers
    /// click-a-dimmed-node-to-travel in O(1). `BTreeMap` for deterministic serialization.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_slide_index: BTreeMap<String, Vec<String>>,
    /// elementId → tight node rect (viewBox space) for EVERY laid-out node in the diagram,
    /// not just slide members: a morphing runtime animates off-slide nodes too (push-out
    /// glide), and needs their home geometry without measuring the DOM. Additive in 1.1.0.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub node_geometry: BTreeMap<String, DeckRect>,
    /// Edge elementId → its endpoint node element ids, for every IR edge whose endpoints
    /// both have layout geometry (the only edges a runtime can re-anchor). Additive in 1.1.0.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub edge_endpoints: BTreeMap<String, DeckEdgeEndpoints>,
}

/// Whether deck manifests are emitted for this diagram family.
///
/// A manifest references SVG elements by id, so it exists ONLY for families whose SVG
/// renderer emits per-node addressable groups (`fm-node-*` with `data-id`). The chart-style
/// special render paths (pie, quadrant, xyChart, sankey, gantt, packet) draw their content
/// without per-node groups — a deck over them would reference elements that do not exist.
/// The list lives here (not in fm-render-svg) so the parser's semantic pass can warn without
/// a renderer dependency; fm-render-svg's supported-family contract test is the proof that
/// every family listed here really does emit per-node ids.
#[must_use]
pub const fn deck_manifest_supported(diagram_type: DiagramType) -> bool {
    matches!(
        diagram_type,
        DiagramType::Flowchart
            | DiagramType::Class
            | DiagramType::State
            | DiagramType::Er
            | DiagramType::C4Context
            | DiagramType::C4Container
            | DiagramType::C4Component
            | DiagramType::C4Dynamic
            | DiagramType::C4Deployment
            | DiagramType::ArchitectureBeta
            | DiagramType::Requirement
            | DiagramType::Mindmap
            | DiagramType::Sequence
            | DiagramType::GitGraph
            | DiagramType::Timeline
            | DiagramType::Journey
            | DiagramType::Kanban
            | DiagramType::BlockBeta
    )
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidTextRange {
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidLensBinding {
    pub kind: MermaidSourceMapKind,
    pub index: usize,
    pub element_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    pub span: Span,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_range: Option<MermaidTextRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidLensEdit {
    pub element_id: String,
    pub replacement: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MermaidLensEditResult {
    pub element_id: String,
    pub replaced_range: MermaidTextRange,
    pub previous_snippet: String,
    pub replacement: String,
    pub updated_source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Error)]
pub enum MermaidLensError {
    #[error("source element '{0}' was not found in the source map")]
    ElementNotFound(String),
    #[error("source span for element '{0}' could not be resolved against the current source text")]
    UnresolvedSpan(String),
}

#[must_use]
pub fn build_lens_bindings(source: &str, source_map: &MermaidSourceMap) -> Vec<MermaidLensBinding> {
    let line_starts = source_map
        .entries
        .iter()
        .any(|entry| span_needs_line_starts(entry.span))
        .then(|| source_line_starts(source));
    source_map
        .entries
        .iter()
        .map(|entry| {
            let text_range = resolve_span_text_range_with_line_starts(
                source,
                entry.span,
                line_starts.as_deref(),
            );
            let snippet = text_range
                .as_ref()
                .and_then(|range| source.get(range.start_byte..range.end_byte))
                .map(str::to_string);
            MermaidLensBinding {
                kind: entry.kind,
                index: entry.index,
                element_id: entry.element_id.clone(),
                source_id: entry.source_id.clone(),
                span: entry.span,
                text_range,
                snippet,
            }
        })
        .collect()
}

pub fn apply_lens_edit(
    source: &str,
    source_map: &MermaidSourceMap,
    edit: &MermaidLensEdit,
) -> Result<MermaidLensEditResult, MermaidLensError> {
    let entry = source_map
        .entries
        .iter()
        .find(|entry| entry.element_id == edit.element_id)
        .ok_or_else(|| MermaidLensError::ElementNotFound(edit.element_id.clone()))?;
    let replaced_range = resolve_span_text_range(source, entry.span)
        .ok_or_else(|| MermaidLensError::UnresolvedSpan(edit.element_id.clone()))?;
    let previous_snippet = source
        .get(replaced_range.start_byte..replaced_range.end_byte)
        .map(str::to_string)
        .ok_or_else(|| MermaidLensError::UnresolvedSpan(edit.element_id.clone()))?;

    let mut updated_source =
        String::with_capacity(source.len() - previous_snippet.len() + edit.replacement.len());
    updated_source.push_str(&source[..replaced_range.start_byte]);
    updated_source.push_str(&edit.replacement);
    updated_source.push_str(&source[replaced_range.end_byte..]);

    Ok(MermaidLensEditResult {
        element_id: entry.element_id.clone(),
        replaced_range,
        previous_snippet,
        replacement: edit.replacement.clone(),
        updated_source,
    })
}

/// Delete the element `element_id` addresses, leaving no blank line behind.
///
/// A caller can already delete by editing with an empty replacement, but that leaves the element's
/// indentation and line terminator in place — a stranded blank line for every removed node, which
/// accumulates over an editing session. This removes the element's own bytes and, when nothing but
/// whitespace remains on that line, the whole line including its terminator. A line that still has
/// other content keeps its terminator, so deleting one node from a shared line does not join it to
/// the next.
///
/// The returned `replaced_range` is the range ACTUALLY removed, not the element's span, so an undo
/// built from `previous_snippet` restores the source exactly.
pub fn apply_lens_delete(
    source: &str,
    source_map: &MermaidSourceMap,
    element_id: &str,
) -> Result<MermaidLensEditResult, MermaidLensError> {
    let entry = source_map
        .entries
        .iter()
        .find(|entry| entry.element_id == element_id)
        .ok_or_else(|| MermaidLensError::ElementNotFound(element_id.to_string()))?;
    let span_range = resolve_span_text_range(source, entry.span)
        .ok_or_else(|| MermaidLensError::UnresolvedSpan(element_id.to_string()))?;
    if source
        .get(span_range.start_byte..span_range.end_byte)
        .is_none()
    {
        return Err(MermaidLensError::UnresolvedSpan(element_id.to_string()));
    }

    let line_start = source[..span_range.start_byte]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line_end = source[span_range.end_byte..]
        .find('\n')
        .map_or(source.len(), |index| span_range.end_byte + index);

    // Whatever the deletion leaves on this line, ignoring the element itself.
    let before = &source[line_start..span_range.start_byte];
    let after = &source[span_range.end_byte..line_end];
    let removed_range = if before.trim().is_empty() && after.trim().is_empty() {
        // Take the terminator too, so no blank line is stranded. `line_end` sits on the '\n' (or at
        // EOF), and a preceding '\r' belongs to the same terminator.
        let terminator_end = if line_end < source.len() {
            line_end + 1
        } else {
            line_end
        };
        MermaidTextRange {
            start_byte: line_start,
            end_byte: terminator_end,
        }
    } else {
        span_range
    };

    let previous_snippet = source
        .get(removed_range.start_byte..removed_range.end_byte)
        .map(str::to_string)
        .ok_or_else(|| MermaidLensError::UnresolvedSpan(element_id.to_string()))?;
    let mut updated_source =
        String::with_capacity(source.len() - (removed_range.end_byte - removed_range.start_byte));
    updated_source.push_str(&source[..removed_range.start_byte]);
    updated_source.push_str(&source[removed_range.end_byte..]);

    Ok(MermaidLensEditResult {
        element_id: entry.element_id.clone(),
        replaced_range: removed_range,
        previous_snippet,
        replacement: String::new(),
        updated_source,
    })
}

/// Insert `text` as a new line after the line holding `element_id`.
///
/// Matches that line's leading whitespace and the source's dominant line ending, because a node
/// added with the wrong indentation or a bare `\n` in a CRLF document is a diff the user has to
/// clean up by hand. `text` is inserted verbatim after the copied indentation, so a caller that
/// wants no indentation can pass a line that already starts at column zero only by choosing an
/// element on an unindented line.
///
/// The returned `replaced_range` is the empty range at the insertion point, and `previous_snippet`
/// is empty: nothing was removed.
pub fn apply_lens_insert_line_after(
    source: &str,
    source_map: &MermaidSourceMap,
    element_id: &str,
    text: &str,
) -> Result<MermaidLensEditResult, MermaidLensError> {
    let entry = source_map
        .entries
        .iter()
        .find(|entry| entry.element_id == element_id)
        .ok_or_else(|| MermaidLensError::ElementNotFound(element_id.to_string()))?;
    let span_range = resolve_span_text_range(source, entry.span)
        .ok_or_else(|| MermaidLensError::UnresolvedSpan(element_id.to_string()))?;
    if source
        .get(span_range.start_byte..span_range.end_byte)
        .is_none()
    {
        return Err(MermaidLensError::UnresolvedSpan(element_id.to_string()));
    }

    let line_start = source[..span_range.start_byte]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line_end = source[span_range.end_byte..]
        .find('\n')
        .map_or(source.len(), |index| span_range.end_byte + index);
    let indent: String = source[line_start..line_end]
        .chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .collect();
    let newline = if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    // Insert after this line's terminator when it has one; at EOF, add one first so the existing
    // last line is not joined to the new one.
    let (insert_at, prefix) = if line_end < source.len() {
        (line_end + 1, String::new())
    } else {
        (source.len(), newline.to_string())
    };

    let mut updated_source = String::with_capacity(
        source.len() + prefix.len() + indent.len() + text.len() + newline.len(),
    );
    updated_source.push_str(&source[..insert_at]);
    updated_source.push_str(&prefix);
    updated_source.push_str(&indent);
    updated_source.push_str(text);
    updated_source.push_str(newline);
    updated_source.push_str(&source[insert_at..]);

    Ok(MermaidLensEditResult {
        element_id: entry.element_id.clone(),
        replaced_range: MermaidTextRange {
            start_byte: insert_at,
            end_byte: insert_at,
        },
        previous_snippet: String::new(),
        replacement: format!("{prefix}{indent}{text}{newline}"),
        updated_source,
    })
}

#[must_use]
pub fn resolve_span_text_range(source: &str, span: Span) -> Option<MermaidTextRange> {
    resolve_span_text_range_with_line_starts(source, span, None)
}

fn span_needs_line_starts(span: Span) -> bool {
    !span.is_unknown() && span.end.byte <= span.start.byte
}

fn resolve_span_text_range_with_line_starts(
    source: &str,
    span: Span,
    shared_line_starts: Option<&[usize]>,
) -> Option<MermaidTextRange> {
    if span.is_unknown() {
        return None;
    }

    if span.end.byte > span.start.byte {
        return Some(MermaidTextRange {
            start_byte: span.start.byte as usize,
            end_byte: span.end.byte as usize,
        });
    }

    if shared_line_starts.is_none() && span.start.line == span.end.line {
        let (line_start, line_end) = source_line_bounds(source, span.start.line as usize)?;
        let start_byte =
            byte_index_for_line_bounds(source, line_start, line_end, span.start.col as usize)?;
        let end_byte =
            byte_index_for_line_bounds(source, line_start, line_end, span.end.col as usize + 1)?;
        return (end_byte >= start_byte).then_some(MermaidTextRange {
            start_byte,
            end_byte,
        });
    }

    let owned_line_starts;
    let line_starts = match shared_line_starts {
        Some(line_starts) => line_starts,
        None => {
            owned_line_starts = source_line_starts(source);
            &owned_line_starts
        }
    };
    let start_byte = byte_index_for_line_col(
        source,
        line_starts,
        span.start.line as usize,
        span.start.col as usize,
    )?;
    let end_col_exclusive = span.end.col as usize + 1;
    let end_byte = byte_index_for_line_col(
        source,
        line_starts,
        span.end.line as usize,
        end_col_exclusive,
    )?;
    (end_byte >= start_byte).then_some(MermaidTextRange {
        start_byte,
        end_byte,
    })
}

fn source_line_starts(source: &str) -> Vec<usize> {
    let mut starts = vec![0];
    starts.extend(memchr::memchr_iter(b'\n', source.as_bytes()).map(|index| index + 1));
    starts
}

fn source_line_bounds(source: &str, line: usize) -> Option<(usize, usize)> {
    if line == 0 {
        return None;
    }

    let bytes = source.as_bytes();
    let line_start = if line == 1 {
        0
    } else {
        memchr::memchr_iter(b'\n', bytes).nth(line - 2)? + 1
    };
    let next_line_start = memchr::memchr(b'\n', &bytes[line_start..])
        .map_or(source.len(), |offset| line_start + offset + 1);
    Some((line_start, trimmed_source_line_end(bytes, next_line_start)))
}

fn trimmed_source_line_end(bytes: &[u8], mut line_end: usize) -> usize {
    if bytes.get(line_end.wrapping_sub(1)) == Some(&b'\n') {
        line_end -= 1;
    }
    if bytes.get(line_end.wrapping_sub(1)) == Some(&b'\r') {
        line_end -= 1;
    }
    line_end
}

fn byte_index_for_line_col(
    source: &str,
    line_starts: &[usize],
    line: usize,
    col: usize,
) -> Option<usize> {
    if line == 0 || col == 0 {
        return None;
    }

    let line_start = *line_starts.get(line - 1)?;
    let line_end = trimmed_source_line_end(
        source.as_bytes(),
        line_starts.get(line).copied().unwrap_or(source.len()),
    );

    byte_index_for_line_bounds(source, line_start, line_end, col)
}

fn byte_index_for_line_bounds(
    source: &str,
    line_start: usize,
    line_end: usize,
    col: usize,
) -> Option<usize> {
    if col == 0 {
        return None;
    }
    let line_slice = source.get(line_start..line_end)?;
    let byte_offset = col - 1;
    if line_slice.get(..byte_offset).is_some_and(str::is_ascii) {
        return Some(line_start + byte_offset);
    }

    let mut current_col = 1;
    for (offset, _) in line_slice.char_indices() {
        if current_col == col {
            return Some(line_start + offset);
        }
        current_col += 1;
    }

    (current_col == col).then_some(line_end)
}

fn sanitize_render_element_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    write_sanitized_render_element_fragment_into(&mut out, raw);
    out
}

/// Stream the sanitized fragment of `raw` directly into `out` — **byte-identical** to
/// [`sanitize_render_element_fragment`] but without the intermediate `String` + its trailing
/// `trim_matches('-').to_string()` (a second allocation). Used by the id-writer hot path. A leading
/// dash is never produced (the deferred dash only flushes once an alphanumeric has been written) and
/// a trailing dash is never produced (a pending dash is dropped if no alphanumeric follows) — exactly
/// the leading/trailing trim the collect-then-trim version performs.
fn write_sanitized_render_element_fragment_into(out: &mut String, raw: &str) {
    // Byte scan (was `chars()`): only ASCII alphanumerics are kept (lowercased); every other byte is a
    // separator. A non-ASCII byte (>= 128, a UTF-8 lead/continuation) is non-alphanumeric exactly as its
    // char is, and because `pending_dash` is a *bool* (not a count) a run of separator bytes still
    // collapses to a single `-` — so byte iteration is byte-identical to the char scan while skipping the
    // per-char UTF-8 decode (this runs per element id on the render hot path). Pushing an ASCII byte as a
    // `char` appends exactly one byte and keeps `out` valid UTF-8.
    let mut wrote_alnum = false;
    let mut pending_dash = false;
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() {
            if pending_dash {
                out.push('-');
                pending_dash = false;
            }
            out.push(b.to_ascii_lowercase() as char);
            wrote_alnum = true;
        } else if wrote_alnum {
            pending_dash = true;
        }
    }
}

/// Append `value`'s decimal digits to `out` without going through the `fmt::Formatter`
/// machinery that `format!`/`write!` route through. Used by the per-element id builders, which
/// the render profile shows spend a measurable share in `format::format_inner`.
/// `"00".."99"` concatenated (200 ASCII bytes), as a `&str` so two-digit slices push without any
/// `from_utf8` revalidation. Byte-slicing at even/odd offsets is always a char boundary (all ASCII).
const DIGIT_PAIRS_SRC: &str = "00010203040506070809101112131415161718192021222324252627282930313233343536373839404142434445464748495051525354555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";

/// Append `value` in decimal to `out` — byte-identical to the old digit-by-digit reverse-buffer build,
/// but forward and table-driven (mirrors `fm-render-svg`'s `write_uint_into`): two digits per step via
/// [`DIGIT_PAIRS_SRC`] slices, no per-digit `%10`/`/10`, and no `from_utf8` revalidation of a scratch
/// buffer. Node/edge element-id index writing measured ~3.8% of coordinate-heavy render (the naive loop
/// plus its `from_utf8`).
// `pub` so id-building callers in other workspace crates (e.g. the gantt task-id `"{id}_{line}"`
// concatenation in `fm-parser`) can append a decimal without the `format!`/`Formatter` machinery.
pub fn push_usize_decimal(out: &mut String, value: usize) {
    if value < 10 {
        out.push_str(&DIGIT_PAIRS_SRC[value * 2 + 1..value * 2 + 2]);
    } else if value < 100 {
        out.push_str(&DIGIT_PAIRS_SRC[value * 2..value * 2 + 2]);
    } else if value < 10_000 {
        let hi = value / 100;
        let lo = value % 100;
        if hi < 10 {
            out.push_str(&DIGIT_PAIRS_SRC[hi * 2 + 1..hi * 2 + 2]);
        } else {
            out.push_str(&DIGIT_PAIRS_SRC[hi * 2..hi * 2 + 2]);
        }
        out.push_str(&DIGIT_PAIRS_SRC[lo * 2..lo * 2 + 2]);
    } else {
        push_usize_decimal(out, value / 100);
        out.push_str(&DIGIT_PAIRS_SRC[(value % 100) * 2..(value % 100) * 2 + 2]);
    }
}

#[must_use]
pub fn mermaid_node_element_id(node_id: &str, index: usize) -> String {
    let mut id = String::with_capacity("fm-node-".len() + node_id.len() + 21);
    write_mermaid_node_element_id_into(&mut id, node_id, index);
    id
}

/// Write the (no-variant) node element id directly into `out` — **byte-identical** to
/// [`mermaid_node_element_id`] but allocating nothing: it streams the sanitized `node_id` fragment in
/// place (no intermediate `sanitize_render_element_fragment` String, which itself allocates twice) and
/// writes the index decimal directly. The result is `fm-node-[{fragment}-]{index}` where `{fragment}`
/// contains only `[a-z0-9-]`, so a caller may write it without XML-escaping (the id can never contain
/// an escapable byte). Used on the per-node render fast path.
pub fn write_mermaid_node_element_id_into(out: &mut String, node_id: &str, index: usize) {
    out.push_str("fm-node-");
    let before = out.len();
    write_sanitized_render_element_fragment_into(out, node_id);
    if out.len() > before {
        out.push('-');
    }
    push_usize_decimal(out, index);
}

#[must_use]
pub fn mermaid_node_element_id_with_variant(
    node_id: &str,
    index: usize,
    variant: Option<&str>,
) -> String {
    let fragment = sanitize_render_element_fragment(node_id);
    // Build the id with direct pushes instead of `format!` (whose `format_inner` machinery is a
    // measurable render cost across hundreds of elements). Byte-identical to the prior
    // `fm-node-[{fragment}-]{index}` formatting.
    let mut id = String::with_capacity("fm-node-".len() + fragment.len() + 21);
    id.push_str("fm-node-");
    if !fragment.is_empty() {
        id.push_str(&fragment);
        id.push('-');
    }
    push_usize_decimal(&mut id, index);

    if let Some(variant) = variant
        .map(sanitize_render_element_fragment)
        .filter(|v| !v.is_empty())
    {
        id.push('-');
        id.push_str(&variant);
    }

    id
}

#[must_use]
pub fn mermaid_edge_element_id(index: usize) -> String {
    let mut id = String::with_capacity("fm-edge-".len() + 20);
    id.push_str("fm-edge-");
    push_usize_decimal(&mut id, index);
    id
}

#[must_use]
pub fn mermaid_cluster_element_id(index: usize) -> String {
    let mut id = String::with_capacity("fm-cluster-".len() + 20);
    id.push_str("fm-cluster-");
    push_usize_decimal(&mut id, index);
    id
}

/// Counts of diagnostics by severity level.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiagnosticCounts {
    pub hints: usize,
    pub infos: usize,
    pub warnings: usize,
    pub errors: usize,
}

impl DiagnosticCounts {
    /// Total count of all diagnostics.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.hints + self.infos + self.warnings + self.errors
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct MermaidIrParse {
    pub ir: MermaidDiagramIr,
    pub warnings: Vec<MermaidWarning>,
    pub errors: Vec<MermaidError>,
}

mod schema_version_semver {
    use serde::{self, Deserialize, Deserializer, Serializer};

    use crate::SchemaVersion;

    pub fn serialize<S>(value: &SchemaVersion, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&value.to_string())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<SchemaVersion, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value
            .parse()
            .map_err(|_| serde::de::Error::custom(format!("invalid schema version: {value}")))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FontMetrics, IrKanbanCard, IrKanbanColumn, IrKanbanMeta, KanbanCardLayout,
        KanbanCardRowKind, kanban_priority_fill,
    };
    use serde_json::json;

    #[test]
    fn pie_fractions_keep_proportions_across_finite_units_and_overflowed_totals() {
        use super::{IrPieMeta, IrPieSlice};

        let cases = [
            (vec![1e-300, 3e-300], vec![0.25, 0.75]),
            (vec![1.0, 3.0], vec![0.25, 0.75]),
            (vec![1e300, 3e300], vec![0.25, 0.75]),
            (vec![f64::MAX, f64::MAX], vec![0.5, 0.5]),
            (vec![f64::from_bits(1), f64::from_bits(3)], vec![0.25, 0.75]),
            (
                vec![f64::NAN, f64::INFINITY, -1.0, 0.0, 2.0],
                vec![0.0, 0.0, 0.0, 0.0, 1.0],
            ),
            (vec![-1.0, f64::NEG_INFINITY, -0.0], vec![0.0, 0.0, 0.0]),
            (vec![], vec![]),
        ];
        for (values, expected) in cases {
            let meta = IrPieMeta {
                slices: values
                    .into_iter()
                    .map(|value| IrPieSlice {
                        label: String::new(),
                        value,
                    })
                    .collect(),
                ..Default::default()
            };
            let actual: Vec<_> = meta.slice_fractions().collect();
            assert_eq!(actual.len(), expected.len());
            for (actual, expected) in actual.into_iter().zip(expected) {
                assert!(actual.is_finite());
                assert!((actual - expected).abs() < 1e-15, "{actual} != {expected}");
            }
        }
    }

    #[test]
    fn pie_value_labels_are_bounded_and_round_trip_without_narrowing() {
        use super::IrPieSlice;

        for value in [
            0.0,
            0.25,
            30.0,
            16_777_217.0,
            0.123_456_789_012_345_68,
            1e-6,
            1e-100,
            1e100,
            1e308,
            f64::MAX,
            f64::from_bits(1),
        ] {
            let slice = IrPieSlice {
                label: "Authored: value".into(),
                value,
            };
            let label = slice.value_label();
            assert!(label.len() <= 24, "unbounded numeric label: {label}");
            assert_eq!(label.parse::<f64>().unwrap().to_bits(), value.to_bits());
            assert_eq!(
                slice.legend_label(true),
                format!("Authored: value [{label}]")
            );
            assert_eq!(slice.legend_label(false), "Authored: value");
        }
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, -0.0] {
            let slice = IrPieSlice {
                label: String::new(),
                value,
            };
            assert_eq!(slice.value_label(), "0");
        }
    }

    #[test]
    fn ir_font_metric_helpers_share_authored_labels_and_node_style_resolution() {
        use super::*;

        let metrics = FontMetrics::new(FontMetricsConfig {
            line_height: 1.6,
            ..Default::default()
        });
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.labels.push(IrLabel {
            text: "alpha beta gamma\nsecond row".into(),
            ..Default::default()
        });
        let label = IrLabelId(0);
        assert_eq!(
            ir.label_multiline_width(label, &metrics),
            Some(metrics.estimate_multiline_width(&ir.labels[0].text))
        );
        assert_eq!(
            ir.label_height(label, &metrics),
            Some(metrics.estimate_height(&ir.labels[0].text))
        );
        assert_eq!(
            ir.wrap_label_to_width(label, &metrics, 70.0),
            Some(metrics.wrap_to_width(&ir.labels[0].text, 70.0))
        );
        assert_eq!(
            ir.truncate_label_to_width(label, &metrics, 70.0),
            Some(metrics.truncate_to_width(&ir.labels[0].text, 70.0))
        );
        assert!(ir.label_height(IrLabelId(99), &metrics).is_none());

        ir.nodes.push(IrNode {
            id: "A".into(),
            label: Some(label),
            inline_style: Some(Box::new(IrInlineStyle {
                properties: [
                    ("font-size".into(), "30px".into()),
                    ("font-family".into(), "monospace".into()),
                ]
                .into_iter()
                .collect(),
            })),
            ..Default::default()
        });
        let effective = ir.effective_node_font_metrics(0, &metrics);
        assert_eq!(effective.font_size(), 30.0);
        assert_eq!(
            effective.estimate_width("iii"),
            effective.estimate_width("WWW"),
            "monospace must be resolved before any geometry is measured"
        );
        assert_eq!(ir.labels[0].text, "alpha beta gamma\nsecond row");
    }

    #[test]
    fn ir_labels_and_authored_monospace_nodes_preserve_unicode_glyphs() {
        use super::*;

        let base = FontMetrics::default_metrics();
        for glyph in ["א\u{5c7}", "क्ष", "\u{1100}\u{1161}\u{11a8}", "👩‍❤️‍💋‍👨", "🇺🇸"]
        {
            let authored = glyph.repeat(48);
            let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
            let label = IrLabelId(0);
            ir.labels.push(IrLabel {
                text: authored.clone(),
                ..Default::default()
            });
            ir.nodes.push(IrNode {
                id: "A".into(),
                label: Some(label),
                inline_style: Some(Box::new(IrInlineStyle {
                    properties: [
                        ("font-family".into(), "monospace".into()),
                        ("font-size".into(), "20px".into()),
                    ]
                    .into_iter()
                    .collect(),
                })),
                ..Default::default()
            });

            let metrics = ir.effective_node_font_metrics(0, &base);
            let width = metrics.estimate_width(glyph) + 0.01;
            assert_eq!(
                ir.wrap_label_to_width(label, &metrics, width),
                Some(vec![glyph.to_string(); 48])
            );
            let truncated = format!("{glyph}...");
            assert_eq!(
                ir.truncate_label_to_width(label, &metrics, metrics.estimate_width(&truncated)),
                Some(truncated)
            );

            let composed = ir.node_layout_text(&ir.nodes[0], &metrics);
            assert!(composed.lines().count() > 1, "long captions must wrap");
            assert_eq!(composed.replace('\n', ""), authored);
            for line in composed.lines() {
                assert_eq!(line, glyph.repeat(line.matches(glyph).count()));
                assert!(
                    metrics.estimate_preserved_width(
                        line,
                        metrics.font_size(),
                        metrics.avg_char_width()
                    ) <= metrics.font_size() * 18.0 + 0.01
                );
            }
            assert_eq!(
                ir.labels[0].text, authored,
                "composition cannot mutate source labels"
            );
        }
    }

    #[test]
    fn kanban_cards_measure_every_authored_field_without_losing_text() {
        let metrics = FontMetrics::default_metrics();
        let title = "Review  Unicode 👩‍💻 changes and coordinate the complete release";
        let meta = IrKanbanCard {
            assigned: Some("Alice  & Bob / 李".to_owned()),
            priority: Some("Critical".to_owned()),
            ticket: Some("APP-42/β".to_owned()),
            tags: vec!["Needs review".to_owned(), "Release/β".to_owned()],
            ..Default::default()
        };
        let card = KanbanCardLayout::new(Some(&meta), title, &metrics, Some(190.0), None);
        for (kind, expected) in [
            (KanbanCardRowKind::Title, title),
            (KanbanCardRowKind::Assigned, "Assigned: Alice  & Bob / 李"),
            (KanbanCardRowKind::Priority, "Priority: Critical"),
            (KanbanCardRowKind::Ticket, "Ticket: APP-42/β"),
            (KanbanCardRowKind::Tag, "Tag: Needs reviewTag: Release/β"),
        ] {
            let actual: String = card
                .rows
                .iter()
                .filter(|row| row.kind == kind)
                .map(|row| row.text.as_str())
                .collect();
            assert_eq!(actual, expected);
        }
        for row in &card.rows {
            assert!(row.center_y - row.font_size * 0.5 >= card.padding);
            assert!(row.center_y + row.font_size * 0.5 <= card.height - card.padding);
            assert!(
                metrics.estimate_preserved_width(
                    &row.text,
                    row.font_size,
                    metrics.avg_char_width(),
                ) <= card.width - 2.0 * card.padding + 0.01,
                "row escaped its measured card: {:?}",
                row.text,
            );
        }
        let plain = KanbanCardLayout::new(None, title, &metrics, Some(190.0), None);
        assert!(card.height > plain.height);
    }

    #[test]
    fn kanban_cards_preserve_authored_rows_and_resolve_font_overrides() {
        let metrics = FontMetrics::monospace(15.0);
        let meta = IrKanbanCard {
            assigned: Some("Mina".to_owned()),
            ..Default::default()
        };
        let card = KanbanCardLayout::new(
            Some(&meta),
            "First\n\nLast\n",
            &metrics,
            Some(320.0),
            Some("24px"),
        );
        let titles: Vec<_> = card
            .rows
            .iter()
            .filter(|row| row.kind == KanbanCardRowKind::Title)
            .map(|row| row.text.as_str())
            .collect();
        assert_eq!(titles, ["First", "", "Last", ""]);
        assert!(card.rows.iter().all(|row| row.font_size == 24.0));
        let normal = KanbanCardLayout::new(Some(&meta), "First", &metrics, None, None);
        for invalid in ["NaN", "-10", "0", "513px", "very large"] {
            let fallback =
                KanbanCardLayout::new(Some(&meta), "First", &metrics, None, Some(invalid));
            assert_eq!(fallback, normal);
        }
    }

    #[test]
    fn kanban_wip_counts_rendered_occurrences_and_preserves_zero_limits() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Kanban);
        ir.nodes = vec![IrNode::default(); 3];
        ir.clusters = vec![
            IrCluster {
                members: vec![IrNodeId(0), IrNodeId(0), IrNodeId(99)],
                ..Default::default()
            },
            IrCluster {
                members: vec![IrNodeId(0), IrNodeId(1)],
                ..Default::default()
            },
            IrCluster {
                members: vec![IrNodeId(2)],
                ..Default::default()
            },
            IrCluster::default(),
        ];
        ir.kanban_meta = Some(IrKanbanMeta {
            columns: vec![
                IrKanbanColumn {
                    cluster: IrClusterId(0),
                    wip_limit: Some(0),
                },
                IrKanbanColumn {
                    cluster: IrClusterId(1),
                    wip_limit: Some(1),
                },
                IrKanbanColumn {
                    cluster: IrClusterId(3),
                    wip_limit: Some(0),
                },
            ],
            ..Default::default()
        });
        assert_eq!(
            ir.kanban_column_status(0).unwrap().label(),
            "WIP: 1 / 0 (over limit)"
        );
        assert_eq!(ir.kanban_column_status(1).unwrap().label(), "WIP: 1 / 1");
        assert_eq!(ir.kanban_column_status(2).unwrap().label(), "1 card");
        assert_eq!(ir.kanban_column_status(3).unwrap().label(), "WIP: 0 / 0");
        assert_eq!(ir.kanban_column_status(4), None);
        ir.diagram_type = DiagramType::Journey;
        assert_eq!(ir.kanban_column_status(0), None);
    }

    #[test]
    fn kanban_typed_priority_is_authoritative_over_generated_classes() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Kanban);
        ir.nodes.push(IrNode {
            classes: vec!["kanban-priority-low".to_owned()],
            ..Default::default()
        });
        assert_eq!(kanban_priority_fill(&ir, 0), Some("#bbf7d0"));
        ir.kanban_meta = Some(IrKanbanMeta {
            cards: vec![IrKanbanCard {
                node: IrNodeId(0),
                priority: Some(" CRITICAL ".to_owned()),
                ..Default::default()
            }],
            ..Default::default()
        });
        assert_eq!(kanban_priority_fill(&ir, 0), Some("#fca5a5"));
        ir.kanban_meta.as_mut().unwrap().cards[0].priority = Some("custom".to_owned());
        assert_eq!(kanban_priority_fill(&ir, 0), None);
        ir.diagram_type = DiagramType::Journey;
        assert_eq!(ir.kanban_card(0), None);
        assert_eq!(kanban_priority_fill(&ir, 0), None);
    }

    #[test]
    fn sequence_queue_captions_are_visible_without_relabeling_state_bars() {
        use super::*;
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        ir.labels.push(IrLabel {
            text: "Work\nQueue".to_owned(),
            ..Default::default()
        });
        let mut node = IrNode {
            id: "jobs".to_owned(),
            shape: NodeShape::HorizontalBar,
            label: Some(IrLabelId(0)),
            classes: vec!["sequence-participant-queue".to_owned()],
            ..Default::default()
        };
        let metrics = FontMetrics::default_metrics();
        assert!(!ir.is_textless_ornament_node(&node));
        assert_eq!(ir.node_display_text(&node), "Work\nQueue");
        assert_eq!(ir.node_layout_text(&node, &metrics), "Work\nQueue");
        ir.diagram_type = DiagramType::State;
        assert!(ir.is_textless_ornament_node(&node));
        assert_eq!(ir.node_display_text(&node), "");
        ir.diagram_type = DiagramType::Flowchart;
        assert_eq!(ir.node_display_text(&node), "");
        ir.diagram_type = DiagramType::Sequence;
        node.classes.clear();
        assert_eq!(ir.node_display_text(&node), "");
    }

    #[test]
    fn node_paragraphs_preserve_text_and_authored_breaks_at_readable_widths() {
        use super::*;
        let metrics = FontMetrics::default_metrics();
        let label = "Validate  the deployment request and notify every service owner before publishing\n\nKeep 👩🏽‍💻 and cafe\u{301} together with 世界世界世界世界世界世界世界世界世界世界";
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.labels.push(IrLabel {
            text: label.into(),
            ..Default::default()
        });
        let node = IrNode {
            id: "approval".into(),
            label: Some(IrLabelId(0)),
            ..Default::default()
        };
        let composed = ir.node_layout_text(&node, &metrics);
        assert!(matches!(composed, Cow::Owned(_)));
        assert!(composed.lines().count() > label.lines().count());
        assert_eq!(composed.replace('\n', ""), label.replace('\n', ""));
        assert!(composed.contains("\n\n"));
        assert!(composed.contains("👩🏽‍💻"));
        assert!(composed.contains("cafe\u{301}"));
        for row in composed.split('\n') {
            assert!(
                metrics.estimate_preserved_width(
                    row,
                    metrics.font_size(),
                    metrics.avg_char_width()
                ) <= metrics.font_size() * 18.0 + 0.01,
                "row exceeds the paragraph width: {row:?}"
            );
        }
        assert_eq!(ir.labels[0].text, label);

        let composed = composed.into_owned();
        for family in [DiagramType::State, DiagramType::Mindmap] {
            ir.diagram_type = family;
            assert_eq!(ir.node_layout_text(&node, &metrics), composed);
        }
    }

    #[test]
    fn node_paragraphs_keep_short_labels_and_specialized_families_borrowed() {
        use super::*;
        let metrics = FontMetrics::default_metrics();
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut node = IrNode {
            id: "Ready\nfor review".into(),
            ..Default::default()
        };
        for family in [
            DiagramType::Flowchart,
            DiagramType::State,
            DiagramType::Mindmap,
        ] {
            ir.diagram_type = family;
            assert!(matches!(
                ir.node_layout_text(&node, &metrics),
                Cow::Borrowed(_)
            ));
            assert_eq!(ir.node_layout_text(&node, &metrics), node.id);
        }
        node.id =
            "a_very_long_identifier_that_must_remain_complete_even_without_any_word_breaks".into();
        let composed = ir.node_layout_text(&node, &metrics);
        assert!(composed.contains('\n'));
        assert_eq!(composed.replace('\n', ""), node.id);

        for family in [
            DiagramType::Sequence,
            DiagramType::Class,
            DiagramType::C4Context,
        ] {
            ir.diagram_type = family;
            assert!(matches!(
                ir.node_layout_text(&node, &metrics),
                Cow::Borrowed(_)
            ));
            assert_eq!(ir.node_layout_text(&node, &metrics), node.id);
        }
    }

    #[test]
    fn node_paragraphs_balance_prose_without_reflowing_authored_rows() {
        use super::*;
        let metrics = FontMetrics::monospace(10.0);
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut node = IrNode {
            id: "alpha alpha alpha alpha alpha alpha".into(),
            ..Default::default()
        };
        let composed = ir.node_layout_text(&node, &metrics);
        assert_eq!(composed, "alpha alpha alpha \nalpha alpha alpha");
        assert_eq!(composed.replace('\n', ""), node.id);
        node.id = "alpha alpha alpha alpha\nalpha alpha".into();
        assert_eq!(ir.node_layout_text(&node, &metrics), node.id);
    }

    #[test]
    fn graph_captions_measure_the_same_numbered_and_technology_rows_they_draw() {
        use super::*;
        let mut ir = MermaidDiagramIr::empty(DiagramType::C4Dynamic);
        ir.labels.push(IrLabel {
            text: "Sends an order\nwith confirmation".into(),
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            label: Some(IrLabelId(0)),
            extras: Some(Box::new(IrEdgeExtras {
                technology: Some("HTTPS\nJSON & Unicode 世界".into()),
                ..Default::default()
            })),
            ..Default::default()
        });
        let caption = ir.graph_edge_caption(0).unwrap();
        assert_eq!(caption.label, "1: Sends an order\nwith confirmation");
        assert_eq!(
            caption.technology.as_deref(),
            Some("[HTTPS\nJSON & Unicode 世界]")
        );
        assert_eq!(
            caption.lines().collect::<Vec<_>>(),
            [
                "1: Sends an order",
                "with confirmation",
                "[HTTPS",
                "JSON & Unicode 世界]"
            ]
        );
        assert_eq!(caption.line_count(), 4);
        assert_eq!(ir.labels[0].text, "Sends an order\nwith confirmation");
        ir.diagram_type = DiagramType::C4Context;
        assert!(matches!(
            ir.graph_edge_caption(0).unwrap().label,
            Cow::Borrowed(_)
        ));
        assert_eq!(ir.graph_edge_caption(0).unwrap().label, ir.labels[0].text);
    }

    #[test]
    fn graph_captions_keep_technology_only_relationships_and_reject_missing_text() {
        use super::*;
        let mut ir = MermaidDiagramIr::empty(DiagramType::C4Container);
        ir.edges.push(IrEdge {
            extras: Some(Box::new(IrEdgeExtras {
                technology: Some("AMQP".into()),
                ..Default::default()
            })),
            ..Default::default()
        });
        let caption = ir.graph_edge_caption(0).unwrap();
        assert!(caption.label.is_empty());
        assert_eq!(caption.lines().collect::<Vec<_>>(), ["[AMQP]"]);
        assert_eq!(caption.line_count(), 1);
        ir.edges[0].extras_mut().technology = Some(" \n ".into());
        assert!(ir.graph_edge_caption(0).is_none());
        ir.edges[0].label = Some(IrLabelId(999));
        assert!(ir.graph_edge_caption(0).is_none());
        assert!(ir.graph_edge_caption(999).is_none());
    }

    #[test]
    fn class_cards_keep_every_member_inside_distinct_compartments() {
        use super::*;
        let meta = IrClassNodeMeta {
            stereotype: Some(ClassStereotype::Interface),
            generics: vec!["T".into()],
            attributes: vec![IrClassMember {
                visibility: ClassVisibility::Private,
                name: "items".into(),
                return_type: Some("List~T~".into()),
                ..Default::default()
            }],
            methods: vec![
                IrClassMember {
                    visibility: ClassVisibility::Public,
                    name: "load()".into(),
                    return_type: Some("T".into()),
                    is_abstract: true,
                    ..Default::default()
                },
                IrClassMember {
                    name: "count()".into(),
                    is_static: true,
                    ..Default::default()
                },
            ],
        };
        for font_size in [10.0, 15.0, 28.0] {
            for line_height in [1.2, 1.5, 2.0] {
                let card = ClassCompartmentLayout::new(&meta, "Repository", font_size, line_height);
                let text: Vec<_> = card.rows.iter().map(|row| row.text.as_str()).collect();
                assert_eq!(
                    text,
                    [
                        "«interface»",
                        "Repository<T>",
                        "-items : List<T>",
                        "+load() : T",
                        "count()"
                    ]
                );
                assert!(card.rows[3].italic);
                assert!(card.rows[4].underline);
                for row in &card.rows {
                    let (top, bottom) = match row.kind {
                        ClassCompartmentRowKind::Name | ClassCompartmentRowKind::Stereotype => {
                            (0.0, card.header_height)
                        }
                        ClassCompartmentRowKind::Attribute => {
                            (card.header_height, card.separator_ys[1])
                        }
                        ClassCompartmentRowKind::Method => (card.separator_ys[1], card.height),
                    };
                    assert!(row.center_y - row.font_size * 0.5 > top);
                    assert!(row.center_y + row.font_size * 0.5 < bottom);
                }
                for adjacent in card.rows.windows(2) {
                    assert!(
                        adjacent[0].center_y + adjacent[0].font_size * 0.5
                            < adjacent[1].center_y - adjacent[1].font_size * 0.5
                    );
                }
            }
        }
    }

    #[test]
    fn class_cards_preserve_empty_compartments_and_sanitize_metrics() {
        use super::*;
        let meta = IrClassNodeMeta {
            generics: vec!["T".into()],
            ..Default::default()
        };
        let card = ClassCompartmentLayout::new(&meta, "Empty", 15.0, 1.5);
        assert_eq!(card.rows.len(), 1);
        assert_eq!(card.rows[0].text, "Empty<T>");
        assert!(card.header_height < card.separator_ys[1]);
        assert!(card.separator_ys[1] < card.height);
        assert_eq!(
            card,
            ClassCompartmentLayout::new(&meta, "Empty", f32::NAN, -1.0)
        );
    }

    #[test]
    fn class_cards_measure_author_font_sizes_before_positioning_rows() {
        use super::*;
        let meta = IrClassNodeMeta {
            stereotype: Some(ClassStereotype::Interface),
            attributes: vec![
                IrClassMember {
                    name: "identifier".into(),
                    ..Default::default()
                },
                IrClassMember {
                    name: "revision".into(),
                    ..Default::default()
                },
            ],
            methods: vec![IrClassMember {
                name: "save()".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        for declared in ["40px", "40", " 40 px "] {
            let card = ClassCompartmentLayout::with_font_size_override(
                &meta,
                "Repository",
                15.0,
                1.5,
                Some(declared),
            );
            assert!(card.rows.iter().all(|row| row.font_size == 40.0));
            for adjacent in card.rows.windows(2) {
                assert!(adjacent[0].center_y + 20.0 < adjacent[1].center_y - 20.0);
            }
            for row in &card.rows {
                let (top, bottom) = match row.kind {
                    ClassCompartmentRowKind::Stereotype | ClassCompartmentRowKind::Name => {
                        (0.0, card.header_height)
                    }
                    ClassCompartmentRowKind::Attribute => {
                        (card.header_height, card.separator_ys[1])
                    }
                    ClassCompartmentRowKind::Method => (card.separator_ys[1], card.height),
                };
                assert!(row.center_y - 20.0 > top);
                assert!(row.center_y + 20.0 < bottom);
            }
        }
        let default = ClassCompartmentLayout::new(&meta, "Repository", 15.0, 1.5);
        for invalid in ["NaN", "inf", "0", "-5px", "100000px", "big"] {
            assert_eq!(
                default,
                ClassCompartmentLayout::with_font_size_override(
                    &meta,
                    "Repository",
                    15.0,
                    1.5,
                    Some(invalid),
                )
            );
        }
    }

    #[test]
    fn readable_label_color_keeps_fixed_task_palettes_legible_in_both_themes() {
        let light = "#f1f5f9";
        let dark = "#0f172a";
        for fill in [
            "#fca5a5", "#fdba74", "#fde68a", "#bef264", "#86efac", "#93c5fd", "#94a3b8",
        ] {
            for (text, background) in [(light, dark), (dark, light)] {
                let actual = super::readable_label_color(fill, text, background);
                assert_eq!(actual, dark, "pastel {fill} requires dark text");
                let contrast = super::shape_color_contrast(
                    super::shape_color_luminance(super::mindmap::hex_rgb(fill).unwrap()),
                    super::shape_color_luminance(super::mindmap::hex_rgb(actual).unwrap()),
                );
                assert!(contrast >= 4.5, "{fill}/{actual}: {contrast}");
            }
        }
        assert_eq!(super::readable_label_color("#123", dark, light), light);
        assert_eq!(super::readable_label_color("#FFF", light, dark), dark);
    }

    #[test]
    fn readable_label_color_preserves_unknown_paints_and_ties() {
        for fill in [
            "none",
            "transparent",
            "var(--fill)",
            "#abcd",
            "#ffffffff",
            "#xxffff",
        ] {
            assert_eq!(super::readable_label_color(fill, "#fff", "#000"), "#fff");
        }
        assert_eq!(
            super::readable_label_color("#fff", "currentColor", "#000"),
            "currentColor"
        );
        assert_eq!(
            super::readable_label_color("#fff", "#eee", "var(--bg)"),
            "#eee"
        );
        assert_eq!(
            super::readable_label_color("#fff", "#123456", "#123456"),
            "#123456"
        );
    }

    #[test]
    fn shaped_label_regions_stay_inside_the_drawn_outlines() {
        use super::NodeShape;

        // Ray casting against the independently constructed outline also checks the star's
        // concave valleys; checking the outer bounding box would miss the original defect.
        let inside = |x: f32, y: f32, outline: &[(f32, f32)]| {
            let mut result = false;
            let mut previous = outline[outline.len() - 1];
            for &(px, py) in outline {
                if (py > y) != (previous.1 > y)
                    && x < (previous.0 - px) * (y - py) / (previous.1 - py) + px
                {
                    result = !result;
                }
                previous = (px, py);
            }
            result
        };
        for shape in [
            NodeShape::Triangle,
            NodeShape::FlippedTriangle,
            NodeShape::Pentagon,
            NodeShape::Star,
        ] {
            for (width, height) in [(280.0_f32, 80.0_f32), (80.0, 280.0), (160.0, 160.0)] {
                let outline = match shape {
                    NodeShape::Triangle => vec![(width / 2.0, 0.0), (width, height), (0.0, height)],
                    NodeShape::FlippedTriangle => {
                        vec![(0.0, 0.0), (width, 0.0), (width / 2.0, height)]
                    }
                    _ => {
                        let count = if shape == NodeShape::Star { 10 } else { 5 };
                        (0..count)
                            .map(|index| {
                                let radius = width.min(height) / 2.0
                                    * if shape == NodeShape::Star && index % 2 == 1 {
                                        0.4
                                    } else {
                                        1.0
                                    };
                                let angle = -std::f32::consts::FRAC_PI_2
                                    + index as f32 * std::f32::consts::TAU / count as f32;
                                (
                                    width / 2.0 + radius * angle.cos(),
                                    height / 2.0 + radius * angle.sin(),
                                )
                            })
                            .collect()
                    }
                };
                let region = shape.label_region(width, height).unwrap();
                for column in 0..=10 {
                    for row in 0..=10 {
                        let x = region.x + region.width * (0.001 + column as f32 * 0.0998);
                        let y = region.y + region.height * (0.001 + row as f32 * 0.0998);
                        assert!(
                            inside(x, y, &outline),
                            "{shape:?}: ({x}, {y}) outside {width}×{height}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn shaped_label_sizing_holds_the_complete_padded_content() {
        use super::NodeShape;

        for shape in [
            NodeShape::Triangle,
            NodeShape::FlippedTriangle,
            NodeShape::Pentagon,
            NodeShape::Star,
        ] {
            for (content_width, content_height) in [(180.0, 40.0), (60.0, 120.0)] {
                let (width, height) = shape
                    .label_container_dimensions(content_width, content_height)
                    .unwrap();
                let region = shape.label_region(width, height).unwrap();
                assert!(region.width + 0.001 >= content_width);
                assert!(region.height + 0.001 >= content_height);
                if matches!(shape, NodeShape::Pentagon | NodeShape::Star) {
                    assert_eq!(width, height);
                }
            }
            for value in [f32::NAN, f32::INFINITY, -1.0] {
                assert!(shape.label_region(value, 80.0).is_none());
                assert!(shape.label_container_dimensions(80.0, value).is_none());
            }
        }
        for shape in [NodeShape::Rect, NodeShape::Diamond, NodeShape::SmallCircle] {
            assert!(shape.label_region(200.0, 80.0).is_none());
            assert!(shape.label_container_dimensions(200.0, 80.0).is_none());
        }
    }

    /// The two slant constants must stay separate literals, and must keep the exact values the
    /// renderers had before adopting them.
    ///
    /// The `f64` one exists because `f64::from(0.15_f32)` is 0.15000000596…, not 0.15. Collapsing
    /// them into one constant plus a cast is the obvious "cleanup", and it would silently move
    /// every `f64`-drawn trapezoid and parallelogram off its current geometry. This test is here
    /// to make that cleanup fail loudly.
    #[test]
    fn slant_constants_match_the_literals_the_renderers_used() {
        assert_eq!(super::SLANTED_SHAPE_INSET_RATIO, 0.15_f32);
        assert_eq!(super::SLANTED_SHAPE_INSET_RATIO_F64, 0.15_f64);

        // The whole reason there are two: the cast is NOT the f64 literal.
        assert_ne!(
            f64::from(super::SLANTED_SHAPE_INSET_RATIO),
            super::SLANTED_SHAPE_INSET_RATIO_F64,
            "if these ever compare equal the cast is safe and this pair can be collapsed"
        );

        // Layout's derived inset is exactly half the slant, in f32.
        assert_eq!(
            super::NodeShape::Trapezoid.horizontal_outline_inset_ratio(),
            0.075_f32
        );
        assert_eq!(
            super::NodeShape::Triangle.horizontal_outline_inset_ratio(),
            0.25_f32
        );
        // Shapes that touch their box at the side midpoints must report no inset.
        for shape in [
            super::NodeShape::Rect,
            super::NodeShape::Circle,
            super::NodeShape::Diamond,
            super::NodeShape::Hexagon,
            super::NodeShape::Stadium,
        ] {
            assert_eq!(shape.horizontal_outline_inset_ratio(), 0.0, "{shape:?}");
        }
    }

    fn stable_u128_hash_two_pass_reference(domain: &str, parts: &[&str]) -> u128 {
        fn hash_half(salt: &str, domain: &str, parts: &[&str]) -> u64 {
            let mut hash = 0xcbf2_9ce4_8422_2325_u64;
            let mut update = |s: &str| {
                for &byte in s.as_bytes() {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x0100_0000_01b3);
                }
            };

            update(salt);
            update(domain);
            for part in parts {
                update(part);
            }
            hash
        }

        let upper = hash_half("upper", domain, parts);
        let lower = hash_half("lower", domain, parts);
        (u128::from(upper) << 64) | u128::from(lower)
    }

    #[test]
    fn stable_u128_hash_single_pass_matches_two_pass_reference() {
        let long_source = "flowchart LR\nnode_a[Alpha] --> node_b[Beta]\n".repeat(512);
        let cases = [
            ("", Vec::new()),
            ("trace", vec!["cli.render", ""]),
            (
                "decision",
                vec!["0", "fm.layout.guard", "1", "layout.guard"],
            ),
            (
                "trace",
                vec!["wasm.render", "stateDiagram-v2\nA --> B: café 💡"],
            ),
            ("trace", vec!["cli.validate", long_source.as_str()]),
        ];

        for (domain, parts) in cases {
            assert_eq!(
                super::stable_u128_hash(domain, &parts),
                stable_u128_hash_two_pass_reference(domain, &parts),
                "hash mismatch for domain={domain:?} parts={parts:?}"
            );
        }
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_stable_u128_hash_single_pass_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ROUNDS: usize = 9;
        const ITERATIONS: usize = 384;
        const LINES: usize = 1024;

        let source = (0..LINES)
            .map(|index| format!("node_{index}[Label {index}] --> node_{}\n", index + 1))
            .collect::<String>();
        let parts = ["cli.render", source.as_str()];

        let measure = |hasher: fn(&str, &[&str]) -> u128| {
            let mut digest = 0_u128;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                digest ^= black_box(hasher(black_box("trace"), black_box(&parts)));
                digest = digest.rotate_left(1);
            }
            (started.elapsed().as_nanos(), digest)
        };

        let expected = stable_u128_hash_two_pass_reference("trace", &parts);
        assert_eq!(super::stable_u128_hash("trace", &parts), expected);
        black_box(measure(stable_u128_hash_two_pass_reference));
        black_box(measure(super::stable_u128_hash));

        let mut two_pass_ns = Vec::with_capacity(ROUNDS);
        let mut single_pass_ns = Vec::with_capacity(ROUNDS);
        let mut proof_digest = 0_u128;
        for round in 0..ROUNDS {
            let ((baseline_ns, baseline_digest), (candidate_ns, candidate_digest)) =
                if round % 2 == 0 {
                    (
                        measure(stable_u128_hash_two_pass_reference),
                        measure(super::stable_u128_hash),
                    )
                } else {
                    let candidate = measure(super::stable_u128_hash);
                    let baseline = measure(stable_u128_hash_two_pass_reference);
                    (baseline, candidate)
                };
            assert_eq!(baseline_digest, candidate_digest);
            proof_digest ^= baseline_digest.rotate_left(round as u32);
            two_pass_ns.push(baseline_ns);
            single_pass_ns.push(candidate_ns);
        }

        two_pass_ns.sort_unstable();
        single_pass_ns.sort_unstable();
        let two_pass_median_ns = two_pass_ns[ROUNDS / 2];
        let single_pass_median_ns = single_pass_ns[ROUNDS / 2];
        let improvement_pct = (two_pass_median_ns as f64 - single_pass_median_ns as f64) * 100.0
            / two_pass_median_ns as f64;
        let speedup = two_pass_median_ns as f64 / single_pass_median_ns as f64;

        eprintln!(
            "PERF stable_u128_hash two_pass_ns={two_pass_ns:?} single_pass_ns={single_pass_ns:?} two_pass_median_ns={two_pass_median_ns} single_pass_median_ns={single_pass_median_ns} improvement_pct={improvement_pct:.3} speedup={speedup:.3}x parity=exact digest={proof_digest:032x} rounds={ROUNDS} iterations={ITERATIONS} lines={LINES} source_bytes={}",
            source.len()
        );
    }

    #[test]
    fn push_usize_decimal_matches_std_to_string() {
        // The digit-pair-table writer must be byte-identical to `n.to_string()` for every value.
        for n in 0usize..2000 {
            let mut s = String::new();
            super::push_usize_decimal(&mut s, n);
            assert_eq!(s, n.to_string(), "n={n}");
        }
        for &n in &[
            9999usize,
            10_000,
            12_345,
            99_999,
            100_000,
            1_234_567,
            usize::MAX,
        ] {
            let mut s = String::new();
            super::push_usize_decimal(&mut s, n);
            assert_eq!(s, n.to_string(), "n={n}");
        }
    }

    /// Reference implementation: the original collect-then-trim sanitizer, kept here so the streaming
    /// writer can be proven byte-identical to it.
    fn sanitize_reference(raw: &str) -> String {
        let mut out = String::new();
        let mut last_was_dash = false;
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch.to_ascii_lowercase());
                last_was_dash = false;
            } else if !last_was_dash && !out.is_empty() {
                out.push('-');
                last_was_dash = true;
            }
        }
        out.trim_matches('-').to_string()
    }

    #[test]
    fn streaming_sanitize_and_node_id_writer_are_byte_identical() {
        let cases = [
            "",
            "N5_3",
            "Node 12",
            "  leading",
            "trailing  ",
            "--dashes--",
            "a__b..c--d",
            "ALLCAPS",
            "mixedCASE_99",
            "!!!",
            "💡emoji_x",
            "a",
            "1",
            "_only_underscores_",
            "x-y-z",
        ];
        for raw in cases {
            // streaming fragment sanitizer == reference
            let streamed = super::sanitize_render_element_fragment(raw);
            assert_eq!(
                streamed,
                sanitize_reference(raw),
                "fragment sanitize diverged for {raw:?}"
            );
            // direct node-id writer == the String-building (no-variant) builder, for several indices
            for index in [0usize, 7, 42, 1000, 999_999] {
                let mut written = String::new();
                super::write_mermaid_node_element_id_into(&mut written, raw, index);
                let built = super::mermaid_node_element_id(raw, index);
                let with_variant_none =
                    super::mermaid_node_element_id_with_variant(raw, index, None);
                assert_eq!(
                    written, built,
                    "id writer != builder for ({raw:?}, {index})"
                );
                assert_eq!(
                    written, with_variant_none,
                    "id writer != variant(None) for ({raw:?}, {index})"
                );
            }
        }
    }

    use std::borrow::Cow;
    use std::collections::BTreeMap;

    use super::{
        ALLOWED_STYLE_PROPERTIES_REFERENCE, ArrowType, DECK_MANIFEST_SCHEMA_VERSION,
        DeckEdgeEndpoints, DeckManifest, DeckManifestCluster, DeckManifestEdge, DeckManifestNode,
        DeckManifestOptions, DeckManifestOverview, DeckManifestSlide, DeckManifestStep, DeckRect,
        DegradationContext, DegradationOperator, Diagnostic, DiagnosticCategory,
        DiagnosticSeverity, DiagramPalettePreset, DiagramType, EdgeMap, FragmentAlternative,
        FragmentKind, GanttDate, GanttExclude, GanttTickInterval, GraphDirection, IrActivation,
        IrAttributeKey, IrCluster, IrClusterId, IrDeck, IrDeckEdgePolicy, IrDeckOptions,
        IrDeckOverview, IrDeckReveal, IrDeckSlide, IrEdge, IrEdgeKind, IrEndpoint,
        IrEntityAttribute, IrGanttMeta, IrGanttSection, IrGanttTask, IrGraphCluster, IrGraphEdge,
        IrGraphNode, IrInlineStyle, IrLabel, IrLabelId, IrLifecycleEvent, IrNode, IrNodeId,
        IrNodeKind, IrParticipantGroup, IrPort, IrPortId, IrPortSideHint,
        IrSequenceAutonumberRange, IrSequenceFragment, IrSequenceMeta, IrSequenceNote, IrStyleDef,
        IrStyleRef, IrStyleTarget, IrSubgraph, IrSubgraphId, IrXyAxis, IrXyChartMeta, IrXySeries,
        IrXySeriesKind, LifecycleEventKind, MERMAID_SCHEMA_VERSION, MermaidBudgetLedger,
        MermaidConfig, MermaidDecisionWeight, MermaidDegradationPlan, MermaidDiagramIr,
        MermaidError, MermaidErrorCode, MermaidFallbackAction, MermaidFallbackPolicy,
        MermaidFidelity, MermaidGlyphMode, MermaidGuardReport, MermaidLayoutDecisionAlternative,
        MermaidLayoutDecisionLedger, MermaidLayoutDecisionRecord, MermaidLensBinding,
        MermaidLensEdit, MermaidLensEditResult, MermaidLensError, MermaidNativePressureSignals,
        MermaidParityLevel, MermaidPressureReport, MermaidPressureTier, MermaidQualityMode,
        MermaidSanitizeMode, MermaidSourceMap, MermaidSourceMapEntry, MermaidSourceMapKind,
        MermaidSupportLevel, MermaidTextRange, MermaidWarningCode, MermaidWasmPressureSignals,
        NodeMap, NodeSet, NodeShape, NotePosition, Position, Span, StructuredDiagnostic,
        apply_lens_edit, build_lens_bindings, capability_matrix,
        capability_readme_supported_diagram_types_markdown, capability_readme_surface_markdown,
        documented_diagram_types, family_parity_rows, feature_parity_parser_families_markdown,
        is_allowed_style_property, is_safe_link_target, mermaid_cluster_element_id,
        mermaid_edge_element_id, mermaid_layout_guard_observability, mermaid_node_element_id,
        parse_mermaid_js_config_value, parse_style_string, parse_style_string_with_rejections,
        resolve_span_text_range, sanitize_style_value, scale_budget, to_init_parse,
    };

    #[test]
    fn semantic_shape_styles_leave_other_families_and_neutral_processes_alone() {
        let accents = super::mindmap::DEFAULT_BRANCH_ACCENTS.map(String::from);
        for diagram_type in [
            DiagramType::State,
            DiagramType::Class,
            DiagramType::Er,
            DiagramType::Mindmap,
            DiagramType::C4Context,
        ] {
            assert!(
                super::semantic_shape_style(
                    diagram_type,
                    NodeShape::Diamond,
                    "#f8fafc",
                    "#7c8da5",
                    "#1e293b",
                    &accents,
                )
                .is_none()
            );
        }
        for shape in [
            NodeShape::Rect,
            NodeShape::Rounded,
            NodeShape::Subroutine,
            NodeShape::FilledCircle,
            NodeShape::HorizontalBar,
        ] {
            assert!(
                super::semantic_shape_style(
                    DiagramType::Flowchart,
                    shape,
                    "#f8fafc",
                    "#7c8da5",
                    "#1e293b",
                    &accents,
                )
                .is_none()
            );
        }
    }

    #[test]
    fn semantic_shape_styles_preserve_unmeasurable_author_paints() {
        let accents = super::mindmap::DEFAULT_BRANCH_ACCENTS.map(String::from);
        for (fill, stroke, text) in [
            ("navy", "#7c8da5", "#fff"),
            ("var(--surface)", "#7c8da5", "#1e293b"),
            ("#f8fafc", "currentColor", "#1e293b"),
            ("#f8fafc", "#7c8da5", "rgb(30, 41, 59)"),
            ("#é12", "#7c8da5", "#1e293b"),
            ("#ffffff00", "#7c8da5", "#1e293b"),
        ] {
            assert!(
                super::semantic_shape_style(
                    DiagramType::Flowchart,
                    NodeShape::Diamond,
                    fill,
                    stroke,
                    text,
                    &accents,
                )
                .is_none(),
                "unmeasurable custom paints must not be replaced: {fill}/{stroke}/{text}"
            );
        }
        let mut custom_accents = accents;
        custom_accents[4] = "var(--decision)".to_owned();
        assert!(
            super::semantic_shape_style(
                DiagramType::Flowchart,
                NodeShape::Diamond,
                "#f8fafc",
                "#7c8da5",
                "#1e293b",
                &custom_accents,
            )
            .is_none()
        );
    }

    #[test]
    fn semantic_shape_tint_recedes_when_text_contrast_needs_the_original_surface() {
        let accents = std::array::from_fn(|_| "#000000".to_owned());
        let style = super::semantic_shape_style(
            DiagramType::Flowchart,
            NodeShape::Diamond,
            "#fff",
            "#767676",
            "#767676",
            &accents,
        )
        .expect("readable base surface must remain usable");
        assert_eq!(style.fill, "#ffffff");
        assert!(
            super::semantic_shape_style(
                DiagramType::Flowchart,
                NodeShape::Diamond,
                "#777777",
                "#777777",
                "#777777",
                &accents,
            )
            .is_none(),
            "a low-contrast custom palette must not receive a misleading semantic restyle"
        );
    }

    #[test]
    fn sankey_colors_follow_source_categories_and_resolve_ports() {
        let accents = super::mindmap::DEFAULT_BRANCH_ACCENTS.map(String::from);
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sankey);
        ir.nodes = (0..10)
            .map(|index| IrNode {
                id: format!("category-{index}"),
                ..IrNode::default()
            })
            .collect();
        ir.ports.push(IrPort {
            node: IrNodeId(1),
            ..IrPort::default()
        });
        ir.edges = [
            IrEndpoint::Node(IrNodeId(0)),
            IrEndpoint::Node(IrNodeId(0)),
            IrEndpoint::Port(IrPortId(0)),
            IrEndpoint::Node(IrNodeId(8)),
        ]
        .map(|from| IrEdge {
            from,
            to: IrEndpoint::Node(IrNodeId(9)),
            ..IrEdge::default()
        })
        .to_vec();
        assert_eq!(
            super::sankey_edge_color(&ir, 0, &accents),
            Some(accents[0].as_str())
        );
        assert_eq!(
            super::sankey_edge_color(&ir, 1, &accents),
            Some(accents[0].as_str())
        );
        assert_eq!(
            super::sankey_edge_color(&ir, 2, &accents),
            Some(accents[1].as_str())
        );
        assert_eq!(
            super::sankey_edge_color(&ir, 3, &accents),
            Some(accents[0].as_str())
        );
        let first = super::sankey_node_style(&ir, 0, "#f8fafc", "#7c8da5", "#1e293b", &accents);
        let next = super::sankey_node_style(&ir, 1, "#f8fafc", "#7c8da5", "#1e293b", &accents);
        assert!(first.is_some());
        assert_ne!(first, next);
        assert_eq!(
            first,
            super::sankey_node_style(&ir, 8, "#f8fafc", "#7c8da5", "#1e293b", &accents)
        );
    }

    #[test]
    fn sankey_node_tints_keep_text_and_outlines_readable_on_light_and_dark_surfaces() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sankey);
        ir.nodes.resize_with(8, IrNode::default);
        let accents = super::mindmap::DEFAULT_BRANCH_ACCENTS.map(String::from);
        for (fill, stroke, text) in [
            ("#f8fafc", "#7c8da5", "#1e293b"),
            ("#1e293b", "#64748b", "#f8fafc"),
        ] {
            for index in 0..8 {
                let style = super::sankey_node_style(&ir, index, fill, stroke, text, &accents)
                    .expect("standard light and dark themes have readable category paints");
                let luminance = |paint: &str| {
                    super::shape_color_luminance(super::mindmap::hex_rgb(paint).unwrap())
                };
                assert!(
                    super::shape_color_contrast(luminance(text), luminance(&style.fill)) >= 4.5
                );
                assert!(
                    super::shape_color_contrast(luminance(&style.stroke), luminance(&style.fill))
                        >= 3.0
                );
            }
        }
    }

    #[test]
    fn sankey_colors_leave_other_families_and_invalid_endpoints_alone() {
        let accents = super::mindmap::DEFAULT_BRANCH_ACCENTS.map(String::from);
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sankey);
        ir.nodes.push(IrNode::default());
        ir.edges = [
            IrEndpoint::Unresolved,
            IrEndpoint::Node(IrNodeId(1)),
            IrEndpoint::Port(IrPortId(0)),
        ]
        .map(|from| IrEdge {
            from,
            ..IrEdge::default()
        })
        .to_vec();
        for index in 0..=ir.edges.len() {
            assert!(super::sankey_edge_color(&ir, index, &accents).is_none());
        }
        assert!(super::sankey_node_style(&ir, 1, "#fff", "#000", "#000", &accents).is_none());
        assert!(
            super::sankey_node_style(&ir, 0, "var(--surface)", "#000", "#000", &accents).is_none()
        );
        ir.edges[0].from = IrEndpoint::Node(IrNodeId(0));
        ir.diagram_type = DiagramType::Flowchart;
        assert!(super::sankey_edge_color(&ir, 0, &accents).is_none());
        assert!(super::sankey_node_style(&ir, 0, "#fff", "#000", "#000", &accents).is_none());
    }

    fn sample_span(line: u32, start_col: u32, end_col: u32) -> Span {
        Span::new(
            Position {
                line,
                col: start_col,
                byte: 0,
            },
            Position {
                line,
                col: end_col,
                byte: 0,
            },
        )
    }

    fn build_lens_bindings_repeated_line_starts_reference(
        source: &str,
        source_map: &MermaidSourceMap,
    ) -> Vec<MermaidLensBinding> {
        source_map
            .entries
            .iter()
            .map(|entry| {
                let text_range = resolve_span_text_range(source, entry.span);
                let snippet = text_range
                    .as_ref()
                    .and_then(|range| source.get(range.start_byte..range.end_byte))
                    .map(str::to_string);
                MermaidLensBinding {
                    kind: entry.kind,
                    index: entry.index,
                    element_id: entry.element_id.clone(),
                    source_id: entry.source_id.clone(),
                    span: entry.span,
                    text_range,
                    snippet,
                }
            })
            .collect()
    }

    #[test]
    fn creates_empty_ir() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        assert_eq!(ir.direction, GraphDirection::TB);
        assert_eq!(ir.nodes.len(), 0);
        assert_eq!(ir.edges.len(), 0);
        assert!(ir.graph.nodes.is_empty());
        assert!(ir.graph.edges.is_empty());
        assert!(ir.graph.clusters.is_empty());
        assert!(ir.graph.subgraphs.is_empty());
        assert_eq!(ir.diagnostics.len(), 0);
    }

    #[test]
    fn deckless_ir_omits_deck_from_its_serialized_contract() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let encoded = serde_json::to_string(&ir).expect("serialize deckless ir");
        let decoded: MermaidDiagramIr =
            serde_json::from_str(&encoded).expect("deserialize deckless ir");

        assert!(
            !encoded.contains("\"deck\""),
            "a deckless IR changed its serialized contract: {encoded}"
        );
        assert!(decoded.deck.is_none());
        assert_eq!(decoded, ir);
    }

    fn sample_deck_manifest() -> DeckManifest {
        let mut node_slide_index = BTreeMap::new();
        node_slide_index.insert(
            "fm-node-parser-3".to_string(),
            vec!["intro".to_string(), "layout".to_string()],
        );
        DeckManifest {
            schema_version: DECK_MANIFEST_SCHEMA_VERSION.to_string(),
            generator: "frankenmermaid".to_string(),
            diagram_type: DiagramType::Flowchart,
            title: Some("How it works".to_string()),
            view_box: DeckRect {
                x: 0.0,
                y: 0.0,
                width: 1892.4,
                height: 1104.0,
            },
            options: DeckManifestOptions {
                fit_margin: 140.0,
                ..DeckManifestOptions::default()
            },
            slides: vec![DeckManifestSlide {
                id: "intro".to_string(),
                title: "One shared IR".to_string(),
                caption: "every parser writes it".to_string(),
                notes: String::new(),
                bounds: DeckRect {
                    x: 40.0,
                    y: 262.5,
                    width: 612.2,
                    height: 341.0,
                },
                fit_margin: 140.0,
                zoom_max: 1.4,
                nodes: vec![
                    DeckManifestNode {
                        index: 0,
                        source_id: "src".to_string(),
                        element_id: mermaid_node_element_id("src", 0),
                        step: 0,
                        tooltip: None,
                    },
                    DeckManifestNode {
                        index: 3,
                        source_id: "parser".to_string(),
                        element_id: mermaid_node_element_id("parser", 3),
                        step: 1,
                        tooltip: Some("Never panics.".to_string()),
                    },
                ],
                edges: vec![DeckManifestEdge {
                    index: 2,
                    element_id: mermaid_edge_element_id(2),
                    step: 1,
                    touching: false,
                }],
                clusters: vec![DeckManifestCluster {
                    index: 0,
                    element_id: mermaid_cluster_element_id(0),
                    step: 0,
                    camera_contained: true,
                }],
                max_step: 1,
                steps: vec![DeckManifestStep {
                    step: 1,
                    element_ids: vec![
                        mermaid_node_element_id("parser", 3),
                        mermaid_edge_element_id(2),
                    ],
                }],
            }],
            overview: DeckManifestOverview::default(),
            node_slide_index,
            node_geometry: BTreeMap::from([
                (
                    mermaid_node_element_id("src", 0),
                    DeckRect {
                        x: 40.0,
                        y: 262.5,
                        width: 180.0,
                        height: 64.0,
                    },
                ),
                (
                    mermaid_node_element_id("parser", 3),
                    DeckRect {
                        x: 420.0,
                        y: 262.5,
                        width: 232.2,
                        height: 64.0,
                    },
                ),
            ]),
            edge_endpoints: BTreeMap::from([(
                mermaid_edge_element_id(2),
                DeckEdgeEndpoints {
                    from_element_id: mermaid_node_element_id("src", 0),
                    to_element_id: mermaid_node_element_id("parser", 3),
                },
            )]),
        }
    }

    /// Round-trip plus the element-id join contract: manifest ids come from the SAME fm-core
    /// functions the SVG renderer uses (bd-3f8ox).
    #[test]
    fn deck_manifest_roundtrip_and_element_id_join() {
        let manifest = sample_deck_manifest();
        let encoded = serde_json::to_string(&manifest).expect("serialize manifest");
        let decoded: DeckManifest = serde_json::from_str(&encoded).expect("deserialize manifest");
        assert_eq!(decoded, manifest);
        assert_eq!(manifest.slides[0].nodes[1].element_id, "fm-node-parser-3");
        assert_eq!(manifest.slides[0].edges[0].element_id, "fm-edge-2");
        assert_eq!(manifest.slides[0].clusters[0].element_id, "fm-cluster-0");
    }

    /// SCHEMA STABILITY (bd-3f8ox): the serialized field names ARE the external contract —
    /// third-party players build against them, and within 1.x changes must be additive only.
    /// A rename fails here as a red diff instead of shipping as a silent break.
    #[test]
    fn deck_manifest_field_names_are_the_frozen_contract() {
        let manifest = sample_deck_manifest();
        let value = serde_json::to_value(&manifest).expect("serialize manifest");
        let object = value.as_object().expect("manifest is an object");
        // serde_json::Value sorts object keys, so the frozen contract is the NAME SET
        // (declaration order is not part of the JSON contract). Expected lists are sorted.
        let top_level: Vec<&str> = object.keys().map(String::as_str).collect();
        assert_eq!(
            top_level,
            [
                "diagramType",
                "edgeEndpoints",
                "generator",
                "nodeGeometry",
                "nodeSlideIndex",
                "options",
                "overview",
                "schemaVersion",
                "slides",
                "title",
                "viewBox",
            ]
        );
        let slide = value["slides"][0].as_object().expect("slide is an object");
        let slide_keys: Vec<&str> = slide.keys().map(String::as_str).collect();
        assert_eq!(
            slide_keys,
            [
                "bounds",
                "caption",
                "clusters",
                "edges",
                "fitMargin",
                "id",
                "maxStep",
                "nodes",
                "steps",
                "title",
                "zoomMax",
            ]
        );
        assert_eq!(
            value["options"]
                .as_object()
                .expect("options object")
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["autoAdvanceMs", "dimOpacity", "fitMargin", "zoomMax"]
        );
        assert_eq!(
            value["slides"][0]["nodes"][1]
                .as_object()
                .expect("node object")
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["elementId", "index", "sourceId", "step", "tooltip"]
        );
        assert_eq!(
            value["slides"][0]["clusters"][0]
                .as_object()
                .expect("cluster object")
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["cameraContained", "elementId", "index", "step"]
        );
        assert_eq!(
            value["edgeEndpoints"]["fm-edge-2"]
                .as_object()
                .expect("edge endpoints object")
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["fromElementId", "toElementId"]
        );
        assert_eq!(manifest.schema_version, "1.1.0");
    }

    #[test]
    fn deck_ir_roundtrip_covers_every_reveal_and_edge_policy() {
        let deck = IrDeck {
            title: Some("Architecture tour".to_string()),
            options: IrDeckOptions {
                fit_margin: 175.0,
                zoom_max: 1.2,
                dim_opacity: 0.15,
                auto_advance_ms: 4_000,
            },
            tips: BTreeMap::from([
                ("parser".to_string(), "Turns text into IR".to_string()),
                ("renderer".to_string(), "Draws the final scene".to_string()),
            ]),
            slides: vec![
                IrDeckSlide {
                    id: "intro".to_string(),
                    title: "Introduction".to_string(),
                    caption: "The first scene".to_string(),
                    notes: Some("Ask which component owns the IR.".to_string()),
                    nodes: vec!["parser".to_string(), "renderer".to_string()],
                    reveal: IrDeckReveal::Groups(vec![
                        vec!["parser".to_string()],
                        vec!["renderer".to_string(), "cluster:render".to_string()],
                    ]),
                    edges: IrDeckEdgePolicy::Induced,
                    fit_margin: Some(125.0),
                    zoom_max: Some(1.1),
                    span: sample_span(2, 1, 42),
                },
                IrDeckSlide {
                    id: "auto".to_string(),
                    title: "Automatic reveals".to_string(),
                    caption: String::new(),
                    nodes: vec!["*".to_string()],
                    reveal: IrDeckReveal::Auto,
                    edges: IrDeckEdgePolicy::Touching,
                    ..IrDeckSlide::default()
                },
                IrDeckSlide {
                    id: "overview".to_string(),
                    title: "All at once".to_string(),
                    caption: String::new(),
                    nodes: Vec::new(),
                    reveal: IrDeckReveal::None,
                    edges: IrDeckEdgePolicy::None,
                    ..IrDeckSlide::default()
                },
            ],
            overview: IrDeckOverview {
                enabled: false,
                title: "Wrap-up".to_string(),
                caption: "A final caption".to_string(),
                tour: false,
            },
            span: sample_span(1, 1, 19),
        };

        let encoded = serde_json::to_string(&deck).expect("serialize deck");
        let decoded: IrDeck = serde_json::from_str(&encoded).expect("deserialize deck");

        assert_eq!(decoded, deck);
        assert!(encoded.contains("\"induced\""));
        assert!(encoded.contains("\"touching\""));
        assert!(encoded.contains("\"none\""));
        assert_eq!(IrDeckOptions::default().fit_margin, 150.0);
        assert_eq!(IrDeckOverview::default().title, "Overview");
    }

    #[test]
    fn arrow_type_string_mapping_is_stable() {
        assert_eq!(ArrowType::DottedArrow.as_str(), "-.->");
    }

    #[test]
    fn diagnostic_builder_pattern() {
        let diag = Diagnostic::error("Test error")
            .with_category(DiagnosticCategory::Parser)
            .with_span(Span::default())
            .with_suggestion("Try this instead")
            .with_expected(vec!["foo".to_string(), "bar".to_string()])
            .with_found("baz");

        assert_eq!(diag.severity, DiagnosticSeverity::Error);
        assert_eq!(diag.category, DiagnosticCategory::Parser);
        assert_eq!(diag.message, "Test error");
        assert!(diag.span.is_some());
        assert_eq!(diag.suggestion, Some("Try this instead".to_string()));
        assert_eq!(diag.expected, vec!["foo", "bar"]);
        assert_eq!(diag.found, Some("baz".to_string()));
    }

    #[test]
    fn diagnostic_severity_levels() {
        assert!(Diagnostic::error("e").is_error());
        assert!(!Diagnostic::error("e").is_warning());
        assert!(Diagnostic::warning("w").is_warning());
        assert!(!Diagnostic::warning("w").is_error());
    }

    #[test]
    fn layout_decision_ledger_serializes_to_jsonl() {
        let (_cx, observability) = mermaid_layout_guard_observability(
            "cli.validate",
            "flowchart LR\nA-->B",
            "sugiyama",
            42,
        );
        let ledger = MermaidLayoutDecisionLedger {
            entries: vec![MermaidLayoutDecisionRecord {
                kind: "layout_decision".to_string(),
                trace_id: observability.trace_id,
                decision_id: observability.decision_id,
                policy_id: observability.policy_id,
                schema_version: observability.schema_version,
                requested_algorithm: "auto".to_string(),
                selected_algorithm: "sugiyama".to_string(),
                capability_unavailable: false,
                decision_mode: "expected_loss_general_graph_v1".to_string(),
                dispatch_reason: "auto_selected_for_flowchart".to_string(),
                guard_reason: "within_budget".to_string(),
                fallback_applied: false,
                confidence_permille: 820,
                selected_expected_loss_permille: 140,
                node_count: 2,
                edge_count: 1,
                crossing_count: 0,
                reversed_edges: 0,
                estimated_layout_time_ms: 12,
                estimated_layout_iterations: 3,
                estimated_route_ops: 8,
                pressure_source: super::MermaidPressureSource::Native,
                pressure_tier: MermaidPressureTier::Nominal,
                budget_total_ms: 250,
                budget_exhausted: false,
                state_posterior: vec![
                    MermaidDecisionWeight {
                        key: "tree_like".to_string(),
                        value_permille: 120,
                    },
                    MermaidDecisionWeight {
                        key: "dense_graph".to_string(),
                        value_permille: 80,
                    },
                    MermaidDecisionWeight {
                        key: "layered_general".to_string(),
                        value_permille: 800,
                    },
                ],
                expected_loss: vec![
                    MermaidDecisionWeight {
                        key: "sugiyama".to_string(),
                        value_permille: 140,
                    },
                    MermaidDecisionWeight {
                        key: "tree".to_string(),
                        value_permille: 500,
                    },
                    MermaidDecisionWeight {
                        key: "force".to_string(),
                        value_permille: 620,
                    },
                ],
                alternatives: vec![MermaidLayoutDecisionAlternative {
                    algorithm: "sugiyama".to_string(),
                    selected: true,
                    available_for_diagram: true,
                    note: Some("selected via auto_selected_for_flowchart".to_string()),
                }],
                notes: vec!["auto_selected_for_flowchart".to_string()],
            }],
        };

        let jsonl = ledger.to_jsonl().expect("ledger should serialize");
        assert!(jsonl.contains("\"kind\":\"layout_decision\""));
        assert!(jsonl.contains("\"selected_algorithm\":\"sugiyama\""));
        assert!(jsonl.contains("\"confidence_permille\":820"));
        assert!(!ledger.is_empty());
    }

    #[test]
    fn ir_diagnostic_helpers() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        assert!(!ir.has_errors());
        assert!(!ir.has_warnings());

        ir.add_diagnostic(Diagnostic::warning("a warning"));
        assert!(!ir.has_errors());
        assert!(ir.has_warnings());

        ir.add_diagnostic(Diagnostic::error("an error"));
        assert!(ir.has_errors());

        let counts = ir.diagnostic_counts();
        assert_eq!(counts.warnings, 1);
        assert_eq!(counts.errors, 1);
        assert_eq!(counts.total(), 2);
    }

    #[test]
    fn ir_diagnostic_filtering() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.add_diagnostic(Diagnostic::warning("w1").with_category(DiagnosticCategory::Parser));
        ir.add_diagnostic(Diagnostic::warning("w2").with_category(DiagnosticCategory::Semantic));
        ir.add_diagnostic(Diagnostic::error("e1").with_category(DiagnosticCategory::Parser));

        let parser_diags = ir.diagnostics_by_category(DiagnosticCategory::Parser);
        assert_eq!(parser_diags.len(), 2);

        let warnings = ir.diagnostics_by_severity(DiagnosticSeverity::Warning);
        assert_eq!(warnings.len(), 2);
    }

    #[test]
    fn typescript_declarations_cover_every_schema_property_and_stay_deterministic() {
        let first = super::config_typescript_declarations();
        assert_eq!(
            first,
            super::config_typescript_declarations(),
            "generated TS must be deterministic"
        );
        let schema = super::mermaid_config_schema();

        fn assert_covered(ts: &str, schema: &serde_json::Value, prefix: &str) {
            let properties = schema["properties"].as_object().expect("object properties");
            for (key, property) in properties {
                let dotted = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                let leaf = dotted.rsplit('.').next().unwrap();
                assert!(
                    ts.contains(&format!("  {leaf}?: ")),
                    "TS surface is missing {dotted}: regenerate docs/generated/mermaid-config.d.ts"
                );
                if property["type"] == "object" && property["properties"].as_object().is_some() {
                    assert_covered(ts, property, &dotted);
                }
            }
        }
        assert_covered(&first, &schema, "");

        assert!(
            first.contains("\"lr\" | \"rl\" | \"tb\" | \"td\" | \"bt\""),
            "schema enums must surface as string-literal unions"
        );
        assert!(first.contains("export interface FlowchartConfig {"));
        assert!(first.contains("export type InitDirective = string;"));
    }

    #[test]
    fn reference_markdown_covers_every_schema_property_and_stays_deterministic() {
        let first = super::config_reference_markdown();
        assert_eq!(
            first,
            super::config_reference_markdown(),
            "generated reference must be deterministic"
        );
        let schema = super::mermaid_config_schema();

        fn assert_covered(md: &str, schema: &serde_json::Value, prefix: &str) {
            let properties = schema["properties"].as_object().expect("object properties");
            for (key, property) in properties {
                let dotted = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                assert!(
                    md.contains(&format!("| `{dotted}` |")),
                    "reference markdown is missing {dotted}: regenerate docs/generated/CONFIG_REFERENCE.md"
                );
                if property["type"] == "object" && property["properties"].as_object().is_some() {
                    assert_covered(md, property, &dotted);
                }
            }
        }
        assert_covered(&first, &schema, "");
        assert!(first.contains("## Directive forms"));
    }

    #[test]
    fn validation_walks_its_key_contract_from_the_schema() {
        // Both directions of the binding: every schema-declared section key is accepted...
        let schema = super::mermaid_config_schema();
        let properties = schema["properties"].as_object().unwrap();
        for (section, section_schema) in properties {
            let Some(section_properties) = section_schema["properties"].as_object() else {
                continue;
            };
            // Placeholder values are TYPE-VALID, derived from the schema itself: the probe
            // asserts the KEY contract (every declared key is accepted), so a null would
            // conflate key acceptance with value-type rejection.
            fn placeholder(property: &serde_json::Value) -> serde_json::Value {
                if let Some(variants) = property["enum"].as_array() {
                    return variants.first().cloned().unwrap_or(serde_json::Value::Null);
                }
                match property["type"].as_str() {
                    Some("string") => serde_json::json!(""),
                    Some("number") => serde_json::json!(0),
                    Some("boolean") => serde_json::json!(false),
                    Some("object") => serde_json::json!({}),
                    _ => serde_json::Value::Null,
                }
            }
            let section_keys: Vec<String> = section_properties
                .iter()
                .map(|(k, property)| format!("\"{k}\": {}", placeholder(property)))
                .collect();
            let probe = format!("{{ \"{section}\": {{ {} }} }}", section_keys.join(", "));
            let parsed: serde_json::Value = serde_json::from_str(&probe).unwrap();
            let validated = super::validate_mermaid_config_value(&parsed);
            assert!(
                validated.is_valid(),
                "schema-declared {section} keys must validate: {:?} / probe {probe}",
                validated.errors
            );
        }
        // ...and an unknown key at any depth is refused with the dotted key named.
        let unknown_root = super::validate_mermaid_config_value(&json!({ "logLevel": 3 }));
        assert_eq!(unknown_root.errors[0].field, "logLevel");
        let unknown_nested = super::validate_mermaid_config_value(&json!({
            "flowchart": { "diagramPadding": 8 }
        }));
        assert_eq!(unknown_nested.errors[0].field, "flowchart.diagramPadding");
    }

    #[test]
    fn validation_accepts_declared_enum_variants_case_insensitively_from_the_schema() {
        let schema = super::mermaid_config_schema();
        for (field, variants) in super::schema_enums(&schema, "") {
            for variant in variants {
                let spelling = variant
                    .as_str()
                    .expect("enum variants are strings")
                    .to_uppercase();
                let value = match field.split_once('.') {
                    Some((section, key)) => json!({ section: { key: spelling } }),
                    None => json!({ field.clone(): spelling }),
                };
                let validated = super::validate_mermaid_config_value(&value);
                assert!(
                    validated.is_valid(),
                    "{field} must accept {spelling:?}: {:?}",
                    validated.errors
                );
            }
            // And an undeclared spelling is refused with a remediation hint.
            let bad = match field.split_once('.') {
                Some((section, key)) => json!({ section: { key: "diagonal" } }),
                None => json!({ field.clone(): "diagonal" }),
            };
            let validated = super::validate_mermaid_config_value(&bad);
            assert!(!validated.is_valid(), "{field} must refuse \"diagonal\"");
            assert!(
                validated.errors[0].message.contains("case-insensitive"),
                "the refusal must carry the remediation hint"
            );
        }
    }

    #[test]
    fn mermaid_js_config_adapter_maps_common_fields() {
        let parsed = parse_mermaid_js_config_value(&json!({
            "theme": "dark",
            "themeVariables": {
                "primaryColor": "#ffffff",
                "lineColor": 12
            },
            "flowchart": {
                "direction": "RL",
                "curve": "basis"
            },
            "sequence": {
                "mirrorActors": true,
                "showSequenceNumbers": true
            },
            "securityLevel": "loose"
        }));

        assert!(
            parsed.errors.is_empty(),
            "unexpected errors: {:?}",
            parsed.errors
        );
        assert_eq!(parsed.config.theme.as_deref(), Some("dark"));
        assert_eq!(
            parsed
                .config
                .theme_variables
                .get("primaryColor")
                .map(String::as_str),
            Some("#ffffff")
        );
        assert_eq!(
            parsed
                .config
                .theme_variables
                .get("lineColor")
                .map(String::as_str),
            Some("12")
        );
        assert_eq!(parsed.config.flowchart_direction, Some(GraphDirection::RL));
        assert_eq!(parsed.config.flowchart_curve.as_deref(), Some("basis"));
        assert_eq!(parsed.config.sequence_mirror_actors, Some(true));
        assert_eq!(parsed.config.sequence_show_sequence_numbers, Some(true));
        assert_eq!(parsed.config.sanitize_mode, MermaidSanitizeMode::Lenient);
    }

    #[test]
    fn class_namespace_config_is_validated_and_projected() {
        for enabled in [false, true] {
            let value = json!({ "class": { "hierarchicalNamespaces": enabled } });
            assert!(super::validate_mermaid_config_value(&value).is_valid());
            let parsed = to_init_parse(parse_mermaid_js_config_value(&value));
            assert!(parsed.warnings.is_empty());
            assert!(parsed.errors.is_empty());
            assert_eq!(parsed.config.class_hierarchical_namespaces, Some(enabled));
            let serialized = serde_json::to_value(&parsed.config).unwrap();
            let decoded: super::MermaidInitConfig = serde_json::from_value(serialized).unwrap();
            assert_eq!(decoded.class_hierarchical_namespaces, Some(enabled));
        }

        for value in [json!("false"), json!(0), json!(null)] {
            let config = json!({ "class": { "hierarchicalNamespaces": value } });
            let parsed = parse_mermaid_js_config_value(&config);
            assert_eq!(parsed.config.class_hierarchical_namespaces, None);
            assert_eq!(parsed.errors.len(), 1);
            assert_eq!(parsed.errors[0].field, "class.hierarchicalNamespaces");
            assert!(!super::validate_mermaid_config_value(&config).is_valid());
        }
        let invalid_group = super::validate_mermaid_config_value(&json!({ "class": false }));
        assert_eq!(invalid_group.errors[0].field, "class");
        let unknown = super::validate_mermaid_config_value(&json!({
            "class": { "hierarchicalNamespace": false }
        }));
        assert_eq!(unknown.errors[0].field, "class.hierarchicalNamespace");
        let default = serde_json::to_value(super::MermaidInitConfig::default()).unwrap();
        assert!(default.get("class_hierarchical_namespaces").is_none());
    }

    #[test]
    fn mermaid_js_config_adapter_reports_unknown_and_type_issues() {
        let parsed = parse_mermaid_js_config_value(&json!({
            "theme": 42,
            "flowchart": "not-an-object",
            "sequence": { "mirrorActors": "yes", "showSequenceNumbers": "yes" },
            "unknownKey": true
        }));

        assert!(!parsed.errors.is_empty());
        assert!(parsed.errors.iter().any(|e| e.field == "theme"));
        assert!(parsed.errors.iter().any(|e| e.field == "flowchart"));
        assert!(
            parsed
                .errors
                .iter()
                .any(|e| e.field == "sequence.mirrorActors")
        );
        assert!(
            parsed
                .errors
                .iter()
                .any(|e| e.field == "sequence.showSequenceNumbers")
        );
        assert!(
            parsed
                .warnings
                .iter()
                .any(|w| w.message.contains("unknownKey"))
        );
    }

    #[test]
    fn strict_config_validation_rejects_unknown_nested_keys() {
        let validated = super::validate_mermaid_config_value(&json!({
            "theme": "dark",
            "flowchart": {
                "direction": "LR",
                "nodeSpacng": 24
            }
        }));

        assert_eq!(
            validated.schema_version,
            super::MERMAID_CONFIG_SCHEMA_VERSION
        );
        assert!(validated.errors.iter().any(|error| {
            error.field == "flowchart.nodeSpacng"
                && error.message.contains("not supported by config schema")
        }));
        assert!(
            !validated.is_valid(),
            "a misspelled nested key must not be silently accepted"
        );
    }

    #[test]
    fn strict_config_schema_matches_the_runtime_contract() {
        let schema = super::mermaid_config_schema();
        assert_eq!(
            schema["$id"],
            "https://frankenmermaid.dev/schema/mermaid-config/1.0.0"
        );
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            schema["properties"]["sequence"]["additionalProperties"],
            false
        );
        assert!(
            schema["$defs"]["initDirective"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("%%{init:"))
        );

        let validated = super::validate_mermaid_config_value(&json!({
            "theme": "dark",
            "themeVariables": { "primaryColor": "#111" },
            "flowchart": { "rankDir": "rl", "nodeSpacing": 12 },
            "sequence": { "mirrorActors": true },
            "gantt": { "topAxis": false },
            "securityLevel": "loose"
        }));
        assert!(
            validated.is_valid(),
            "unexpected errors: {:?}",
            validated.errors
        );
    }

    #[test]
    fn xy_bar_label_flags_accept_booleans_and_diagnose_each_bad_field() {
        for key in ["showDataLabel", "showDataLabelOutsideBar"] {
            let invalid = json!({ "xyChart": { key: "true" } });
            let error = super::validate_mermaid_config_value(&invalid).errors;
            assert_eq!(error.len(), 1);
            assert_eq!(error[0].field, format!("xyChart.{key}"));
        }
        let config = json!({
            "xyChart": { "showDataLabel": false, "showDataLabelOutsideBar": true }
        });
        assert!(super::validate_mermaid_config_value(&config).is_valid());
        let parsed = to_init_parse(parse_mermaid_js_config_value(&config));
        assert_eq!(parsed.config.xy_show_data_label, Some(false));
        assert_eq!(parsed.config.xy_show_data_label_outside_bar, Some(true));
    }

    #[test]
    fn mermaid_js_config_can_be_projected_to_init_parse() {
        let parsed = parse_mermaid_js_config_value(&json!({
            "theme": "corporate",
            "themeVariables": { "primaryColor": "#0ff" },
            "flowchart": { "rankDir": "LR", "curve": "linear" },
            "sequence": { "mirrorActors": false, "showSequenceNumbers": true },
            "securityLevel": "loose"
        }));
        let init_parse = to_init_parse(parsed);

        assert!(init_parse.errors.is_empty());
        assert_eq!(init_parse.config.theme.as_deref(), Some("corporate"));
        assert_eq!(
            init_parse
                .config
                .theme_variables
                .get("primaryColor")
                .map(String::as_str),
            Some("#0ff")
        );
        assert_eq!(
            init_parse.config.flowchart_direction,
            Some(GraphDirection::LR)
        );
        assert_eq!(init_parse.config.flowchart_curve.as_deref(), Some("linear"));
        assert_eq!(init_parse.config.sequence_mirror_actors, Some(false));
        assert_eq!(init_parse.config.sequence_show_sequence_numbers, Some(true));
        assert_eq!(
            init_parse.config.sanitize_mode,
            MermaidSanitizeMode::Lenient
        );
    }

    #[test]
    fn structured_diagnostic_from_warning_preserves_span_and_code() {
        let warning = super::MermaidWarning {
            code: super::MermaidWarningCode::UnsupportedFeature,
            message: "unsupported directive".to_string(),
            span: Span::at_line(3, 10),
        };

        let structured = StructuredDiagnostic::from_warning(&warning);
        assert_eq!(
            structured.error_code,
            "mermaid/warn/unsupported-feature".to_string()
        );
        assert_eq!(structured.severity, "warning".to_string());
        assert_eq!(structured.source_line, Some(3));
        assert_eq!(structured.source_column, Some(1));
    }

    #[test]
    fn structured_diagnostic_from_error_maps_expected_to_hint() {
        let parse_error = super::MermaidError::Parse {
            message: "unexpected token".to_string(),
            span: Span::at_line(5, 4),
            expected: vec!["node id".to_string(), "arrow".to_string()],
        };
        let structured = StructuredDiagnostic::from_error(&parse_error);
        assert_eq!(structured.error_code, "mermaid/error/parse".to_string());
        assert_eq!(structured.severity, "error".to_string());
        assert!(
            structured
                .remediation_hint
                .as_deref()
                .is_some_and(|hint| hint.contains("Expected one of"))
        );
    }

    #[test]
    fn structured_diagnostic_rank_orders_by_severity() {
        let hint = StructuredDiagnostic {
            severity: "hint".to_string(),
            ..Default::default()
        };
        let warning = StructuredDiagnostic {
            severity: "warning".to_string(),
            ..Default::default()
        };
        let error = StructuredDiagnostic {
            severity: "error".to_string(),
            ..Default::default()
        };

        assert!(hint.severity_rank() < warning.severity_rank());
        assert!(warning.severity_rank() < error.severity_rank());
    }

    #[test]
    fn span_helpers_build_expected_positions() {
        let span = sample_span(7, 3, 11);
        assert_eq!(span.start.line, 7);
        assert_eq!(span.start.col, 3);
        assert_eq!(span.end.col, 11);

        let line_span = Span::at_line(9, 0);
        assert_eq!(line_span.start.line, 9);
        assert_eq!(line_span.start.col, 1);
        assert_eq!(line_span.end.col, 1);
    }

    #[test]
    fn resolve_span_text_range_maps_line_columns_to_byte_offsets() {
        let source = "flowchart LR\nA-->B\n";
        let range = resolve_span_text_range(source, sample_span(2, 1, 5)).expect("range");
        assert_eq!(&source[range.start_byte..range.end_byte], "A-->B");
    }

    #[test]
    fn build_lens_bindings_captures_snippets_from_source_map_entries() {
        let source = "flowchart LR\nA-->B\n";
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries: vec![
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Node,
                    index: 0,
                    element_id: "fm-node-a-0".to_string(),
                    source_id: Some("A".to_string()),
                    span: sample_span(2, 1, 1),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Edge,
                    index: 0,
                    element_id: "fm-edge-0".to_string(),
                    source_id: None,
                    span: sample_span(2, 1, 5),
                },
            ],
        };

        let bindings = build_lens_bindings(source, &source_map);
        assert_eq!(bindings[0].snippet.as_deref(), Some("A"));
        assert_eq!(bindings[1].snippet.as_deref(), Some("A-->B"));
    }

    #[test]
    fn source_map_reserved_capacity_preserves_filtering_and_order() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            span_primary: Span::at_line(2, 1),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "unknown".to_string(),
            ..IrNode::default()
        });
        ir.edges.push(IrEdge {
            span: Span::at_line(2, 5),
            ..IrEdge::default()
        });
        ir.clusters.push(IrCluster {
            id: IrClusterId(7),
            span: Span::at_line(3, 8),
            ..IrCluster::default()
        });

        assert_eq!(ir.source_map(), ir.source_map_with_entry_capacity(0));
    }

    fn source_line_starts_char_reference(source: &str) -> Vec<usize> {
        let mut starts = vec![0];
        for (index, ch) in source.char_indices() {
            if ch == '\n' {
                starts.push(index + ch.len_utf8());
            }
        }
        starts
    }

    fn byte_index_for_line_col_char_reference(
        source: &str,
        line_starts: &[usize],
        line: usize,
        col: usize,
    ) -> Option<usize> {
        if line == 0 || col == 0 {
            return None;
        }

        let line_start = *line_starts.get(line - 1)?;
        let mut line_end = line_starts.get(line).copied().unwrap_or(source.len());
        if source.as_bytes().get(line_end.wrapping_sub(1)) == Some(&b'\n') {
            line_end -= 1;
        }
        if source.as_bytes().get(line_end.wrapping_sub(1)) == Some(&b'\r') {
            line_end -= 1;
        }

        let line_slice = source.get(line_start..line_end)?;
        let mut current_col = 1;
        for (offset, _) in line_slice.char_indices() {
            if current_col == col {
                return Some(line_start + offset);
            }
            current_col += 1;
        }

        (current_col == col).then_some(line_end)
    }

    fn resolve_span_text_range_indexed_reference(
        source: &str,
        span: Span,
    ) -> Option<MermaidTextRange> {
        if span.is_unknown() {
            return None;
        }
        if span.end.byte > span.start.byte {
            return Some(MermaidTextRange {
                start_byte: span.start.byte as usize,
                end_byte: span.end.byte as usize,
            });
        }

        let line_starts = super::source_line_starts(source);
        let start_byte = super::byte_index_for_line_col(
            source,
            &line_starts,
            span.start.line as usize,
            span.start.col as usize,
        )?;
        let end_byte = super::byte_index_for_line_col(
            source,
            &line_starts,
            span.end.line as usize,
            span.end.col as usize + 1,
        )?;
        (end_byte >= start_byte).then_some(MermaidTextRange {
            start_byte,
            end_byte,
        })
    }

    #[test]
    fn memchr_line_starts_match_char_reference() {
        let cases = [
            "",
            "one line",
            "\n",
            "\n\n",
            "alpha\nbeta",
            "alpha\nbeta\n",
            "alpha\r\nbeta\r\n",
            "東京\nα-->β\n🙂 end",
            "mixed\r\n東京\n\r\nlast\n",
        ];

        for source in cases {
            assert_eq!(
                super::source_line_starts(source),
                source_line_starts_char_reference(source),
                "source={source:?}"
            );
        }
    }

    #[test]
    fn ascii_prefix_column_indexes_match_char_reference() {
        let cases = [
            "",
            "\n",
            "abc",
            "abc\n",
            "abc\r\n",
            "αβ",
            "abcαdef",
            "αabc",
            "a🙂b\r\n東京\nlast",
            "ascii first\r\nα then ascii\n\r\n",
        ];

        for source in cases {
            let line_starts = super::source_line_starts(source);
            for line in 0..=line_starts.len() + 1 {
                for col in 0..=16 {
                    assert_eq!(
                        super::byte_index_for_line_col(source, &line_starts, line, col),
                        byte_index_for_line_col_char_reference(source, &line_starts, line, col),
                        "source={source:?} line={line} col={col}"
                    );
                }
            }
        }
    }

    #[test]
    fn single_line_span_resolution_matches_indexed_reference() {
        let direct_bytes = Span::new(
            Position {
                line: 99,
                col: 99,
                byte: 1,
            },
            Position {
                line: 99,
                col: 99,
                byte: 3,
            },
        );
        let multi_line = Span::new(
            Position {
                line: 1,
                col: 1,
                byte: 0,
            },
            Position {
                line: 2,
                col: 2,
                byte: 0,
            },
        );
        let spans = [
            Span::default(),
            sample_span(1, 0, 1),
            sample_span(1, 1, 1),
            sample_span(1, 1, 8),
            sample_span(2, 1, 1),
            sample_span(2, 1, 4),
            sample_span(3, 1, 8),
            sample_span(4, 1, 1),
            multi_line,
            direct_bytes,
        ];
        let sources = [
            "",
            "\n",
            "head\nbody\n",
            "head\r\nbody\r\n",
            "head\r\nαβ🙂\r\nlast\n",
            "東京\nabcαdef\n\r\n",
        ];

        for source in sources {
            for span in spans {
                assert_eq!(
                    resolve_span_text_range(source, span),
                    resolve_span_text_range_indexed_reference(source, span),
                    "source={source:?} span={span:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_single_line_span_without_index_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const LINES: usize = 256;
        const ITERATIONS: usize = 4_096;
        const ROUNDS: usize = 9;

        type SpanResolver = fn(&str, Span) -> Option<MermaidTextRange>;

        fn measure(source: &str, span: Span, resolver: SpanResolver) -> (u128, u64) {
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                let range = resolver(black_box(source), black_box(span))
                    .expect("benchmark span should resolve");
                for value in [range.start_byte, range.end_byte] {
                    digest ^= value as u64;
                    digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                }
                black_box(range);
            }
            (started.elapsed().as_nanos(), digest)
        }

        let mut source = String::from("flowchart LR\r\n");
        let mut last_end_col = 0;
        for index in 0..LINES {
            let line = format!("N{index:03} --> N{:03}: label-{index:03}\r\n", index + 1);
            last_end_col = line.trim_end().chars().count();
            source.push_str(&line);
        }
        let span = sample_span(
            u32::try_from(LINES + 1).expect("small corpus"),
            1,
            u32::try_from(last_end_col).expect("short line"),
        );
        assert_eq!(
            resolve_span_text_range(&source, span),
            resolve_span_text_range_indexed_reference(&source, span)
        );

        let mut indexed_ns = Vec::with_capacity(ROUNDS);
        let mut direct_ns = Vec::with_capacity(ROUNDS);
        let mut proof_digest = 0_u64;
        for round in 0..ROUNDS {
            let (indexed, direct) = if round % 2 == 0 {
                (
                    measure(&source, span, resolve_span_text_range_indexed_reference),
                    measure(&source, span, resolve_span_text_range),
                )
            } else {
                let direct = measure(&source, span, resolve_span_text_range);
                let indexed = measure(&source, span, resolve_span_text_range_indexed_reference);
                (indexed, direct)
            };
            assert_eq!(indexed.1, direct.1);
            proof_digest = direct.1;
            indexed_ns.push(indexed.0);
            direct_ns.push(direct.0);
        }

        indexed_ns.sort_unstable();
        direct_ns.sort_unstable();
        let indexed_median_ns = indexed_ns[ROUNDS / 2];
        let direct_median_ns = direct_ns[ROUNDS / 2];
        let improvement_pct =
            (indexed_median_ns as f64 - direct_median_ns as f64) * 100.0 / indexed_median_ns as f64;
        let speedup = indexed_median_ns as f64 / direct_median_ns as f64;
        println!(
            "PERF single_line_span indexed_ns={indexed_ns:?} direct_ns={direct_ns:?} indexed_median_ns={indexed_median_ns} direct_median_ns={direct_median_ns} improvement_pct={improvement_pct:.3} speedup={speedup:.3}x parity=exact digest={proof_digest:016x} rounds={ROUNDS} iterations={ITERATIONS} lines={LINES} source_bytes={}",
            source.len()
        );
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_ascii_prefix_column_index_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const LINES: usize = 256;
        const ITERATIONS: usize = 1_024;
        const ROUNDS: usize = 9;

        type ColumnIndexer = fn(&str, &[usize], usize, usize) -> Option<usize>;

        fn measure(
            source: &str,
            line_starts: &[usize],
            end_columns: &[usize],
            indexer: ColumnIndexer,
        ) -> (u128, u64) {
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                for (index, &end_column) in end_columns.iter().enumerate() {
                    let line = index + 2;
                    for column in [1, end_column] {
                        let byte = indexer(
                            black_box(source),
                            black_box(line_starts),
                            black_box(line),
                            black_box(column),
                        )
                        .expect("benchmark column should resolve");
                        digest ^= byte as u64;
                        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                }
            }
            (started.elapsed().as_nanos(), digest)
        }

        let mut source = String::from("flowchart LR\r\n");
        let mut end_columns = Vec::with_capacity(LINES);
        for index in 0..LINES {
            let line = format!("N{index:03} --> N{:03}: label-{index:03}\r\n", index + 1);
            end_columns.push(line.trim_end().chars().count() + 1);
            source.push_str(&line);
        }
        let line_starts = super::source_line_starts(&source);

        let mut char_ns = Vec::with_capacity(ROUNDS);
        let mut ascii_ns = Vec::with_capacity(ROUNDS);
        let mut proof_digest = 0_u64;
        for round in 0..ROUNDS {
            let (char_scan, ascii_prefix) = if round % 2 == 0 {
                (
                    measure(
                        &source,
                        &line_starts,
                        &end_columns,
                        byte_index_for_line_col_char_reference,
                    ),
                    measure(
                        &source,
                        &line_starts,
                        &end_columns,
                        super::byte_index_for_line_col,
                    ),
                )
            } else {
                let ascii_prefix = measure(
                    &source,
                    &line_starts,
                    &end_columns,
                    super::byte_index_for_line_col,
                );
                let char_scan = measure(
                    &source,
                    &line_starts,
                    &end_columns,
                    byte_index_for_line_col_char_reference,
                );
                (char_scan, ascii_prefix)
            };
            assert_eq!(char_scan.1, ascii_prefix.1);
            proof_digest = ascii_prefix.1;
            char_ns.push(char_scan.0);
            ascii_ns.push(ascii_prefix.0);
        }

        char_ns.sort_unstable();
        ascii_ns.sort_unstable();
        let char_median_ns = char_ns[ROUNDS / 2];
        let ascii_median_ns = ascii_ns[ROUNDS / 2];
        let improvement_pct =
            (char_median_ns as f64 - ascii_median_ns as f64) * 100.0 / char_median_ns as f64;
        let speedup = char_median_ns as f64 / ascii_median_ns as f64;
        println!(
            "PERF ascii_prefix_columns char_ns={char_ns:?} ascii_ns={ascii_ns:?} char_median_ns={char_median_ns} ascii_median_ns={ascii_median_ns} improvement_pct={improvement_pct:.3} speedup={speedup:.3}x parity=exact digest={proof_digest:016x} rounds={ROUNDS} iterations={ITERATIONS} lines={LINES} source_bytes={}",
            source.len()
        );
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_memchr_line_starts_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const LINES: usize = 256;
        const ITERATIONS: usize = 4_096;
        const ROUNDS: usize = 9;

        type LineIndexer = fn(&str) -> Vec<usize>;

        fn measure(source: &str, indexer: LineIndexer) -> (u128, u64) {
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                let starts = indexer(black_box(source));
                for value in [starts.len(), starts.last().copied().unwrap_or_default()] {
                    digest ^= value as u64;
                    digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                }
                black_box(starts);
            }
            (started.elapsed().as_nanos(), digest)
        }

        let mut source = String::from("flowchart LR\r\n");
        for index in 0..LINES {
            if index % 16 == 0 {
                source.push_str(&format!("N{index:03}[東京🙂] --> N{:03}\r\n", index + 1));
            } else {
                source.push_str(&format!(
                    "N{index:03} --> N{:03}: label-{index:03}\r\n",
                    index + 1
                ));
            }
        }
        assert_eq!(
            super::source_line_starts(&source),
            source_line_starts_char_reference(&source)
        );

        let mut char_ns = Vec::with_capacity(ROUNDS);
        let mut memchr_ns = Vec::with_capacity(ROUNDS);
        let mut proof_digest = 0_u64;
        for round in 0..ROUNDS {
            let (char_scan, memchr_scan) = if round % 2 == 0 {
                (
                    measure(&source, source_line_starts_char_reference),
                    measure(&source, super::source_line_starts),
                )
            } else {
                let memchr_scan = measure(&source, super::source_line_starts);
                let char_scan = measure(&source, source_line_starts_char_reference);
                (char_scan, memchr_scan)
            };
            assert_eq!(char_scan.1, memchr_scan.1);
            proof_digest = memchr_scan.1;
            char_ns.push(char_scan.0);
            memchr_ns.push(memchr_scan.0);
        }

        char_ns.sort_unstable();
        memchr_ns.sort_unstable();
        let char_median_ns = char_ns[ROUNDS / 2];
        let memchr_median_ns = memchr_ns[ROUNDS / 2];
        let improvement_pct =
            (char_median_ns as f64 - memchr_median_ns as f64) * 100.0 / char_median_ns as f64;
        let speedup = char_median_ns as f64 / memchr_median_ns as f64;
        println!(
            "PERF memchr_line_starts char_ns={char_ns:?} memchr_ns={memchr_ns:?} char_median_ns={char_median_ns} memchr_median_ns={memchr_median_ns} improvement_pct={improvement_pct:.3} speedup={speedup:.3}x parity=exact digest={proof_digest:016x} rounds={ROUNDS} iterations={ITERATIONS} lines={LINES} source_bytes={}",
            source.len()
        );
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_source_map_entry_capacity_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const NODES: usize = 512;
        const CLUSTERS: usize = 64;
        const ITERATIONS: usize = 256;
        const ROUNDS: usize = 9;

        fn measure(ir: &MermaidDiagramIr, entry_capacity: usize) -> (u128, usize, usize) {
            let mut entry_count = 0usize;
            let mut element_bytes = 0usize;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                let source_map =
                    black_box(ir).source_map_with_entry_capacity(black_box(entry_capacity));
                entry_count = entry_count.wrapping_add(source_map.entries.len());
                element_bytes = element_bytes.wrapping_add(
                    source_map
                        .entries
                        .iter()
                        .map(|entry| entry.element_id.len())
                        .sum::<usize>(),
                );
                black_box(&source_map);
            }
            (started.elapsed().as_nanos(), entry_count, element_bytes)
        }

        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        for index in 0..NODES {
            ir.nodes.push(IrNode {
                id: format!("N{index}"),
                span_primary: Span::at_line(index + 2, 12),
                ..IrNode::default()
            });
            ir.edges.push(IrEdge {
                span: Span::at_line(index + 2, 18),
                ..IrEdge::default()
            });
        }
        for index in 0..CLUSTERS {
            ir.clusters.push(IrCluster {
                id: IrClusterId(index),
                span: Span::at_line(NODES + index + 2, 10),
                ..IrCluster::default()
            });
        }
        let entry_capacity = ir.nodes.len() + ir.edges.len() + ir.clusters.len();
        assert_eq!(
            ir.source_map_with_entry_capacity(0),
            ir.source_map_with_entry_capacity(entry_capacity)
        );

        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (baseline, candidate) = if round % 2 == 0 {
                (measure(&ir, 0), measure(&ir, entry_capacity))
            } else {
                let candidate = measure(&ir, entry_capacity);
                let baseline = measure(&ir, 0);
                (baseline, candidate)
            };
            assert_eq!((baseline.1, baseline.2), (candidate.1, candidate.2));
            baseline_ns.push(baseline.0);
            candidate_ns.push(candidate.0);
        }

        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let improvement_pct = (baseline_median_ns as f64 - candidate_median_ns as f64) * 100.0
            / baseline_median_ns as f64;
        println!(
            "PERF source_map_entry_capacity baseline_median_ns={baseline_median_ns} candidate_median_ns={candidate_median_ns} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS} entries={entry_capacity}"
        );
    }

    #[test]
    fn shared_lens_line_starts_match_repeated_reference() {
        let source = "flowchart LR\r\nα-->β\r\nC-->D\r\n";
        let direct_start = source.find('C').expect("direct span start");
        let direct_end = direct_start + 'C'.len_utf8();
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries: vec![
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Edge,
                    index: 0,
                    element_id: "fm-edge-0".to_string(),
                    source_id: None,
                    span: sample_span(2, 1, 5),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Node,
                    index: 1,
                    element_id: "fm-node-c-1".to_string(),
                    source_id: Some("C".to_string()),
                    span: Span::new(
                        Position {
                            line: 3,
                            col: 1,
                            byte: u32::try_from(direct_start).expect("small source"),
                        },
                        Position {
                            line: 3,
                            col: 1,
                            byte: u32::try_from(direct_end).expect("small source"),
                        },
                    ),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Cluster,
                    index: 0,
                    element_id: "fm-cluster-0".to_string(),
                    source_id: None,
                    span: Span::default(),
                },
            ],
        };

        assert_eq!(
            build_lens_bindings(source, &source_map),
            build_lens_bindings_repeated_line_starts_reference(source, &source_map)
        );
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_shared_lens_line_starts_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const LINES: usize = 128;
        const ITERATIONS: usize = 200;
        const ROUNDS: usize = 9;

        type BindingBuilder = fn(&str, &MermaidSourceMap) -> Vec<MermaidLensBinding>;

        fn measure(
            source: &str,
            source_map: &MermaidSourceMap,
            iterations: usize,
            builder: BindingBuilder,
        ) -> (u128, usize) {
            let mut binding_count = 0usize;
            let started = Instant::now();
            for _ in 0..iterations {
                let bindings = black_box(builder(black_box(source), black_box(source_map)));
                binding_count = binding_count.wrapping_add(bindings.len());
                black_box(bindings);
            }
            (started.elapsed().as_nanos(), binding_count)
        }

        let mut source = String::from("flowchart LR\n");
        let mut entries = Vec::with_capacity(LINES);
        for index in 0..LINES {
            let line = format!("N{index:03} --> N{:03}: label-{index:03}\n", index + 1);
            let line_number = u32::try_from(index + 2).expect("small corpus");
            let end_col = u32::try_from(line.trim_end().chars().count()).expect("short line");
            source.push_str(&line);
            entries.push(MermaidSourceMapEntry {
                kind: MermaidSourceMapKind::Edge,
                index,
                element_id: format!("fm-edge-{index}"),
                source_id: None,
                span: sample_span(line_number, 1, end_col),
            });
        }
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries,
        };
        assert_eq!(
            build_lens_bindings(&source, &source_map),
            build_lens_bindings_repeated_line_starts_reference(&source, &source_map)
        );

        let mut repeated_ns = Vec::with_capacity(ROUNDS);
        let mut shared_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (repeated, shared) = if round % 2 == 0 {
                (
                    measure(
                        &source,
                        &source_map,
                        ITERATIONS,
                        build_lens_bindings_repeated_line_starts_reference,
                    ),
                    measure(&source, &source_map, ITERATIONS, build_lens_bindings),
                )
            } else {
                let shared = measure(&source, &source_map, ITERATIONS, build_lens_bindings);
                let repeated = measure(
                    &source,
                    &source_map,
                    ITERATIONS,
                    build_lens_bindings_repeated_line_starts_reference,
                );
                (repeated, shared)
            };
            assert_eq!(repeated.1, shared.1);
            repeated_ns.push(repeated.0);
            shared_ns.push(shared.0);
        }

        repeated_ns.sort_unstable();
        shared_ns.sort_unstable();
        let repeated_median_ns = repeated_ns[ROUNDS / 2];
        let shared_median_ns = shared_ns[ROUNDS / 2];
        let improvement_pct = (repeated_median_ns as f64 - shared_median_ns as f64) * 100.0
            / repeated_median_ns as f64;

        println!(
            "PERF lens_line_starts repeated_median_ns={repeated_median_ns} shared_median_ns={shared_median_ns} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS} entries={LINES} source_bytes={}",
            source.len()
        );
    }

    fn apply_lens_edit_materialized_reference(
        source: &str,
        source_map: &MermaidSourceMap,
        edit: &MermaidLensEdit,
    ) -> Result<MermaidLensEditResult, MermaidLensError> {
        let binding = build_lens_bindings(source, source_map)
            .into_iter()
            .find(|binding| binding.element_id == edit.element_id)
            .ok_or_else(|| MermaidLensError::ElementNotFound(edit.element_id.clone()))?;
        let replaced_range = binding
            .text_range
            .ok_or_else(|| MermaidLensError::UnresolvedSpan(edit.element_id.clone()))?;
        let previous_snippet = binding
            .snippet
            .clone()
            .ok_or_else(|| MermaidLensError::UnresolvedSpan(edit.element_id.clone()))?;

        let mut updated_source = source.to_string();
        updated_source.replace_range(
            replaced_range.start_byte..replaced_range.end_byte,
            &edit.replacement,
        );

        Ok(MermaidLensEditResult {
            element_id: binding.element_id,
            replaced_range,
            previous_snippet,
            replacement: edit.replacement.clone(),
            updated_source,
        })
    }

    fn apply_lens_edit_replace_range_reference(
        source: &str,
        source_map: &MermaidSourceMap,
        edit: &MermaidLensEdit,
    ) -> Result<MermaidLensEditResult, MermaidLensError> {
        let entry = source_map
            .entries
            .iter()
            .find(|entry| entry.element_id == edit.element_id)
            .ok_or_else(|| MermaidLensError::ElementNotFound(edit.element_id.clone()))?;
        let replaced_range = resolve_span_text_range(source, entry.span)
            .ok_or_else(|| MermaidLensError::UnresolvedSpan(edit.element_id.clone()))?;
        let previous_snippet = source
            .get(replaced_range.start_byte..replaced_range.end_byte)
            .map(str::to_string)
            .ok_or_else(|| MermaidLensError::UnresolvedSpan(edit.element_id.clone()))?;

        let mut updated_source = source.to_string();
        updated_source.replace_range(
            replaced_range.start_byte..replaced_range.end_byte,
            &edit.replacement,
        );

        Ok(MermaidLensEditResult {
            element_id: entry.element_id.clone(),
            replaced_range,
            previous_snippet,
            replacement: edit.replacement.clone(),
            updated_source,
        })
    }

    #[test]
    fn final_size_lens_splice_matches_replace_range_reference() {
        let source = "flowchart LR\r\n\u{03b1}-->\u{03b2}\r\nA-->B\r\nC-->D\r\n";
        let direct_span = |needle: &str| {
            let start = source.find(needle).expect("fixture needle");
            Span::new(
                Position {
                    line: 0,
                    col: 0,
                    byte: u32::try_from(start).expect("small fixture"),
                },
                Position {
                    line: 0,
                    col: 0,
                    byte: u32::try_from(start + needle.len()).expect("small fixture"),
                },
            )
        };
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries: vec![
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Edge,
                    index: 0,
                    element_id: "unicode-first".to_string(),
                    source_id: None,
                    span: direct_span("\u{03b1}-->\u{03b2}"),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Edge,
                    index: 1,
                    element_id: "middle".to_string(),
                    source_id: None,
                    span: direct_span("A-->B"),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Edge,
                    index: 2,
                    element_id: "last".to_string(),
                    source_id: None,
                    span: direct_span("C-->D"),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Cluster,
                    index: 0,
                    element_id: "unresolved".to_string(),
                    source_id: None,
                    span: Span::default(),
                },
            ],
        };
        let edits = [
            MermaidLensEdit {
                element_id: "unicode-first".to_string(),
                replacement: "X".to_string(),
            },
            MermaidLensEdit {
                element_id: "middle".to_string(),
                replacement: "A-.->B".to_string(),
            },
            MermaidLensEdit {
                element_id: "last".to_string(),
                replacement: String::new(),
            },
            MermaidLensEdit {
                element_id: "unresolved".to_string(),
                replacement: "ignored".to_string(),
            },
            MermaidLensEdit {
                element_id: "missing".to_string(),
                replacement: "ignored".to_string(),
            },
        ];

        for edit in edits {
            assert_eq!(
                apply_lens_edit(source, &source_map, &edit),
                apply_lens_edit_replace_range_reference(source, &source_map, &edit),
                "edit={edit:?}"
            );
        }
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_final_size_lens_splice_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ENTRIES: usize = 256;
        const ITERATIONS: usize = 256;
        const ROUNDS: usize = 9;

        type LensEditor = fn(
            &str,
            &MermaidSourceMap,
            &MermaidLensEdit,
        ) -> Result<MermaidLensEditResult, MermaidLensError>;

        fn measure(
            source: &str,
            source_map: &MermaidSourceMap,
            edits: &[MermaidLensEdit],
            editor: LensEditor,
        ) -> (u128, u64) {
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                for edit in edits {
                    let result = editor(black_box(source), black_box(source_map), black_box(edit))
                        .expect("edit should resolve");
                    for value in [
                        result.replaced_range.start_byte,
                        result.replaced_range.end_byte,
                        result.previous_snippet.len(),
                        result.replacement.len(),
                        result.updated_source.len(),
                    ] {
                        digest ^= value as u64;
                        digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    black_box(result);
                }
            }
            (started.elapsed().as_nanos(), digest)
        }

        let mut source = String::from("flowchart LR\r\n");
        let mut entries = Vec::with_capacity(ENTRIES);
        for index in 0..ENTRIES {
            let line = format!("N{index:03} --> N{:03}: label-{index:03}\r\n", index + 1);
            let line_number = u32::try_from(index + 2).expect("small corpus");
            let end_col = u32::try_from(line.trim_end().chars().count()).expect("short line");
            source.push_str(&line);
            entries.push(MermaidSourceMapEntry {
                kind: MermaidSourceMapKind::Edge,
                index,
                element_id: format!("fm-edge-{index}"),
                source_id: None,
                span: sample_span(line_number, 1, end_col),
            });
        }
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries,
        };
        let edits = [
            MermaidLensEdit {
                element_id: "fm-edge-0".to_string(),
                replacement: "N000 --> N001: label-000".to_string(),
            },
            MermaidLensEdit {
                element_id: "fm-edge-85".to_string(),
                replacement: "N085-->N086".to_string(),
            },
            MermaidLensEdit {
                element_id: "fm-edge-170".to_string(),
                replacement: "N170 -.-> N171: updated-with-a-longer-label".to_string(),
            },
            MermaidLensEdit {
                element_id: "fm-edge-255".to_string(),
                replacement: String::new(),
            },
        ];
        for edit in &edits {
            assert_eq!(
                apply_lens_edit(&source, &source_map, edit),
                apply_lens_edit_replace_range_reference(&source, &source_map, edit)
            );
        }

        let mut replace_range_ns = Vec::with_capacity(ROUNDS);
        let mut final_size_ns = Vec::with_capacity(ROUNDS);
        let mut proof_digest = 0_u64;
        for round in 0..ROUNDS {
            let (replace_range, final_size) = if round % 2 == 0 {
                (
                    measure(
                        &source,
                        &source_map,
                        &edits,
                        apply_lens_edit_replace_range_reference,
                    ),
                    measure(&source, &source_map, &edits, apply_lens_edit),
                )
            } else {
                let final_size = measure(&source, &source_map, &edits, apply_lens_edit);
                let replace_range = measure(
                    &source,
                    &source_map,
                    &edits,
                    apply_lens_edit_replace_range_reference,
                );
                (replace_range, final_size)
            };
            assert_eq!(replace_range.1, final_size.1);
            proof_digest = final_size.1;
            replace_range_ns.push(replace_range.0);
            final_size_ns.push(final_size.0);
        }

        replace_range_ns.sort_unstable();
        final_size_ns.sort_unstable();
        let replace_range_median_ns = replace_range_ns[ROUNDS / 2];
        let final_size_median_ns = final_size_ns[ROUNDS / 2];
        let improvement_pct = (replace_range_median_ns as f64 - final_size_median_ns as f64)
            * 100.0
            / replace_range_median_ns as f64;
        let speedup = replace_range_median_ns as f64 / final_size_median_ns as f64;
        println!(
            "PERF final_size_lens_splice replace_range_ns={replace_range_ns:?} final_size_ns={final_size_ns:?} replace_range_median_ns={replace_range_median_ns} final_size_median_ns={final_size_median_ns} improvement_pct={improvement_pct:.3} speedup={speedup:.3}x parity=exact digest={proof_digest:016x} rounds={ROUNDS} iterations={ITERATIONS} edits_per_iteration={} entries={ENTRIES} source_bytes={}",
            edits.len(),
            source.len()
        );
    }

    #[test]
    fn direct_lens_edit_matches_materialized_reference() {
        let source = "flowchart LR\r\nα-->β\r\nC-->D\r\n";
        let c_start = source.find('C').expect("C byte offset");
        let c_end = c_start + 'C'.len_utf8();
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries: vec![
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Cluster,
                    index: 0,
                    element_id: "unresolved-other".to_string(),
                    source_id: None,
                    span: Span::default(),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Edge,
                    index: 0,
                    element_id: "target".to_string(),
                    source_id: None,
                    span: sample_span(2, 1, 5),
                },
                MermaidSourceMapEntry {
                    kind: MermaidSourceMapKind::Node,
                    index: 1,
                    element_id: "target".to_string(),
                    source_id: Some("C".to_string()),
                    span: Span::new(
                        Position {
                            line: 3,
                            col: 1,
                            byte: u32::try_from(c_start).expect("small source"),
                        },
                        Position {
                            line: 3,
                            col: 1,
                            byte: u32::try_from(c_end).expect("small source"),
                        },
                    ),
                },
            ],
        };
        let edit = MermaidLensEdit {
            element_id: "target".to_string(),
            replacement: "X-->Y".to_string(),
        };
        assert_eq!(
            apply_lens_edit(source, &source_map, &edit),
            apply_lens_edit_materialized_reference(source, &source_map, &edit)
        );

        let unresolved = MermaidLensEdit {
            element_id: "unresolved-other".to_string(),
            replacement: "ignored".to_string(),
        };
        assert_eq!(
            apply_lens_edit(source, &source_map, &unresolved),
            apply_lens_edit_materialized_reference(source, &source_map, &unresolved)
        );

        let missing = MermaidLensEdit {
            element_id: "missing".to_string(),
            replacement: "ignored".to_string(),
        };
        assert_eq!(
            apply_lens_edit(source, &source_map, &missing),
            apply_lens_edit_materialized_reference(source, &source_map, &missing)
        );
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_direct_lens_edit_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ENTRIES: usize = 256;
        const ITERATIONS: usize = 64;
        const ROUNDS: usize = 9;

        type LensEditor = fn(
            &str,
            &MermaidSourceMap,
            &MermaidLensEdit,
        ) -> Result<MermaidLensEditResult, MermaidLensError>;

        fn measure(
            source: &str,
            source_map: &MermaidSourceMap,
            edit: &MermaidLensEdit,
            editor: LensEditor,
        ) -> (u128, u64) {
            let mut digest = 0xcbf2_9ce4_8422_2325_u64;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                let result = editor(black_box(source), black_box(source_map), black_box(edit))
                    .expect("edit should resolve");
                for value in [
                    result.replaced_range.start_byte,
                    result.replaced_range.end_byte,
                    result.previous_snippet.len(),
                    result.updated_source.len(),
                ] {
                    digest ^= value as u64;
                    digest = digest.wrapping_mul(0x0000_0100_0000_01b3);
                }
                black_box(result);
            }
            (started.elapsed().as_nanos(), digest)
        }

        let mut source = String::from("flowchart LR\r\n");
        let mut entries = Vec::with_capacity(ENTRIES);
        for index in 0..ENTRIES {
            let line = format!("N{index:03} --> N{:03}: label-{index:03}\r\n", index + 1);
            let line_number = u32::try_from(index + 2).expect("small corpus");
            let end_col = u32::try_from(line.trim_end().chars().count()).expect("short line");
            source.push_str(&line);
            entries.push(MermaidSourceMapEntry {
                kind: MermaidSourceMapKind::Edge,
                index,
                element_id: format!("fm-edge-{index}"),
                source_id: None,
                span: sample_span(line_number, 1, end_col),
            });
        }
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries,
        };
        let edit = MermaidLensEdit {
            element_id: format!("fm-edge-{}", ENTRIES - 1),
            replacement: "N255 -.-> N256: updated".to_string(),
        };
        assert_eq!(
            apply_lens_edit(&source, &source_map, &edit),
            apply_lens_edit_materialized_reference(&source, &source_map, &edit)
        );

        let mut materialized_ns = Vec::with_capacity(ROUNDS);
        let mut direct_ns = Vec::with_capacity(ROUNDS);
        let mut proof_digest = 0_u64;
        for round in 0..ROUNDS {
            let (materialized, direct) = if round % 2 == 0 {
                (
                    measure(
                        &source,
                        &source_map,
                        &edit,
                        apply_lens_edit_materialized_reference,
                    ),
                    measure(&source, &source_map, &edit, apply_lens_edit),
                )
            } else {
                let direct = measure(&source, &source_map, &edit, apply_lens_edit);
                let materialized = measure(
                    &source,
                    &source_map,
                    &edit,
                    apply_lens_edit_materialized_reference,
                );
                (materialized, direct)
            };
            assert_eq!(materialized.1, direct.1);
            proof_digest = direct.1;
            materialized_ns.push(materialized.0);
            direct_ns.push(direct.0);
        }

        materialized_ns.sort_unstable();
        direct_ns.sort_unstable();
        let materialized_median_ns = materialized_ns[ROUNDS / 2];
        let direct_median_ns = direct_ns[ROUNDS / 2];
        let improvement_pct = (materialized_median_ns as f64 - direct_median_ns as f64) * 100.0
            / materialized_median_ns as f64;
        let speedup = materialized_median_ns as f64 / direct_median_ns as f64;
        println!(
            "PERF direct_lens_edit materialized_ns={materialized_ns:?} direct_ns={direct_ns:?} materialized_median_ns={materialized_median_ns} direct_median_ns={direct_median_ns} improvement_pct={improvement_pct:.3} speedup={speedup:.3}x parity=exact digest={:016x} rounds={ROUNDS} iterations={ITERATIONS} entries={ENTRIES} source_bytes={}",
            proof_digest,
            source.len()
        );
    }

    #[test]
    fn apply_lens_edit_rewrites_the_selected_source_region() {
        let source = "flowchart LR\nA-->B\n";
        let source_map = MermaidSourceMap {
            diagram_type: DiagramType::Flowchart,
            entries: vec![MermaidSourceMapEntry {
                kind: MermaidSourceMapKind::Edge,
                index: 0,
                element_id: "fm-edge-0".to_string(),
                source_id: None,
                span: sample_span(2, 1, 5),
            }],
        };
        let edit = MermaidLensEdit {
            element_id: "fm-edge-0".to_string(),
            replacement: "A-.->B".to_string(),
        };

        let result = apply_lens_edit(source, &source_map, &edit).expect("edit should apply");
        assert_eq!(result.previous_snippet, "A-->B");
        assert_eq!(result.updated_source, "flowchart LR\nA-.->B\n");
    }

    #[test]
    fn mermaid_error_code_strings_are_stable() {
        let expectations = [
            (MermaidErrorCode::Parse, "mermaid/error/parse"),
            (MermaidErrorCode::Validation, "mermaid/error/validation"),
            (MermaidErrorCode::Unsupported, "mermaid/error/unsupported"),
        ];

        for (code, expected) in expectations {
            assert_eq!(code.as_str(), expected);
        }
    }

    #[test]
    fn mermaid_warning_code_strings_are_stable() {
        let expectations = [
            (
                MermaidWarningCode::ParseRecovery,
                "mermaid/warn/parse-recovery",
            ),
            (
                MermaidWarningCode::UnsupportedStyle,
                "mermaid/warn/unsupported-style",
            ),
            (
                MermaidWarningCode::UnsupportedLink,
                "mermaid/warn/unsupported-link",
            ),
            (
                MermaidWarningCode::UnsupportedFeature,
                "mermaid/warn/unsupported-feature",
            ),
        ];

        for (code, expected) in expectations {
            assert_eq!(code.as_str(), expected);
        }
    }

    #[test]
    fn mermaid_error_code_and_span_accessors_cover_variants() {
        let span = sample_span(4, 2, 8);
        let parse = MermaidError::Parse {
            message: "parse".to_string(),
            span,
            expected: vec!["node".to_string()],
        };
        let validation = MermaidError::Validation {
            message: "validation".to_string(),
            span,
        };
        let unsupported = MermaidError::Unsupported {
            message: "unsupported".to_string(),
            span,
        };

        assert_eq!(parse.code(), MermaidErrorCode::Parse);
        assert_eq!(validation.code(), MermaidErrorCode::Validation);
        assert_eq!(unsupported.code(), MermaidErrorCode::Unsupported);
        assert_eq!(parse.span(), span);
        assert_eq!(validation.span(), span);
        assert_eq!(unsupported.span(), span);
    }

    #[test]
    fn diagram_type_string_mapping_is_exhaustive() {
        let expectations = [
            (DiagramType::Flowchart, "flowchart"),
            (DiagramType::Sequence, "sequence"),
            (DiagramType::State, "state"),
            (DiagramType::Gantt, "gantt"),
            (DiagramType::Class, "class"),
            (DiagramType::Er, "er"),
            (DiagramType::Mindmap, "mindmap"),
            (DiagramType::Pie, "pie"),
            (DiagramType::GitGraph, "gitGraph"),
            (DiagramType::Journey, "journey"),
            (DiagramType::Requirement, "requirementDiagram"),
            (DiagramType::Timeline, "timeline"),
            (DiagramType::QuadrantChart, "quadrantChart"),
            (DiagramType::Sankey, "sankey"),
            (DiagramType::XyChart, "xyChart"),
            (DiagramType::BlockBeta, "block-beta"),
            (DiagramType::PacketBeta, "packet-beta"),
            (DiagramType::ArchitectureBeta, "architecture-beta"),
            (DiagramType::C4Context, "C4Context"),
            (DiagramType::C4Container, "C4Container"),
            (DiagramType::C4Component, "C4Component"),
            (DiagramType::C4Dynamic, "C4Dynamic"),
            (DiagramType::C4Deployment, "C4Deployment"),
            (DiagramType::Kanban, "kanban"),
            (DiagramType::Unknown, "unknown"),
        ];

        for (diagram_type, expected) in expectations {
            assert_eq!(diagram_type.as_str(), expected);
        }
    }

    #[test]
    fn graph_direction_string_mapping_is_exhaustive() {
        let expectations = [
            (GraphDirection::TB, "TB"),
            (GraphDirection::TD, "TD"),
            (GraphDirection::LR, "LR"),
            (GraphDirection::RL, "RL"),
            (GraphDirection::BT, "BT"),
        ];

        for (direction, expected) in expectations {
            assert_eq!(direction.as_str(), expected);
        }
    }

    #[test]
    fn ir_port_side_hint_tracks_graph_direction() {
        assert_eq!(
            IrPortSideHint::from_direction(GraphDirection::LR),
            IrPortSideHint::Horizontal
        );
        assert_eq!(
            IrPortSideHint::from_direction(GraphDirection::RL),
            IrPortSideHint::Horizontal
        );
        assert_eq!(
            IrPortSideHint::from_direction(GraphDirection::TB),
            IrPortSideHint::Vertical
        );
        assert_eq!(
            IrPortSideHint::from_direction(GraphDirection::TD),
            IrPortSideHint::Vertical
        );
        assert_eq!(
            IrPortSideHint::from_direction(GraphDirection::BT),
            IrPortSideHint::Vertical
        );
    }

    #[test]
    fn arrow_type_string_mapping_is_complete() {
        let expectations = [
            (ArrowType::Line, "---"),
            (ArrowType::Arrow, "-->"),
            (ArrowType::OpenArrow, "-)"),
            (ArrowType::HalfArrowTop, "-|\\"),
            (ArrowType::HalfArrowBottom, "-|/"),
            (ArrowType::HalfArrowTopReverse, "/|-"),
            (ArrowType::HalfArrowBottomReverse, "\\|-"),
            (ArrowType::StickArrowTop, "-\\\\"),
            (ArrowType::StickArrowBottom, "-//"),
            (ArrowType::StickArrowTopReverse, "//-"),
            (ArrowType::StickArrowBottomReverse, "\\\\-"),
            (ArrowType::ThickArrow, "==>"),
            (ArrowType::DottedArrow, "-.->"),
            (ArrowType::DottedOpenArrow, "--)"),
            (ArrowType::DottedCross, "--x"),
            (ArrowType::HalfArrowTopDotted, "--|\\"),
            (ArrowType::HalfArrowBottomDotted, "--|/"),
            (ArrowType::HalfArrowTopReverseDotted, "/|--"),
            (ArrowType::HalfArrowBottomReverseDotted, "\\|--"),
            (ArrowType::StickArrowTopDotted, "--\\\\"),
            (ArrowType::StickArrowBottomDotted, "--//"),
            (ArrowType::StickArrowTopReverseDotted, "//--"),
            (ArrowType::StickArrowBottomReverseDotted, "\\\\--"),
            (ArrowType::Circle, "--o"),
            (ArrowType::Cross, "-x"),
            (ArrowType::ThickLine, "==="),
            (ArrowType::DottedLine, "-.-"),
            (ArrowType::DoubleArrow, "<-->"),
            (ArrowType::DoubleThickArrow, "<==>"),
            (ArrowType::DoubleDottedArrow, "<-.->"),
            (ArrowType::Aggregation, "o--"),
            // Shares its rendering with `Circle`'s "--o": `as_str` is display-only (there is no
            // reverse mapping), and the two are the same surface syntax in different diagram types.
            (ArrowType::AggregationReverse, "--o"),
            (ArrowType::Composition, "*--"),
            (ArrowType::CompositionReverse, "--*"),
            (ArrowType::Inheritance, "<|--"),
            (ArrowType::InheritanceReverse, "--|>"),
            (ArrowType::Lollipop, "()--"),
            (ArrowType::LollipopReverse, "--()"),
        ];

        for (arrow, expected) in expectations {
            assert_eq!(arrow.as_str(), expected);
        }
    }

    #[test]
    fn node_shape_roundtrip_covers_all_variants() {
        let shapes = [
            NodeShape::Rect,
            NodeShape::Rounded,
            NodeShape::Stadium,
            NodeShape::Subroutine,
            NodeShape::Diamond,
            NodeShape::Hexagon,
            NodeShape::Circle,
            NodeShape::FilledCircle,
            NodeShape::Asymmetric,
            NodeShape::Cylinder,
            NodeShape::Trapezoid,
            NodeShape::DoubleCircle,
            NodeShape::HorizontalBar,
            NodeShape::Note,
            NodeShape::InvTrapezoid,
            NodeShape::Parallelogram,
            NodeShape::InvParallelogram,
            NodeShape::Triangle,
            NodeShape::Pentagon,
            NodeShape::Star,
            NodeShape::Cloud,
            NodeShape::Tag,
            NodeShape::CrossedCircle,
        ];

        for shape in shapes {
            let encoded = serde_json::to_string(&shape).expect("serialize node shape");
            let decoded: NodeShape =
                serde_json::from_str(&encoded).expect("deserialize node shape");
            assert_eq!(decoded, shape);
        }
    }

    #[test]
    fn diagram_palette_roundtrip_covers_all_variants() {
        let palettes = [
            DiagramPalettePreset::Default,
            DiagramPalettePreset::Corporate,
            DiagramPalettePreset::Neon,
            DiagramPalettePreset::Monochrome,
            DiagramPalettePreset::Pastel,
            DiagramPalettePreset::HighContrast,
        ];

        for palette in palettes {
            let encoded = serde_json::to_string(&palette).expect("serialize palette");
            let decoded: DiagramPalettePreset =
                serde_json::from_str(&encoded).expect("deserialize palette");
            assert_eq!(decoded, palette);
        }
    }

    #[test]
    fn mermaid_config_default_values_are_stable() {
        let config = MermaidConfig::default();
        assert!(config.enabled);
        assert_eq!(config.max_nodes, 200);
        assert_eq!(config.max_edges, 400);
        assert_eq!(config.route_budget, 4_000);
        assert_eq!(config.layout_iteration_budget, 200);
        assert_eq!(config.max_label_chars, 48);
        assert_eq!(config.max_label_lines, 3);
        assert_eq!(config.palette, DiagramPalettePreset::Default);
        assert_eq!(config.sanitize_mode, MermaidSanitizeMode::Strict);
        assert_eq!(config.theme, None);
    }

    #[test]
    fn mermaid_config_roundtrip_preserves_theme_overrides() {
        let mut config = MermaidConfig {
            theme: Some("corporate".to_string()),
            flowchart_direction: Some(GraphDirection::RL),
            flowchart_curve: Some("basis".to_string()),
            sequence_mirror_actors: Some(true),
            ..MermaidConfig::default()
        };
        config
            .theme_variables
            .insert("lineColor".into(), "#00ff00".into());

        let encoded = serde_json::to_string(&config).expect("serialize config");
        let decoded: MermaidConfig = serde_json::from_str(&encoded).expect("deserialize config");

        assert_eq!(decoded.theme.as_deref(), Some("corporate"));
        assert_eq!(decoded.flowchart_direction, Some(GraphDirection::RL));
        assert_eq!(decoded.flowchart_curve.as_deref(), Some("basis"));
        assert_eq!(decoded.sequence_mirror_actors, Some(true));
        assert_eq!(
            decoded.theme_variables.get("lineColor").map(String::as_str),
            Some("#00ff00")
        );
    }

    #[test]
    fn native_pressure_quantization_prefers_highest_observed_signal() {
        let report = MermaidNativePressureSignals {
            cpu_pressure_permille: Some(410),
            memory_pressure_permille: Some(880),
            io_pressure_permille: Some(300),
            available_parallelism: Some(8),
            rss_mib: Some(256),
        }
        .into_report();
        assert!(report.telemetry_available);
        assert_eq!(report.quantized_score_permille, 880);
        assert_eq!(report.tier, MermaidPressureTier::Critical);
    }

    #[test]
    fn wasm_pressure_quantization_uses_frame_and_worker_signals() {
        let report = MermaidWasmPressureSignals {
            frame_budget_ms: Some(16),
            frame_time_ms: Some(12),
            event_loop_lag_ms: Some(4),
            worker_saturation_permille: Some(720),
        }
        .into_report();
        assert!(report.telemetry_available);
        assert_eq!(report.source.as_str(), "wasm");
        assert_eq!(report.quantized_score_permille, 750);
        assert_eq!(report.tier, MermaidPressureTier::High);
    }

    #[test]
    fn unavailable_pressure_signal_produces_conservative_unknown_report() {
        let report = MermaidNativePressureSignals::default().into_report();
        assert!(!report.telemetry_available);
        assert!(report.conservative_fallback);
        assert_eq!(report.tier, MermaidPressureTier::Unknown);
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.contains("telemetry unavailable"))
        );
    }

    #[test]
    fn budget_broker_rebalances_after_parse_and_tracks_exhaustion() {
        let pressure = MermaidNativePressureSignals {
            cpu_pressure_permille: Some(910),
            ..MermaidNativePressureSignals::default()
        }
        .into_report();
        let mut broker = crate::MermaidBudgetLedger::new(&pressure);

        assert_eq!(broker.total_budget_ms, 80);
        broker.record_parse(30);
        assert!(broker.parse.exceeded);
        assert!(broker.layout.allocated_ms > broker.render.allocated_ms);

        broker.record_layout(40);
        broker.record_render(20);
        assert!(broker.exhausted);
        assert!(broker.events.iter().all(|event| {
            matches!(event.kind, Cow::Borrowed(_))
                && event
                    .stage
                    .as_ref()
                    .is_none_or(|stage| matches!(stage, Cow::Borrowed(_)))
                && event
                    .note
                    .as_ref()
                    .is_none_or(|note| matches!(note, Cow::Borrowed(_)))
        }));
        assert!(broker.events.iter().any(|event| {
            event.kind == "rebalance" && event.stage.as_deref() == Some("layout")
        }));
        assert!(broker.events.iter().any(|event| {
            event.kind == "accounting" && event.note.as_deref() == Some("global budget exhausted")
        }));
    }

    fn budget_ledger_with_owned_stage_names(
        pressure: &MermaidPressureReport,
    ) -> MermaidBudgetLedger {
        let mut broker = MermaidBudgetLedger::new(pressure);
        broker.parse.stage = Cow::Owned(broker.parse.stage.to_string());
        broker.layout.stage = Cow::Owned(broker.layout.stage.to_string());
        broker.render.stage = Cow::Owned(broker.render.stage.to_string());
        broker
    }

    fn budget_ledger_with_owned_arbitration_policy(
        pressure: &MermaidPressureReport,
    ) -> MermaidBudgetLedger {
        let mut broker = MermaidBudgetLedger::new(pressure);
        broker.arbitration_policy = Cow::Owned(broker.arbitration_policy.to_string());
        broker
    }

    #[test]
    fn borrowed_budget_arbitration_policy_matches_owned_json_reference() {
        let pressure = MermaidNativePressureSignals::default().into_report();
        let borrowed = MermaidBudgetLedger::new(&pressure);
        let owned = budget_ledger_with_owned_arbitration_policy(&pressure);

        assert_eq!(borrowed, owned);
        assert!(matches!(
            &borrowed.arbitration_policy,
            Cow::Borrowed("parse_first_then_layout_heavy_then_render_tail")
        ));

        let borrowed_json = serde_json::to_string(&borrowed).unwrap();
        assert_eq!(borrowed_json, serde_json::to_string(&owned).unwrap());
        let roundtrip: MermaidBudgetLedger = serde_json::from_str(&borrowed_json).unwrap();
        assert_eq!(roundtrip, borrowed);
        assert!(matches!(roundtrip.arbitration_policy, Cow::Owned(_)));

        let mut dynamic = MermaidBudgetLedger::new(&pressure);
        dynamic.arbitration_policy = Cow::Owned(String::from("custom"));
        assert!(matches!(
            dynamic.arbitration_policy,
            Cow::Owned(ref policy) if policy == "custom"
        ));
    }

    #[test]
    fn borrowed_budget_stage_names_match_owned_json_reference() {
        let pressure = MermaidNativePressureSignals::default().into_report();
        let borrowed = MermaidBudgetLedger::new(&pressure);
        let owned = budget_ledger_with_owned_stage_names(&pressure);

        assert_eq!(borrowed, owned);
        assert!(matches!(&borrowed.parse.stage, Cow::Borrowed("parse")));
        assert!(matches!(&borrowed.layout.stage, Cow::Borrowed("layout")));
        assert!(matches!(&borrowed.render.stage, Cow::Borrowed("render")));

        let borrowed_json = serde_json::to_string(&borrowed).unwrap();
        assert_eq!(borrowed_json, serde_json::to_string(&owned).unwrap());
        let roundtrip: MermaidBudgetLedger = serde_json::from_str(&borrowed_json).unwrap();
        assert_eq!(roundtrip, borrowed);
        assert!(matches!(roundtrip.parse.stage, Cow::Owned(_)));

        let dynamic = crate::MermaidStageBudgetLedger::new(String::from("custom"), 10);
        assert!(matches!(dynamic.stage, Cow::Owned(ref stage) if stage == "custom"));
    }

    const BUDGET_EVENT_TAGS: [(&str, Option<&str>); 12] = [
        ("allocate", Some("parse")),
        ("allocate", Some("layout")),
        ("allocate", Some("render")),
        ("policy_note", None),
        ("consume", Some("parse")),
        ("rebalance", Some("layout")),
        ("rebalance", Some("render")),
        ("accounting", None),
        ("consume", Some("layout")),
        ("accounting", None),
        ("consume", Some("render")),
        ("accounting", None),
    ];

    const BUDGET_EVENT_NOTES: [Option<&str>; 12] = [
        None,
        None,
        None,
        Some("telemetry unavailable; broker used conservative global budget defaults"),
        None,
        Some("layout share increased after parse arbitration"),
        Some("render tail budget recalculated after parse arbitration"),
        Some("global budget accounting updated"),
        None,
        Some("global budget accounting updated"),
        None,
        Some("global budget accounting updated"),
    ];

    fn build_budget_events_with(
        tag: impl Fn(&'static str) -> Cow<'static, str> + Copy,
        note: impl Fn(&'static str) -> Cow<'static, str> + Copy,
    ) -> Vec<crate::MermaidBudgetEvent> {
        let mut events = Vec::with_capacity(BUDGET_EVENT_TAGS.len());
        for (index, &(kind, stage)) in BUDGET_EVENT_TAGS.iter().enumerate() {
            events.push(crate::MermaidBudgetEvent {
                kind: tag(kind),
                stage: stage.map(tag),
                allocated_ms: Some(120 - index as u64),
                used_ms: Some(index as u64),
                remaining_ms: Some(120 - index as u64),
                remaining_total_ms: 120 - index as u64,
                exceeded: false,
                note: BUDGET_EVENT_NOTES[index].map(note),
            });
        }
        events
    }

    #[test]
    fn borrowed_budget_event_tags_match_owned_json_reference() {
        let borrowed = build_budget_events_with(Cow::Borrowed, Cow::Borrowed);
        let owned = build_budget_events_with(|tag| Cow::Owned(tag.to_owned()), Cow::Borrowed);
        assert_eq!(borrowed, owned);
        assert!(borrowed.iter().all(|event| {
            matches!(event.kind, Cow::Borrowed(_))
                && event
                    .stage
                    .as_ref()
                    .is_none_or(|stage| matches!(stage, Cow::Borrowed(_)))
        }));

        let borrowed_json = serde_json::to_string(&borrowed).unwrap();
        assert_eq!(borrowed_json, serde_json::to_string(&owned).unwrap());
        let roundtrip: Vec<crate::MermaidBudgetEvent> =
            serde_json::from_str(&borrowed_json).unwrap();
        assert_eq!(roundtrip, borrowed);
    }

    #[test]
    fn borrowed_budget_event_notes_match_owned_json_reference() {
        let borrowed = build_budget_events_with(Cow::Borrowed, Cow::Borrowed);
        let owned = build_budget_events_with(Cow::Borrowed, |note| Cow::Owned(note.to_owned()));
        assert_eq!(borrowed, owned);
        assert_eq!(
            borrowed.iter().filter(|event| event.note.is_some()).count(),
            6
        );
        assert!(borrowed.iter().all(|event| {
            event
                .note
                .as_ref()
                .is_none_or(|note| matches!(note, Cow::Borrowed(_)))
        }));

        let borrowed_json = serde_json::to_string(&borrowed).unwrap();
        assert_eq!(borrowed_json, serde_json::to_string(&owned).unwrap());
        let roundtrip: Vec<crate::MermaidBudgetEvent> =
            serde_json::from_str(&borrowed_json).unwrap();
        assert_eq!(roundtrip, borrowed);

        let pressure = MermaidNativePressureSignals::default().into_report();
        let mut broker = MermaidBudgetLedger::new(&pressure);
        broker.record_parse(5);
        broker.record_layout(30);
        broker.record_render(10);
        assert_eq!(
            broker
                .events
                .iter()
                .filter(|event| event.note.is_some())
                .count(),
            6
        );
        assert!(broker.events.iter().all(|event| {
            event
                .note
                .as_ref()
                .is_none_or(|note| matches!(note, Cow::Borrowed(_)))
        }));
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_budget_ledger_event_capacity_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 30_000;
        const ROUNDS: usize = 9;

        fn build_lifecycle(
            pressure: &MermaidPressureReport,
            event_capacity: usize,
        ) -> MermaidBudgetLedger {
            let mut broker = MermaidBudgetLedger::new_with_event_capacity(pressure, event_capacity);
            broker.record_parse(5);
            broker.record_layout(30);
            broker.record_render(10);
            broker
        }

        fn measure(pressure: &MermaidPressureReport, event_capacity: usize) -> (u128, usize, u64) {
            let mut event_count = 0usize;
            let mut remaining_total = 0u64;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                let broker = build_lifecycle(black_box(pressure), black_box(event_capacity));
                event_count += black_box(broker.events.len());
                remaining_total ^= black_box(broker.remaining_total_ms);
                black_box(broker);
            }
            (started.elapsed().as_nanos(), event_count, remaining_total)
        }

        let pressure = MermaidNativePressureSignals::default().into_report();
        let baseline = build_lifecycle(&pressure, 0);
        let candidate = build_lifecycle(&pressure, MermaidBudgetLedger::EXPECTED_EVENT_CAPACITY);
        assert_eq!(candidate, baseline);
        assert_eq!(candidate.events.len(), 12);

        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (baseline, candidate) = if round % 2 == 0 {
                (
                    measure(&pressure, 0),
                    measure(&pressure, MermaidBudgetLedger::EXPECTED_EVENT_CAPACITY),
                )
            } else {
                let candidate = measure(&pressure, MermaidBudgetLedger::EXPECTED_EVENT_CAPACITY);
                let baseline = measure(&pressure, 0);
                (baseline, candidate)
            };
            assert_eq!((baseline.1, baseline.2), (candidate.1, candidate.2));
            baseline_ns.push(baseline.0);
            candidate_ns.push(candidate.0);
        }

        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let improvement_pct = (baseline_median_ns as f64 - candidate_median_ns as f64) * 100.0
            / baseline_median_ns as f64;

        println!(
            "PERF budget_ledger_event_capacity baseline_median_ns={baseline_median_ns} candidate_median_ns={candidate_median_ns} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS} events=12"
        );
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_budget_arbitration_policy_borrow_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 150_000;
        const ROUNDS: usize = 9;

        fn measure(pressure: &MermaidPressureReport, owned_policy: bool) -> (u128, usize, u64) {
            let mut policy_bytes = 0usize;
            let mut remaining_total = 0u64;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                let mut broker = MermaidBudgetLedger::new(black_box(pressure));
                if black_box(owned_policy) {
                    broker.arbitration_policy =
                        Cow::Owned(String::from(MermaidBudgetLedger::ARBITRATION_POLICY));
                }
                policy_bytes += black_box(broker.arbitration_policy.len());
                remaining_total ^= black_box(broker.remaining_total_ms);
                black_box(broker);
            }
            (started.elapsed().as_nanos(), policy_bytes, remaining_total)
        }

        let pressure = MermaidNativePressureSignals {
            cpu_pressure_permille: Some(100),
            memory_pressure_permille: Some(100),
            io_pressure_permille: Some(100),
            available_parallelism: Some(16),
            rss_mib: Some(128),
        }
        .into_report();
        assert!(!pressure.conservative_fallback);
        assert!(pressure.notes.is_empty());

        let baseline = budget_ledger_with_owned_arbitration_policy(&pressure);
        let candidate = MermaidBudgetLedger::new(&pressure);
        assert_eq!(candidate, baseline);
        assert_eq!(
            serde_json::to_string(&candidate).unwrap(),
            serde_json::to_string(&baseline).unwrap()
        );

        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (baseline, candidate) = if round % 2 == 0 {
                (measure(&pressure, true), measure(&pressure, false))
            } else {
                let candidate = measure(&pressure, false);
                let baseline = measure(&pressure, true);
                (baseline, candidate)
            };
            assert_eq!((baseline.1, baseline.2), (candidate.1, candidate.2));
            baseline_ns.push(baseline.0);
            candidate_ns.push(candidate.0);
        }

        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let candidate_over_baseline = candidate_median_ns as f64 / baseline_median_ns as f64;
        let improvement_pct = (1.0 - candidate_over_baseline) * 100.0;

        println!(
            "PERF budget_arbitration_policy_borrow baseline_median_ns={baseline_median_ns} candidate_median_ns={candidate_median_ns} candidate_over_baseline={candidate_over_baseline:.6} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS}"
        );
        println!(
            "PERF budget_arbitration_policy_borrow baseline_ns={baseline_ns:?} candidate_ns={candidate_ns:?}"
        );
    }

    #[test]
    fn budget_broker_events_capture_remaining_total_at_event_time() {
        let pressure = MermaidNativePressureSignals::default().into_report();
        let mut broker = crate::MermaidBudgetLedger::new(&pressure);

        assert_eq!(broker.events.len(), 4);
        assert!(
            broker
                .events
                .iter()
                .take(3)
                .all(|event| event.kind == "allocate" && event.remaining_total_ms == 120)
        );
        assert_eq!(broker.events[3].kind, "policy_note");
        assert_eq!(broker.events[3].remaining_total_ms, 120);

        broker.record_parse(24);

        let parse_consume = broker
            .events
            .iter()
            .find(|event| event.kind == "consume" && event.stage.as_deref() == Some("parse"))
            .expect("parse consume event should be emitted");
        assert_eq!(parse_consume.used_ms, Some(24));
        assert_eq!(parse_consume.remaining_total_ms, 96);

        let layout_rebalance = broker
            .events
            .iter()
            .find(|event| event.kind == "rebalance" && event.stage.as_deref() == Some("layout"))
            .expect("layout rebalance event should be emitted");
        assert_eq!(layout_rebalance.remaining_total_ms, 96);

        let accounting = broker
            .events
            .iter()
            .find(|event| event.kind == "accounting")
            .expect("accounting event should be emitted");
        assert_eq!(accounting.used_ms, Some(24));
        assert_eq!(accounting.remaining_total_ms, 96);
    }

    #[test]
    fn pressure_tier_boundary_quantization_is_deterministic() {
        // Exact boundary values for tier transitions
        let cases: Vec<(u16, bool, MermaidPressureTier)> = vec![
            (0, true, MermaidPressureTier::Nominal),
            (349, true, MermaidPressureTier::Nominal),
            (350, true, MermaidPressureTier::Elevated),
            (649, true, MermaidPressureTier::Elevated),
            (650, true, MermaidPressureTier::High),
            (849, true, MermaidPressureTier::High),
            (850, true, MermaidPressureTier::Critical),
            (1000, true, MermaidPressureTier::Critical),
            (500, false, MermaidPressureTier::Unknown),
        ];
        for (score, telemetry, expected) in cases {
            assert_eq!(
                MermaidPressureTier::from_quantized_score(score, telemetry),
                expected,
                "score={score}, telemetry={telemetry}"
            );
        }
    }

    #[test]
    fn budget_allocation_varies_deterministically_by_pressure_tier() {
        let tiers_and_budgets: Vec<(MermaidPressureTier, u64)> = vec![
            (MermaidPressureTier::Nominal, 250),
            (MermaidPressureTier::Elevated, 180),
            (MermaidPressureTier::High, 120),
            (MermaidPressureTier::Unknown, 120),
            (MermaidPressureTier::Critical, 80),
        ];
        for (tier, expected_total) in tiers_and_budgets {
            let pressure = MermaidPressureReport {
                tier,
                telemetry_available: true,
                ..MermaidPressureReport::default()
            };
            let broker = MermaidBudgetLedger::new(&pressure);
            assert_eq!(broker.total_budget_ms, expected_total, "tier={tier:?}");
            // parse + layout + render must sum to total
            let sum =
                broker.parse.allocated_ms + broker.layout.allocated_ms + broker.render.allocated_ms;
            assert_eq!(sum, expected_total, "stage sum mismatch for tier={tier:?}");
            // layout gets the lion's share
            assert!(
                broker.layout.allocated_ms >= broker.parse.allocated_ms,
                "layout should get more than parse for tier={tier:?}"
            );
        }
    }

    #[test]
    fn combined_high_cpu_and_memory_pressure_selects_worst_case_tier() {
        let report = MermaidNativePressureSignals {
            cpu_pressure_permille: Some(700),
            memory_pressure_permille: Some(860),
            io_pressure_permille: Some(200),
            available_parallelism: Some(8),
            rss_mib: Some(64),
        }
        .into_report();
        // 860 is the max signal → Critical
        assert_eq!(report.quantized_score_permille, 860);
        assert_eq!(report.tier, MermaidPressureTier::Critical);
    }

    #[test]
    fn all_stages_exceeding_budget_marks_global_exhaustion() {
        let pressure = MermaidNativePressureSignals {
            cpu_pressure_permille: Some(100),
            ..MermaidNativePressureSignals::default()
        }
        .into_report();
        let mut broker = MermaidBudgetLedger::new(&pressure);
        assert_eq!(broker.total_budget_ms, 250);

        // Exceed every stage
        broker.record_parse(200);
        assert!(broker.parse.exceeded);
        broker.record_layout(200);
        assert!(broker.layout.exceeded);
        broker.record_render(200);
        assert!(broker.render.exceeded);
        assert!(broker.exhausted);
        assert_eq!(broker.remaining_total_ms, 0);
        // Event trail records exhaustion
        assert!(
            broker
                .events
                .iter()
                .any(|e| e.kind == "accounting" && e.exceeded),
            "should have at least one exhaustion accounting event"
        );
    }

    #[test]
    fn rebalance_gives_layout_three_quarters_of_remaining_budget() {
        let pressure = MermaidPressureReport {
            tier: MermaidPressureTier::Nominal,
            telemetry_available: true,
            ..MermaidPressureReport::default()
        };
        let mut broker = MermaidBudgetLedger::new(&pressure);
        // Nominal: total=250, parse=50, layout=150, render=50
        assert_eq!(broker.total_budget_ms, 250);

        // Fast parse uses only 10ms
        broker.record_parse(10);
        // Remaining = 250 - 10 = 240
        // Render tail = ceil(240/4) = 60
        // Layout = 240 - 60 = 180
        assert_eq!(broker.layout.allocated_ms, 180);
        assert_eq!(broker.render.allocated_ms, 60);
    }

    #[test]
    fn scale_budget_handles_edge_cases() {
        // Zero allocated still returns at least 1
        assert_eq!(scale_budget(200, 0, 250), 1);
        // Equal to baseline returns default
        assert_eq!(scale_budget(200, 250, 250), 200);
        // Double baseline doubles budget
        assert_eq!(scale_budget(200, 500, 250), 400);
        // Very small allocation scales down proportionally
        assert_eq!(scale_budget(4000, 25, 250), 400);
    }

    /// No output-affecting budget decision may move when the MEASURED parse time moves.
    ///
    /// The four accessors below all reach rendered output: three become `LayoutGuardrails` (and
    /// through `estimate_layout_cost` decide which layout algorithm actually runs), and
    /// `should_simplify_render` swaps the CLI's theme. Before this was fixed they read
    /// `layout.allocated_ms` / `render.allocated_ms`, which `rebalance_after_parse` recomputes
    /// from `parse.used_ms` — so on a nominal-tier host the layout guardrail ranged over
    /// 180ms (10ms parse) down to 37ms (200ms parse), and the 200ms arm additionally flipped
    /// `should_simplify_render` to true. Identical input, identical binary, different output,
    /// selected by how busy the machine was.
    ///
    /// The 10ms arm is the control: it is a real recorded parse, so a naive fix that simply
    /// ignored `record_parse` entirely would still have to keep the arms equal to each other AND
    /// keep the ledger's own accounting intact, which the last block asserts.
    #[test]
    fn budget_decisions_do_not_move_with_measured_parse_time() {
        let pressure = MermaidPressureReport {
            tier: MermaidPressureTier::Nominal,
            telemetry_available: true,
            ..MermaidPressureReport::default()
        };
        let decisions = |parse_ms: u64| {
            let mut broker = MermaidBudgetLedger::new(&pressure);
            broker.record_parse(parse_ms);
            (
                broker.layout_time_budget_ms(),
                broker.layout_iteration_budget(200),
                broker.route_budget(4_000),
                broker.should_simplify_render(),
            )
        };

        let fast = decisions(10);
        let slow = decisions(200);
        assert_eq!(
            fast, slow,
            "budget decisions moved with measured parse time: 10ms parse gave {fast:?}, \
             200ms parse gave {slow:?}"
        );
        // And they match the never-measured plan, so a caller that has not parsed yet agrees too.
        let unmeasured = MermaidBudgetLedger::new(&pressure);
        assert_eq!(
            fast,
            (
                unmeasured.layout_time_budget_ms(),
                unmeasured.layout_iteration_budget(200),
                unmeasured.route_budget(4_000),
                unmeasured.should_simplify_render(),
            )
        );

        // The measurement is still recorded and still rebalances the ledger's accounting — the fix
        // decouples decisions from measured time, it does not stop measuring.
        let mut measured = MermaidBudgetLedger::new(&pressure);
        measured.record_parse(200);
        assert_eq!(measured.parse.used_ms, 200);
        assert_eq!(
            measured.layout.allocated_ms, 37,
            "remaining 250-200=50, render tail ceil(50/4)=13, layout 50-13"
        );
        assert!(
            measured
                .events
                .iter()
                .any(|event| event.kind == "rebalance" && event.stage.as_deref() == Some("layout")),
            "parse arbitration must still appear in the event trail"
        );
    }

    #[test]
    fn should_simplify_render_triggers_on_high_pressure_or_low_render_budget() {
        // High pressure → simplify
        let pressure_high = MermaidPressureReport {
            tier: MermaidPressureTier::High,
            telemetry_available: true,
            ..MermaidPressureReport::default()
        };
        let broker_high = MermaidBudgetLedger::new(&pressure_high);
        assert!(broker_high.should_simplify_render());

        // Critical → simplify
        let pressure_crit = MermaidPressureReport {
            tier: MermaidPressureTier::Critical,
            telemetry_available: true,
            ..MermaidPressureReport::default()
        };
        let broker_crit = MermaidBudgetLedger::new(&pressure_crit);
        assert!(broker_crit.should_simplify_render());

        // Nominal → no simplification (render budget > 24ms)
        let pressure_nom = MermaidPressureReport {
            tier: MermaidPressureTier::Nominal,
            telemetry_available: true,
            ..MermaidPressureReport::default()
        };
        let broker_nom = MermaidBudgetLedger::new(&pressure_nom);
        assert!(!broker_nom.should_simplify_render());

        // Unknown → simplify, and it does NOT depend on how long the parse took.
        //
        // Pinned because this is a deliberate behavior change, not an accident of the planned-share
        // rewrite. Unknown means `into_report` found no telemetry at all, and it says so in its own
        // note: "pressure tier is unknown and callers should use a conservative policy". Unknown
        // shares High's 120ms total, so the planned render tail is exactly 24ms and trips the
        // `<= 24` rule. The old measured-share rule gave 30ms for a sub-millisecond parse and 24ms
        // or less once the parse passed ~24ms, so a no-telemetry render used to simplify or not
        // according to the clock. It now always takes the conservative branch.
        let pressure_unknown = MermaidPressureReport::default();
        assert_eq!(pressure_unknown.tier, MermaidPressureTier::Unknown);
        let mut broker_unknown = MermaidBudgetLedger::new(&pressure_unknown);
        assert!(broker_unknown.should_simplify_render());
        broker_unknown.record_parse(0);
        assert!(broker_unknown.should_simplify_render());
        broker_unknown.record_parse(90);
        assert!(broker_unknown.should_simplify_render());
    }

    #[test]
    fn budget_ledger_serializes_and_deserializes_roundtrip() {
        let pressure = MermaidNativePressureSignals {
            cpu_pressure_permille: Some(500),
            memory_pressure_permille: Some(300),
            io_pressure_permille: Some(100),
            available_parallelism: Some(4),
            rss_mib: Some(512),
        }
        .into_report();
        let mut broker = MermaidBudgetLedger::new(&pressure);
        broker.record_parse(20);
        broker.record_layout(80);
        broker.record_render(15);

        let json_str =
            serde_json::to_string(&broker).expect("budget ledger should serialize to JSON");
        let roundtrip: MermaidBudgetLedger =
            serde_json::from_str(&json_str).expect("budget ledger should deserialize from JSON");
        assert_eq!(roundtrip.total_budget_ms, broker.total_budget_ms);
        assert_eq!(roundtrip.exhausted, broker.exhausted);
        assert_eq!(roundtrip.pressure_tier, broker.pressure_tier);
        assert_eq!(roundtrip.events.len(), broker.events.len());
        assert_eq!(roundtrip.parse.used_ms, 20);
        assert_eq!(roundtrip.layout.used_ms, 80);
        assert_eq!(roundtrip.render.used_ms, 15);
    }

    #[test]
    fn budget_broker_within_budget_is_not_exhausted() {
        let pressure = MermaidPressureReport {
            tier: MermaidPressureTier::Nominal,
            telemetry_available: true,
            ..MermaidPressureReport::default()
        };
        let mut broker = MermaidBudgetLedger::new(&pressure);
        broker.record_parse(5);
        broker.record_layout(30);
        broker.record_render(10);
        assert!(!broker.exhausted);
        assert!(!broker.parse.exceeded);
        assert!(!broker.layout.exceeded);
        assert!(!broker.render.exceeded);
        assert!(broker.remaining_total_ms > 0);
    }

    #[test]
    fn wasm_frame_overrun_produces_high_pressure() {
        // frame_time 2x budget = 2000 permille, clamped to 1000
        let report = MermaidWasmPressureSignals {
            frame_budget_ms: Some(16),
            frame_time_ms: Some(32),
            event_loop_lag_ms: None,
            worker_saturation_permille: None,
        }
        .into_report();
        assert_eq!(report.quantized_score_permille, 1000);
        assert_eq!(report.tier, MermaidPressureTier::Critical);
    }

    #[test]
    fn wasm_event_loop_lag_scales_pressure() {
        // 10ms lag → 10*50 = 500 permille → Elevated
        let report = MermaidWasmPressureSignals {
            frame_budget_ms: None,
            frame_time_ms: None,
            event_loop_lag_ms: Some(10),
            worker_saturation_permille: None,
        }
        .into_report();
        assert_eq!(report.quantized_score_permille, 500);
        assert_eq!(report.tier, MermaidPressureTier::Elevated);
    }

    #[test]
    fn parallelism_single_core_produces_high_pressure() {
        let report = MermaidNativePressureSignals {
            available_parallelism: Some(1),
            ..MermaidNativePressureSignals::default()
        }
        .into_report();
        assert_eq!(report.quantized_score_permille, 900);
        assert_eq!(report.tier, MermaidPressureTier::Critical);
    }

    #[test]
    fn rss_high_memory_produces_pressure() {
        let report = MermaidNativePressureSignals {
            rss_mib: Some(4096),
            ..MermaidNativePressureSignals::default()
        }
        .into_report();
        // 4096 MiB → 920 permille → Critical
        assert_eq!(report.quantized_score_permille, 920);
        assert_eq!(report.tier, MermaidPressureTier::Critical);
    }

    #[test]
    fn degradation_plan_explain_no_degradation() {
        let plan = MermaidDegradationPlan::default();
        let explanation = plan.explain();
        assert_eq!(explanation.len(), 1);
        assert!(explanation[0].contains("full quality"));
    }

    #[test]
    fn degradation_plan_explain_lists_active_operators() {
        let plan = MermaidDegradationPlan {
            target_fidelity: MermaidFidelity::Compact,
            reduce_decoration: true,
            simplify_routing: true,
            force_glyph_mode: Some(MermaidGlyphMode::Ascii),
            ..MermaidDegradationPlan::default()
        };
        let explanation = plan.explain();
        assert!(explanation.iter().any(|l| l.contains("Decoration reduced")));
        assert!(explanation.iter().any(|l| l.contains("routing simplified")));
        assert!(explanation.iter().any(|l| l.contains("ASCII")));
        assert!(explanation.iter().any(|l| l.contains("Compact")));
        assert!(explanation.iter().any(|l| l.contains("Remediation")));
    }

    #[test]
    fn degradation_plan_is_degraded_detects_any_active_operator() {
        assert!(!MermaidDegradationPlan::default().is_degraded());
        assert!(
            MermaidDegradationPlan {
                reduce_decoration: true,
                ..MermaidDegradationPlan::default()
            }
            .is_degraded()
        );
        assert!(
            MermaidDegradationPlan {
                target_fidelity: MermaidFidelity::Compact,
                ..MermaidDegradationPlan::default()
            }
            .is_degraded()
        );
    }

    #[test]
    fn quality_mode_as_str_is_stable() {
        assert_eq!(MermaidQualityMode::QualityFirst.as_str(), "quality-first");
        assert_eq!(MermaidQualityMode::Auto.as_str(), "auto");
        assert_eq!(MermaidQualityMode::Balanced.as_str(), "balanced");
        assert_eq!(MermaidQualityMode::LatencyFirst.as_str(), "latency-first");
    }

    #[test]
    fn degradation_plan_default_is_no_degradation() {
        let plan = MermaidDegradationPlan::default();
        assert_eq!(plan.target_fidelity, MermaidFidelity::Normal);
        assert!(!plan.hide_labels);
        assert!(!plan.collapse_clusters);
        assert!(!plan.simplify_routing);
        assert!(!plan.reduce_decoration);
        assert!(plan.force_glyph_mode.is_none());
    }

    #[test]
    fn degradation_operator_ordinals_are_unique_and_ascending() {
        let ops = DegradationOperator::all_in_order();
        for pair in ops.windows(2) {
            assert!(
                pair[0].ordinal() < pair[1].ordinal(),
                "{:?} ordinal {} should be < {:?} ordinal {}",
                pair[0],
                pair[0].ordinal(),
                pair[1],
                pair[1].ordinal()
            );
        }
    }

    #[test]
    fn no_degradation_when_everything_is_nominal() {
        let ctx = DegradationContext {
            pressure_tier: MermaidPressureTier::Nominal,
            ..DegradationContext::default()
        };
        let (plan, applied) = crate::compute_degradation_plan_with_trace(&ctx);
        assert!(applied.is_empty());
        assert_eq!(plan.target_fidelity, MermaidFidelity::Normal);
        assert!(!plan.reduce_decoration);
        assert!(!plan.simplify_routing);
        assert!(!plan.hide_labels);
        assert!(!plan.collapse_clusters);
        assert!(plan.force_glyph_mode.is_none());
    }

    #[test]
    fn route_budget_exceeded_triggers_routing_and_decoration() {
        let ctx = DegradationContext {
            pressure_tier: MermaidPressureTier::Nominal,
            route_budget_exceeded: true,
            ..DegradationContext::default()
        };
        let (plan, applied) = crate::compute_degradation_plan_with_trace(&ctx);
        assert!(plan.simplify_routing);
        assert!(plan.reduce_decoration);
        assert_eq!(plan.target_fidelity, MermaidFidelity::Compact);
        assert!(applied.contains(&DegradationOperator::SimplifyRouting));
        assert!(applied.contains(&DegradationOperator::ReduceDecoration));
    }

    #[test]
    fn high_pressure_alone_triggers_decoration_reduction() {
        let ctx = DegradationContext {
            pressure_tier: MermaidPressureTier::High,
            ..DegradationContext::default()
        };
        let (plan, applied) = crate::compute_degradation_plan_with_trace(&ctx);
        assert!(plan.reduce_decoration);
        assert!(applied.contains(&DegradationOperator::ReduceDecoration));
        // No budget exceeded → no other operators
        assert!(!plan.simplify_routing);
        assert_eq!(plan.target_fidelity, MermaidFidelity::Normal);
    }

    #[test]
    fn critical_pressure_with_time_exceeded_drops_to_outline() {
        let ctx = DegradationContext {
            pressure_tier: MermaidPressureTier::Critical,
            time_budget_exceeded: true,
            node_limit_exceeded: true,
            ..DegradationContext::default()
        };
        let (plan, applied) = crate::compute_degradation_plan_with_trace(&ctx);
        assert_eq!(plan.target_fidelity, MermaidFidelity::Outline);
        assert!(plan.reduce_decoration);
        assert!(plan.hide_labels);
        assert!(plan.collapse_clusters);
        assert!(applied.contains(&DegradationOperator::DowngradeToOutline));
    }

    #[test]
    fn degradation_operator_application_is_deterministic() {
        let ctx = DegradationContext {
            pressure_tier: MermaidPressureTier::High,
            route_budget_exceeded: true,
            layout_budget_exceeded: true,
            time_budget_exceeded: true,
            node_limit_exceeded: true,
            edge_limit_exceeded: true,
        };
        let (plan1, applied1) = crate::compute_degradation_plan_with_trace(&ctx);
        let (plan2, applied2) = crate::compute_degradation_plan_with_trace(&ctx);
        assert_eq!(plan1, plan2);
        assert_eq!(applied1, applied2);
    }

    #[test]
    fn degradation_operators_apply_in_canonical_order() {
        let ctx = DegradationContext {
            pressure_tier: MermaidPressureTier::Critical,
            route_budget_exceeded: true,
            time_budget_exceeded: true,
            node_limit_exceeded: true,
            ..DegradationContext::default()
        };
        let (_, applied) = crate::compute_degradation_plan_with_trace(&ctx);
        for pair in applied.windows(2) {
            assert!(
                pair[0].ordinal() < pair[1].ordinal(),
                "operators should be applied in ordinal order"
            );
        }
    }

    #[test]
    fn guard_report_default_has_no_limits_exceeded() {
        let report = MermaidGuardReport::default();
        assert!(!report.node_limit_exceeded);
        assert!(!report.edge_limit_exceeded);
        assert!(!report.limits_exceeded);
        assert!(!report.budget_exceeded);
        assert!(!report.route_budget_exceeded);
        assert!(!report.layout_budget_exceeded);
    }

    #[test]
    fn mermaid_fallback_policy_defaults_match_contract() {
        let policy = MermaidFallbackPolicy::default();
        assert_eq!(policy.unsupported_diagram, MermaidFallbackAction::Error);
        assert_eq!(policy.unsupported_directive, MermaidFallbackAction::Warn);
        assert_eq!(policy.unsupported_style, MermaidFallbackAction::Warn);
        assert_eq!(policy.unsupported_link, MermaidFallbackAction::Warn);
        assert_eq!(policy.unsupported_feature, MermaidFallbackAction::Warn);
    }

    #[test]
    fn parse_mermaid_js_config_requires_object_root() {
        let parsed = parse_mermaid_js_config_value(&json!("not-an-object"));
        assert_eq!(parsed.errors.len(), 1);
        assert_eq!(parsed.errors[0].field, "$");
        assert!(parsed.errors[0].message.contains("JSON object"));
    }

    #[test]
    fn parse_mermaid_js_config_accepts_case_insensitive_direction() {
        let parsed = parse_mermaid_js_config_value(&json!({
            "flowchart": { "direction": "lr" }
        }));

        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.config.flowchart_direction, Some(GraphDirection::LR));
    }

    #[test]
    fn parse_mermaid_js_config_emits_warning_for_start_on_load() {
        let parsed = parse_mermaid_js_config_value(&json!({
            "startOnLoad": true
        }));

        assert!(parsed.errors.is_empty());
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.message.contains("startOnLoad"))
        );
    }

    #[test]
    fn parse_mermaid_js_config_maps_high_contrast_theme_to_palette() {
        let parsed = parse_mermaid_js_config_value(&json!({
            "theme": "high-contrast"
        }));

        assert!(parsed.errors.is_empty());
        assert_eq!(parsed.config.palette, DiagramPalettePreset::HighContrast);
    }

    #[test]
    fn to_init_parse_converts_config_errors_to_parse_errors() {
        let parsed = parse_mermaid_js_config_value(&json!({
            "theme": 123
        }));
        let init_parse = to_init_parse(parsed);

        assert_eq!(init_parse.errors.len(), 1);
        assert!(matches!(init_parse.errors[0], MermaidError::Parse { .. }));
        if let MermaidError::Parse {
            message, expected, ..
        } = &init_parse.errors[0]
        {
            assert!(message.contains("theme"));
            assert_eq!(expected, &vec!["a valid Mermaid config value".to_string()]);
        }
    }

    #[test]
    fn diagnostic_severity_string_and_emoji_mappings_are_stable() {
        let expectations = [
            (DiagnosticSeverity::Hint, "hint", "💡"),
            (DiagnosticSeverity::Info, "info", "ℹ️"),
            (DiagnosticSeverity::Warning, "warning", "⚠️"),
            (DiagnosticSeverity::Error, "error", "❌"),
        ];

        for (severity, expected_str, expected_emoji) in expectations {
            assert_eq!(severity.as_str(), expected_str);
            assert_eq!(severity.emoji(), expected_emoji);
        }
    }

    #[test]
    fn diagnostic_category_string_mappings_are_stable() {
        let expectations = [
            (DiagnosticCategory::Lexer, "lexer"),
            (DiagnosticCategory::Parser, "parser"),
            (DiagnosticCategory::Semantic, "semantic"),
            (DiagnosticCategory::Recovery, "recovery"),
            (DiagnosticCategory::Inference, "inference"),
            (DiagnosticCategory::Compatibility, "compatibility"),
        ];

        for (category, expected) in expectations {
            assert_eq!(category.as_str(), expected);
        }
    }

    #[test]
    fn diagnostic_with_related_records_location() {
        let related_span = sample_span(11, 2, 5);
        let diagnostic = Diagnostic::warning("duplicate node")
            .with_category(DiagnosticCategory::Semantic)
            .with_related("first definition", related_span);

        assert_eq!(diagnostic.related.len(), 1);
        assert_eq!(diagnostic.related[0].message, "first definition");
        assert_eq!(diagnostic.related[0].span, related_span);
    }

    #[test]
    fn structured_diagnostic_from_diagnostic_sets_coordinates() {
        let diagnostic = Diagnostic::warning("implicit edge recovered")
            .with_category(DiagnosticCategory::Recovery)
            .with_span(sample_span(12, 6, 9))
            .with_suggestion("specify explicit arrow type");

        let structured = StructuredDiagnostic::from_diagnostic(&diagnostic);
        assert_eq!(structured.error_code, "mermaid/diag/recovery");
        assert_eq!(structured.severity, "warning");
        assert_eq!(structured.source_line, Some(12));
        assert_eq!(structured.source_column, Some(6));
        assert_eq!(
            structured.remediation_hint.as_deref(),
            Some("specify explicit arrow type")
        );
    }

    #[test]
    fn structured_diagnostic_builder_methods_are_chainable() {
        let structured = StructuredDiagnostic::default()
            .with_rule_id("FM001")
            .with_confidence(0.92)
            .with_remediation_hint("replace invalid arrow");

        assert_eq!(structured.rule_id.as_deref(), Some("FM001"));
        assert_eq!(structured.confidence, Some(0.92));
        assert_eq!(
            structured.remediation_hint.as_deref(),
            Some("replace invalid arrow")
        );
    }

    #[test]
    fn structured_diagnostic_from_validation_error_has_no_expected_hint() {
        let validation_error = MermaidError::Validation {
            message: "invalid relationship cardinality".to_string(),
            span: sample_span(3, 8, 11),
        };
        let structured = StructuredDiagnostic::from_error(&validation_error);
        assert_eq!(structured.error_code, "mermaid/error/validation");
        assert_eq!(structured.severity, "error");
        assert_eq!(structured.remediation_hint, None);
    }

    #[test]
    fn ir_helpers_find_node_and_batch_add_diagnostics() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            ..Default::default()
        });
        ir.add_diagnostics(vec![
            Diagnostic::hint("hint"),
            Diagnostic::info("info"),
            Diagnostic::warning("warning"),
            Diagnostic::error("error"),
        ]);

        assert_eq!(ir.find_node_index("A"), Some(0));
        assert_eq!(ir.find_node("B").map(|node| node.id.as_str()), Some("B"));
        assert_eq!(ir.find_node_index("missing"), None);

        let counts = ir.diagnostic_counts();
        assert_eq!(counts.hints, 1);
        assert_eq!(counts.infos, 1);
        assert_eq!(counts.warnings, 1);
        assert_eq!(counts.errors, 1);
        assert_eq!(counts.total(), 4);
    }

    #[test]
    fn ir_roundtrip_single_node_and_edge() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.labels.push(IrLabel {
            text: "hello".to_string(),
            span: sample_span(1, 1, 5),
        });
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            label: Some(IrLabelId(0)),
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(0)),
            arrow: ArrowType::Arrow,
            label: Some(IrLabelId(0)),
            span: sample_span(2, 1, 6),
            extras: None,
            inline_style: None,
        });

        let encoded = serde_json::to_string(&ir).expect("serialize ir");
        let decoded: MermaidDiagramIr = serde_json::from_str(&encoded).expect("deserialize ir");
        assert_eq!(decoded, ir);
    }

    #[test]
    fn ir_roundtrip_handles_large_node_count() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        for index in 0..1_000 {
            ir.nodes.push(IrNode {
                id: format!("N{index}"),
                ..Default::default()
            });
        }

        let encoded = serde_json::to_string(&ir).expect("serialize large ir");
        let decoded: MermaidDiagramIr =
            serde_json::from_str(&encoded).expect("deserialize large ir");
        assert_eq!(decoded.nodes.len(), 1_000);
        assert_eq!(decoded, ir);
    }

    #[test]
    fn c4_card_wraps_complete_content_in_readable_bounded_rows() {
        let description = "Authenticates incoming requests, validates payloads, and coordinates customer workflows across the platform.";
        let meta = super::IrC4NodeMeta {
            element_type: "container".to_string(),
            technology: Some("Rust / Axum / OpenTelemetry".to_string()),
            description: Some(description.to_string()),
        };
        let metrics = super::FontMetrics::default_metrics();
        let card = super::C4CardLayout::new(
            &meta,
            "Public API",
            NodeShape::Rounded,
            &metrics,
            None,
            None,
        );
        assert!(card.width >= 180.0 && card.width <= 315.0);
        let body: Vec<_> = card
            .rows
            .iter()
            .filter(|row| row.kind == super::C4CardRowKind::Description)
            .collect();
        assert!(
            body.len() >= 3,
            "a paragraph must wrap rather than stretch the card"
        );
        assert_eq!(
            body.iter()
                .map(|row| row.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            description
        );
        for row in &card.rows {
            assert!(row.font_size >= 11.0, "default card text must stay legible");
            assert!(row.center_y - row.font_size * 0.5 >= card.padding);
            assert!(row.center_y + row.font_size * 0.5 <= card.height - card.padding);
            assert!(
                metrics.estimate_preserved_width(
                    &row.text,
                    row.font_size,
                    metrics.avg_char_width()
                ) <= card.width - card.padding * 2.0
            );
        }
        for pair in card.rows.windows(2) {
            assert!(
                pair[0].center_y + pair[0].font_size * 0.5
                    < pair[1].center_y - pair[1].font_size * 0.5
            );
        }
    }

    #[test]
    fn c4_card_preserves_authored_blank_lines_and_unicode_words() {
        let description = "First line\n\n世界世界世界世界世界世界世界世界世界世界世界世界\nCafe\u{301} 👨\u{200d}👩\u{200d}👧";
        let meta = super::IrC4NodeMeta {
            description: Some(description.to_string()),
            ..Default::default()
        };
        let card = super::C4CardLayout::new(
            &meta,
            "Name",
            NodeShape::Rounded,
            &super::FontMetrics::default(),
            Some(180.0),
            None,
        );
        let body: Vec<_> = card
            .rows
            .iter()
            .filter(|row| row.kind == super::C4CardRowKind::Description)
            .map(|row| row.text.as_str())
            .collect();
        assert!(
            body.contains(&""),
            "the authored paragraph break must survive"
        );
        assert_eq!(
            body.join("").split_whitespace().collect::<String>(),
            description.split_whitespace().collect::<String>()
        );
        assert!(body.iter().any(|line| line.contains("Cafe\u{301}")));
        assert!(
            body.iter()
                .any(|line| line.contains("👨\u{200d}👩\u{200d}👧"))
        );
    }

    #[test]
    fn c4_database_text_stays_between_the_cylinder_caps() {
        let meta = super::IrC4NodeMeta {
            element_type: "container_db".to_string(),
            technology: Some("PostgreSQL".to_string()),
            description: Some(
                "Stores customer profiles and a complete audit trail for every account change."
                    .to_string(),
            ),
        };
        let card = super::C4CardLayout::new(
            &meta,
            "Customer records",
            NodeShape::Cylinder,
            &super::FontMetrics::default(),
            None,
            None,
        );
        assert!(card.rows.len() >= 6);
        for row in card.rows {
            assert!(row.center_y - row.font_size * 0.5 > card.height * 0.2);
            assert!(row.center_y + row.font_size * 0.5 < card.height * 0.9);
        }
    }

    #[test]
    fn c4_card_width_holds_the_longest_stereotype_on_one_line() {
        // Regression guard: `external_container_queue` is the longest C4 type string, so
        // `<<external_container_queue>>` is the widest `<<type>>` mermaid draws. It is a single
        // token mermaid never wraps, so C4CardLayout must keep it on ONE row AND size the card at
        // least as wide as that one line (not merely refuse to wrap it). Checked for every font
        // preset and both the rectangular and slanted (queue) shapes.
        let meta = super::IrC4NodeMeta {
            element_type: "external_container_queue".to_string(),
            technology: None,
            description: None,
        };
        for preset in [
            super::FontPreset::SystemUi,
            super::FontPreset::SansSerif,
            super::FontPreset::Serif,
            super::FontPreset::Monospace,
            super::FontPreset::Condensed,
        ] {
            let metrics = super::FontMetrics::new(super::FontMetricsConfig {
                preset,
                ..Default::default()
            });
            for shape in [NodeShape::Rounded, NodeShape::Parallelogram] {
                let card = super::C4CardLayout::new(&meta, "Queue", shape, &metrics, None, None);
                let stereotype_rows: Vec<&super::C4CardRow> = card
                    .rows
                    .iter()
                    .filter(|row| row.kind == super::C4CardRowKind::Stereotype)
                    .collect();
                assert_eq!(
                    stereotype_rows.len(),
                    1,
                    "{preset:?}/{shape:?}: the `<<..>>` stereotype must stay one row, got {}",
                    stereotype_rows.len()
                );
                let row = stereotype_rows[0];
                assert_eq!(row.text, "<<external_container_queue>>");
                let measured = metrics.estimate_preserved_width(
                    &row.text,
                    row.font_size,
                    metrics.avg_char_width(),
                );
                assert!(
                    card.width >= measured,
                    "{preset:?}/{shape:?}: card width {} is narrower than the one-line stereotype {measured}",
                    card.width
                );
            }
        }
    }

    #[test]
    fn c4_card_wide_glyphs_fit_inside_queue_slants_for_every_font_preset() {
        let description = "m".repeat(72) + " " + &"W".repeat(72);
        let meta = super::IrC4NodeMeta {
            element_type: "container_queue".to_string(),
            technology: Some("A message transport with wide metadata".to_string()),
            description: Some(description.clone()),
        };
        for preset in [
            super::FontPreset::SystemUi,
            super::FontPreset::SansSerif,
            super::FontPreset::Serif,
            super::FontPreset::Monospace,
            super::FontPreset::Condensed,
        ] {
            let metrics = super::FontMetrics::new(super::FontMetricsConfig {
                preset,
                ..Default::default()
            });
            for shape in [NodeShape::Rounded, NodeShape::Parallelogram] {
                let card = super::C4CardLayout::new(
                    &meta,
                    "Message dispatch",
                    shape,
                    &metrics,
                    None,
                    None,
                );
                let inset = if shape == NodeShape::Parallelogram {
                    card.width * super::SLANTED_SHAPE_INSET_RATIO
                } else {
                    0.0
                };
                let available = card.width - 2.0 * (card.padding + inset);
                for row in &card.rows {
                    let measured = metrics.estimate_preserved_width(
                        &row.text,
                        row.font_size,
                        metrics.avg_char_width(),
                    );
                    assert!(
                        measured <= available,
                        "{preset:?}/{shape:?}: row {:?} exceeds its silhouette: {measured} > {available}",
                        row.text
                    );
                }
                let body = card
                    .rows
                    .iter()
                    .filter(|row| row.kind == super::C4CardRowKind::Description)
                    .map(|row| row.text.as_str())
                    .collect::<String>();
                assert_eq!(
                    body.split_whitespace().collect::<String>(),
                    description.split_whitespace().collect::<String>()
                );
            }
        }
    }

    #[test]
    fn c4_card_font_override_scales_every_row_and_invalid_values_fall_back() {
        let meta = super::IrC4NodeMeta {
            element_type: "container".to_string(),
            technology: Some("Rust".to_string()),
            description: Some("A small service".to_string()),
        };
        let metrics = super::FontMetrics::monospace(15.0);
        let ordinary =
            super::C4CardLayout::new(&meta, "API", NodeShape::Rounded, &metrics, None, None);
        let large = super::C4CardLayout::new(
            &meta,
            "API",
            NodeShape::Rounded,
            &metrics,
            None,
            Some("30px"),
        );
        assert!(large.width > ordinary.width && large.height > ordinary.height);
        assert!(large.rows.iter().all(|row| row.font_size == 30.0));
        for invalid in ["0", "-4", "NaN", "inf", "900", "url(bad)"] {
            assert_eq!(
                super::C4CardLayout::new(
                    &meta,
                    "API",
                    NodeShape::Rounded,
                    &metrics,
                    Some(f32::NAN),
                    Some(invalid)
                ),
                ordinary
            );
        }
    }

    #[test]
    fn er_columns_leave_space_for_measured_default_key_rows() {
        let members = vec![
            IrEntityAttribute {
                data_type: "string".to_string(),
                name: "customer_id".to_string(),
                keys: vec![IrAttributeKey::Pk],
                comment: None,
            },
            IrEntityAttribute {
                data_type: "string".to_string(),
                name: "display_name".to_string(),
                ..Default::default()
            },
        ];
        let metrics = super::FontMetrics::default_metrics();
        let (columns, right_edge) = super::er_cell_columns(
            &members,
            &metrics,
            12.0 / metrics.font_size(),
            super::er_cell_gutter(12.0),
        );
        // Chromium system-ui glyph bounds from the actual default SVG, independent of the
        // estimator being tested. Type/name/key must remain distinct readable cells.
        assert!(columns[1] - columns[0] - 40.046_875 >= 8.0);
        assert!(columns[2] - columns[1] - 82.640_625 >= 8.0);
        assert!(right_edge + 8.0 - columns[2] >= 18.794_922);
        let mut reversed = members.clone();
        reversed.reverse();
        assert_eq!(
            (columns, right_edge),
            super::er_cell_columns(
                &reversed,
                &metrics,
                12.0 / metrics.font_size(),
                super::er_cell_gutter(12.0),
            ),
            "column widths come from every row, independent of attribute order"
        );
    }

    #[test]
    fn er_columns_keep_exact_monospace_advances_and_skip_empty_columns() {
        let metrics = super::FontMetrics::monospace(12.0);
        let gutter = super::er_cell_gutter(12.0);
        let mut members = vec![IrEntityAttribute {
            data_type: "int".to_string(),
            name: "customer_id".to_string(),
            ..Default::default()
        }];
        let (plain, right_edge) = super::er_cell_columns(&members, &metrics, 1.0, gutter);
        assert_eq!(plain[1], metrics.estimate_width("int") + gutter);
        assert_eq!(right_edge, plain[1] + metrics.estimate_width("customer_id"));
        assert_eq!(plain[2], plain[3], "absent keys do not allocate a column");

        members[0].keys = vec![IrAttributeKey::Pk, IrAttributeKey::Fk];
        let (keyed, _) = super::er_cell_columns(&members, &metrics, 1.0, gutter);
        assert_eq!(plain[1], keyed[1], "monospace bold does not widen glyphs");
        assert_eq!(plain[2], keyed[2]);
        assert!(
            keyed[3] > keyed[2],
            "composite keys reserve one complete cell"
        );
    }

    #[test]
    fn er_card_preserves_complete_columns_and_authored_rows() {
        let members = vec![
            IrEntityAttribute {
                data_type: "m".repeat(23),
                name: "customer_reference".to_owned(),
                keys: vec![IrAttributeKey::Pk, IrAttributeKey::Fk],
                comment: Some("Ledger key\n\nLast note".to_owned()),
            },
            IrEntityAttribute {
                data_type: "string".to_owned(),
                name: "account_status".to_owned(),
                comment: Some("Final attribute must remain visible".to_owned()),
                ..Default::default()
            },
        ];
        for preset in [
            super::FontPreset::SystemUi,
            super::FontPreset::Monospace,
            super::FontPreset::Condensed,
        ] {
            let metrics = super::FontMetrics::new(super::FontMetricsConfig {
                preset,
                ..Default::default()
            });
            let card = super::ErCardLayout::new(&members, "Customer\nrecords", &metrics, None, 8.0);
            for value in [
                "Customer",
                "records",
                "customer_reference",
                "PK,FK",
                "Ledger key",
                "Last note",
                "account_status",
                "Final attribute must remain visible",
            ] {
                assert!(
                    card.text.iter().any(|run| run.text == value),
                    "{preset:?}: lost {value}"
                );
            }
            let first_note = card
                .text
                .iter()
                .find(|run| run.text == "Ledger key")
                .unwrap();
            let last_note = card
                .text
                .iter()
                .find(|run| run.text == "Last note")
                .unwrap();
            assert!(
                last_note.center_y - first_note.center_y >= first_note.font_size * 3.0 - 0.01,
                "an authored blank line must retain its vertical space"
            );
            for run in &card.text {
                assert!(!run.text.contains('\n'));
                assert!(run.center_y - run.font_size * 0.5 > 0.0);
                assert!(run.center_y + run.font_size * 0.5 < card.height);
                let Some(column) = run.column else {
                    assert!(run.center_y + run.font_size * 0.5 < card.header_height);
                    continue;
                };
                assert!(run.center_y - run.font_size * 0.5 > card.header_height);
                let width = if preset == super::FontPreset::Monospace {
                    metrics.estimate_width(&run.text) * run.font_size / metrics.font_size()
                } else {
                    metrics.estimate_preserved_width(
                        &run.text,
                        run.font_size,
                        metrics.avg_char_width(),
                    ) * if run.emphasized { 1.18 } else { 1.0 }
                };
                let left = super::ErCardLayout::PADDING_X + card.column_offsets[column];
                let right = if column == 3 {
                    card.width - super::ErCardLayout::PADDING_X
                } else {
                    super::ErCardLayout::PADDING_X + card.column_offsets[column + 1]
                        - super::er_cell_gutter(run.font_size)
                };
                assert!(
                    left + width <= right + 0.01,
                    "{preset:?}: column {column} collides or escapes the card: {}",
                    run.text
                );
            }
        }
    }

    #[test]
    fn er_card_font_overrides_scale_complete_rows_and_reject_invalid_sizes() {
        let members: Vec<_> = (0..12)
            .map(|index| IrEntityAttribute {
                data_type: "string".to_owned(),
                name: format!("field_{index}"),
                ..Default::default()
            })
            .collect();
        let metrics = super::FontMetrics::default_metrics();
        let base = super::ErCardLayout::new(&members, "Account", &metrics, None, 8.0);
        let enlarged = super::ErCardLayout::new(&members, "Account", &metrics, Some("30px"), 8.0);
        assert!(enlarged.width > base.width);
        assert!(enlarged.height > base.height);
        assert_eq!(enlarged.text.len(), base.text.len());
        assert!(enlarged.text.iter().all(|run| run.font_size == 30.0));
        for invalid in ["0", "-1", "NaN", "900px", "24pt"] {
            assert_eq!(
                super::ErCardLayout::new(&members, "Account", &metrics, Some(invalid), 8.0),
                base,
                "unsupported size {invalid} must agree with the renderer fallback"
            );
        }
        let spacious = super::FontMetrics::new(super::FontMetricsConfig {
            line_height: 1.8,
            ..metrics.config().clone()
        });
        let spaced = super::ErCardLayout::new(&members, "Account", &spacious, None, 8.0);
        assert!(spaced.height > base.height);
        assert_eq!(spaced.text.len(), base.text.len());
        let centers: Vec<_> = spaced
            .text
            .iter()
            .filter(|run| run.column == Some(1))
            .map(|run| run.center_y)
            .collect();
        assert!(centers.windows(2).all(|rows| rows[1] - rows[0] > 20.0));
    }

    #[test]
    fn er_attribute_bands_keep_multiline_cells_together_without_covering_the_header() {
        let members = vec![
            IrEntityAttribute {
                data_type: "uuid".into(),
                name: "id".into(),
                keys: vec![IrAttributeKey::Pk],
                ..Default::default()
            },
            IrEntityAttribute {
                data_type: "string".into(),
                name: "address".into(),
                comment: Some("First line\n\nLast line".into()),
                ..Default::default()
            },
            IrEntityAttribute {
                data_type: "string".into(),
                name: "status".into(),
                ..Default::default()
            },
        ];
        for line_height in [1.3, 1.5, 2.4] {
            let metrics = super::FontMetrics::new(super::FontMetricsConfig {
                line_height,
                ..Default::default()
            });
            for declared in [None, Some("30px")] {
                let card = super::ErCardLayout::new(&members, "Account", &metrics, declared, 8.0);
                assert_eq!(card.attribute_rows.len(), members.len());
                for row in &card.attribute_rows {
                    assert!(row.top >= card.header_height);
                    assert!(row.height > 0.0 && row.top + row.height < card.height);
                }
                for adjacent in card.attribute_rows.windows(2) {
                    assert!(adjacent[0].top + adjacent[0].height <= adjacent[1].top + 0.01);
                }
                for run in card.text.iter().filter(|run| run.column.is_some()) {
                    let containing: Vec<_> = card
                        .attribute_rows
                        .iter()
                        .filter(|row| {
                            run.center_y - run.font_size * 0.5 >= row.top
                                && run.center_y + run.font_size * 0.5 <= row.top + row.height
                        })
                        .collect();
                    assert_eq!(containing.len(), 1, "a cell must belong to one full row");
                    if matches!(run.text.as_str(), "address" | "First line" | "Last line") {
                        assert_eq!(containing[0], &card.attribute_rows[1]);
                    } else if run.text == "status" {
                        assert_eq!(containing[0], &card.attribute_rows[2]);
                    }
                }
            }
        }
        let empty = super::ErCardLayout::new(
            &[],
            "Empty",
            &super::FontMetrics::default_metrics(),
            None,
            8.0,
        );
        assert!(empty.attribute_rows.is_empty());
    }

    #[test]
    fn er_card_surfaces_keep_light_dark_and_high_contrast_text_readable() {
        for (fill, border, text) in [
            ("#f8fafc", "#7c8da5", "#1e293b"),
            ("#1e293b", "#64748b", "#f8fafc"),
            ("#ffffff", "#000000", "#000000"),
            ("#003366", "#ffffff", "#ffffff"),
        ] {
            let palette = super::ErCardPalette::new(fill, border, text).unwrap();
            assert_ne!(palette.header_fill, fill);
            assert_ne!(palette.alternate_fill, fill);
            assert_ne!(palette.header_fill, palette.alternate_fill);
            let text_luminance =
                super::shape_color_luminance(super::mindmap::hex_rgb(text).unwrap());
            for paint in [palette.header_fill, palette.alternate_fill] {
                let contrast = super::shape_color_contrast(
                    text_luminance,
                    super::shape_color_luminance(super::mindmap::hex_rgb(&paint).unwrap()),
                );
                assert!(contrast >= 7.0, "{text} on {paint}: {contrast}");
            }
        }
        for fill in ["none", "transparent", "url(#paint)", "rgba(0,0,0,.5)"] {
            assert!(super::ErCardPalette::new(fill, "#000", "#000").is_none());
        }
        assert!(super::ErCardPalette::new("#fff", "#000", "#eee").is_none());
    }

    #[test]
    fn ir_node_members_support_er_attributes() {
        let node = IrNode {
            id: "User".to_string(),
            members: vec![
                IrEntityAttribute {
                    data_type: "int".to_string(),
                    name: "id".to_string(),
                    keys: vec![IrAttributeKey::Pk],
                    comment: Some("primary key".to_string()),
                },
                IrEntityAttribute {
                    data_type: "varchar".to_string(),
                    name: "name".to_string(),
                    keys: Vec::new(),
                    comment: None,
                },
            ],
            ..Default::default()
        };

        assert_eq!(node.members.len(), 2);
        assert_eq!(node.members[0].keys, vec![IrAttributeKey::Pk]);
        assert_eq!(node.members[1].name, "name");
    }

    #[test]
    fn ir_edge_supports_self_loop_and_port_endpoints() {
        let edge = IrEdge {
            from: IrEndpoint::Port(IrPortId(1)),
            to: IrEndpoint::Port(IrPortId(1)),
            arrow: ArrowType::Circle,
            label: Some(IrLabelId(3)),
            span: sample_span(6, 1, 9),
            extras: None,
            inline_style: None,
        };

        assert_eq!(edge.from, edge.to);
        assert_eq!(edge.arrow, ArrowType::Circle);
        assert_eq!(edge.label, Some(IrLabelId(3)));
    }

    #[test]
    fn ir_edge_min_length_defaults_roundtrips_and_bounds_external_hints() {
        let mut edge = IrEdge::default();
        assert_eq!(edge.min_length(), 1);
        assert!(!serde_json::to_string(&edge).unwrap().contains("min_length"));

        edge.extras_mut().min_length = Some(3);
        let encoded = serde_json::to_string(&edge).unwrap();
        let decoded: IrEdge = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, edge);
        assert_eq!(decoded.min_length(), 3);

        edge.extras_mut().min_length = Some(0);
        assert_eq!(edge.min_length(), 1);
        edge.extras_mut().min_length = Some(u8::MAX);
        assert_eq!(edge.min_length(), 10);
        edge.extras_mut().min_length = None;
        assert_eq!(edge.min_length(), 1);
    }

    #[test]
    fn ir_edge_endpoint_markers_roundtrip_without_changing_topology_or_strokes() {
        use super::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as P};

        let ordinary = IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::DoubleDottedArrow,
            ..IrEdge::default()
        };
        assert_eq!(ordinary.endpoint_markers(), None);
        let legacy = serde_json::to_value(&ordinary).unwrap();
        assert!(legacy.get("extras").is_none());
        assert_eq!(serde_json::from_value::<IrEdge>(legacy).unwrap(), ordinary);

        for (marker, spelling) in [
            (M::None, "none"),
            (M::Arrow, "arrow"),
            (M::Circle, "circle"),
            (M::Diamond, "diamond"),
            (M::DiamondOpen, "diamond_open"),
            (M::TriangleOpen, "triangle_open"),
        ] {
            let mut edge = ordinary.clone();
            let markers = P {
                source: marker,
                target: M::None,
            };
            edge.extras_mut().endpoint_markers = Some(markers);
            assert_ne!(
                edge, ordinary,
                "marker-only edits participate in IR equality"
            );
            let encoded = serde_json::to_value(&edge).unwrap();
            assert_eq!(encoded["extras"]["endpoint_markers"]["source"], spelling);
            assert_eq!(encoded["extras"]["endpoint_markers"]["target"], "none");
            let decoded: IrEdge = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, edge);
            assert_eq!(decoded.endpoint_markers(), Some(markers));
            assert_eq!(
                (decoded.from, decoded.to, decoded.arrow),
                (ordinary.from, ordinary.to, ordinary.arrow)
            );
        }

        let mut legacy = serde_json::to_value(&ordinary).unwrap();
        legacy["extras"] = serde_json::json!({"min_length": 3});
        let decoded: IrEdge = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.endpoint_markers(), None);
        assert_eq!(decoded.min_length(), 3);
    }

    #[test]
    fn structured_style_population_preserves_explicit_marker_free_endpoints() {
        use super::IrEdgeEndpointMarkers;

        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut edge = IrEdge::default();
        let markers = IrEdgeEndpointMarkers::default();
        edge.extras_mut().endpoint_markers = Some(markers);
        ir.edges.push(edge);
        ir.populate_structured_styles();
        assert_eq!(ir.edges[0].endpoint_markers(), Some(markers));
        ir.populate_structured_styles();
        assert_eq!(ir.edges[0].endpoint_markers(), Some(markers));
    }

    #[test]
    fn sequence_central_connections_roundtrip_without_changing_arrow_semantics() {
        use super::SequenceCentralConnection::{Both, Source, Target};

        let mut edge = IrEdge {
            arrow: ArrowType::DoubleDottedArrow,
            ..IrEdge::default()
        };
        assert_eq!(edge.sequence_central_connection(), None);
        assert!(edge.extras.is_none());
        let ordinary = serde_json::to_string(&edge).unwrap();
        assert!(!ordinary.contains("sequence_central_connection"));
        assert_eq!(serde_json::from_str::<IrEdge>(&ordinary).unwrap(), edge);

        for (connection, encoded_name, source, target) in [
            (Source, "source", true, false),
            (Target, "target", false, true),
            (Both, "both", true, true),
        ] {
            edge.extras_mut().sequence_central_connection = Some(connection);
            assert_eq!(connection.has_source(), source);
            assert_eq!(connection.has_target(), target);
            let encoded = serde_json::to_value(&edge).unwrap();
            assert_eq!(
                encoded["extras"]["sequence_central_connection"],
                encoded_name
            );
            let decoded: IrEdge = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, edge);
            assert_eq!(decoded.sequence_central_connection(), Some(connection));
            assert_eq!(decoded.arrow, ArrowType::DoubleDottedArrow);
        }

        let mut legacy: serde_json::Value = serde_json::from_str(&ordinary).unwrap();
        legacy["extras"] = serde_json::json!({"min_length": 3});
        let decoded: IrEdge = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.sequence_central_connection(), None);
        assert_eq!(decoded.min_length(), 3);
    }

    #[test]
    fn ir_cluster_supports_empty_and_single_member() {
        let empty = IrCluster {
            id: IrClusterId(0),
            title: None,
            members: Vec::new(),
            grid_span: 1,
            span: sample_span(1, 1, 1),
            c4_boundary_type: None,
            classes: Vec::new(),
        };
        let single = IrCluster {
            id: IrClusterId(1),
            title: Some(IrLabelId(2)),
            members: vec![IrNodeId(9)],
            grid_span: 1,
            span: sample_span(4, 1, 4),
            c4_boundary_type: None,
            classes: Vec::new(),
        };

        assert!(empty.members.is_empty());
        assert_eq!(single.members, vec![IrNodeId(9)]);
        assert_eq!(single.title, Some(IrLabelId(2)));
    }

    #[test]
    fn graph_ir_supports_typed_nodes_edges_clusters_and_subgraphs() {
        let subgraph = IrSubgraph {
            id: IrSubgraphId(0),
            key: "api".to_string(),
            title: Some(IrLabelId(0)),
            parent: None,
            children: vec![IrSubgraphId(1)],
            members: vec![IrNodeId(0), IrNodeId(1)],
            cluster: Some(IrClusterId(0)),
            grid_span: 1,
            span: sample_span(1, 1, 3),
            direction: None,
        };
        let child = IrSubgraph {
            id: IrSubgraphId(1),
            key: "workers".to_string(),
            title: Some(IrLabelId(1)),
            parent: Some(IrSubgraphId(0)),
            children: Vec::new(),
            members: vec![IrNodeId(1)],
            cluster: Some(IrClusterId(1)),
            grid_span: 1,
            span: sample_span(2, 1, 3),
            direction: None,
        };
        let graph_node = IrGraphNode {
            node_id: IrNodeId(1),
            kind: IrNodeKind::Participant,
            clusters: vec![IrClusterId(0), IrClusterId(1)],
            subgraphs: vec![IrSubgraphId(0), IrSubgraphId(1)],
        };
        let graph_edge = IrGraphEdge {
            edge_id: 0,
            kind: IrEdgeKind::Message,
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            span: sample_span(3, 1, 5),
        };
        let graph_cluster = IrGraphCluster {
            cluster_id: IrClusterId(1),
            title: Some(IrLabelId(1)),
            members: vec![IrNodeId(1)],
            subgraph: Some(IrSubgraphId(1)),
            grid_span: 1,
            span: sample_span(2, 1, 3),
        };

        assert_eq!(subgraph.children, vec![IrSubgraphId(1)]);
        assert_eq!(child.parent, Some(IrSubgraphId(0)));
        assert_eq!(graph_node.kind, IrNodeKind::Participant);
        assert_eq!(graph_node.subgraphs.len(), 2);
        assert_eq!(graph_edge.kind, IrEdgeKind::Message);
        assert_eq!(graph_cluster.subgraph, Some(IrSubgraphId(1)));
    }

    #[test]
    fn graph_ir_query_helpers_return_expected_records() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(0),
            kind: IrNodeKind::Generic,
            clusters: vec![IrClusterId(0)],
            subgraphs: vec![IrSubgraphId(0)],
        });
        ir.graph.edges.push(IrGraphEdge {
            edge_id: 0,
            kind: IrEdgeKind::Generic,
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(0)),
            span: sample_span(1, 1, 1),
        });
        ir.graph.clusters.push(IrGraphCluster {
            cluster_id: IrClusterId(0),
            title: None,
            members: vec![IrNodeId(0)],
            subgraph: Some(IrSubgraphId(0)),
            grid_span: 1,
            span: sample_span(1, 1, 1),
        });
        ir.graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(0),
            key: "root".to_string(),
            title: None,
            parent: None,
            children: Vec::new(),
            members: vec![IrNodeId(0)],
            cluster: Some(IrClusterId(0)),
            grid_span: 1,
            span: sample_span(1, 1, 1),
            direction: None,
        });

        assert_eq!(
            ir.graph_node(IrNodeId(0)).map(|node| node.kind),
            Some(IrNodeKind::Generic)
        );
        assert_eq!(
            ir.graph.edge(0).map(|edge| edge.kind),
            Some(IrEdgeKind::Generic)
        );
        assert_eq!(
            ir.graph
                .cluster(IrClusterId(0))
                .and_then(|cluster| cluster.subgraph),
            Some(IrSubgraphId(0))
        );
        assert_eq!(
            ir.graph
                .first_subgraph_by_key("root")
                .map(|subgraph| subgraph.id),
            Some(IrSubgraphId(0))
        );
        assert_eq!(ir.graph.subgraphs_by_key("root").len(), 1);
        assert_eq!(ir.graph.root_subgraphs().len(), 1);
        assert_eq!(ir.graph.leaf_subgraphs().len(), 1);
        assert_eq!(
            ir.graph_subgraph(IrSubgraphId(0))
                .map(|subgraph| subgraph.key.as_str()),
            Some("root")
        );
        assert_eq!(ir.graph.node_clusters(IrNodeId(0)).len(), 1);
        assert_eq!(ir.graph.node_subgraphs(IrNodeId(0)).len(), 1);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn graph_ir_traversal_helpers_follow_hierarchy_deterministically() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(0),
            kind: IrNodeKind::Generic,
            clusters: vec![IrClusterId(0)],
            subgraphs: vec![IrSubgraphId(0)],
        });
        ir.graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(1),
            kind: IrNodeKind::Generic,
            clusters: vec![IrClusterId(0), IrClusterId(1)],
            subgraphs: vec![IrSubgraphId(0), IrSubgraphId(1)],
        });
        ir.graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(2),
            kind: IrNodeKind::Generic,
            clusters: vec![IrClusterId(0), IrClusterId(1), IrClusterId(2)],
            subgraphs: vec![IrSubgraphId(0), IrSubgraphId(1), IrSubgraphId(2)],
        });
        ir.graph.clusters.push(IrGraphCluster {
            cluster_id: IrClusterId(0),
            title: None,
            members: vec![IrNodeId(0), IrNodeId(1), IrNodeId(2)],
            subgraph: Some(IrSubgraphId(0)),
            grid_span: 1,
            span: sample_span(1, 1, 1),
        });
        ir.graph.clusters.push(IrGraphCluster {
            cluster_id: IrClusterId(1),
            title: None,
            members: vec![IrNodeId(1), IrNodeId(2)],
            subgraph: Some(IrSubgraphId(1)),
            grid_span: 1,
            span: sample_span(2, 1, 1),
        });
        ir.graph.clusters.push(IrGraphCluster {
            cluster_id: IrClusterId(2),
            title: None,
            members: vec![IrNodeId(2)],
            subgraph: Some(IrSubgraphId(2)),
            grid_span: 1,
            span: sample_span(3, 1, 1),
        });
        ir.graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(0),
            key: "root".to_string(),
            title: None,
            parent: None,
            children: vec![IrSubgraphId(1)],
            members: vec![IrNodeId(0), IrNodeId(1)],
            cluster: Some(IrClusterId(0)),
            grid_span: 1,
            span: sample_span(1, 1, 1),
            direction: None,
        });
        ir.graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(1),
            key: "child".to_string(),
            title: None,
            parent: Some(IrSubgraphId(0)),
            children: vec![IrSubgraphId(2)],
            members: vec![IrNodeId(1), IrNodeId(2)],
            cluster: Some(IrClusterId(1)),
            grid_span: 1,
            span: sample_span(2, 1, 1),
            direction: None,
        });
        ir.graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(2),
            key: "leaf".to_string(),
            title: None,
            parent: Some(IrSubgraphId(1)),
            children: Vec::new(),
            members: vec![IrNodeId(2)],
            cluster: Some(IrClusterId(2)),
            grid_span: 1,
            span: sample_span(3, 1, 1),
            direction: None,
        });

        assert_eq!(
            ir.graph
                .subgraph_ancestors(IrSubgraphId(2))
                .into_iter()
                .map(|subgraph| subgraph.key.as_str())
                .collect::<Vec<_>>(),
            vec!["root", "child"]
        );
        assert_eq!(
            ir.graph
                .subgraph_descendants(IrSubgraphId(0))
                .into_iter()
                .map(|subgraph| subgraph.key.as_str())
                .collect::<Vec<_>>(),
            vec!["child", "leaf"]
        );
        assert_eq!(
            ir.graph
                .leaf_subgraphs()
                .into_iter()
                .map(|subgraph| subgraph.key.as_str())
                .collect::<Vec<_>>(),
            vec!["leaf"]
        );
        assert_eq!(
            ir.graph.subgraph_members_recursive(IrSubgraphId(0)),
            vec![IrNodeId(0), IrNodeId(1), IrNodeId(2)]
        );
        assert_eq!(
            ir.graph
                .node_clusters(IrNodeId(2))
                .into_iter()
                .map(|cluster| cluster.cluster_id)
                .collect::<Vec<_>>(),
            vec![IrClusterId(0), IrClusterId(1), IrClusterId(2)]
        );
        assert_eq!(
            ir.graph
                .node_subgraphs(IrNodeId(2))
                .into_iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(0), IrSubgraphId(1), IrSubgraphId(2)]
        );
    }

    #[test]
    fn graph_ir_traversal_helpers_terminate_on_restored_self_cycles() {
        let graph = super::MermaidGraphIr {
            nodes: vec![IrGraphNode::default()],
            subgraphs: vec![IrSubgraph {
                id: IrSubgraphId(0),
                parent: Some(IrSubgraphId(0)),
                children: vec![IrSubgraphId(0), IrSubgraphId(0)],
                members: vec![IrNodeId(0), IrNodeId(9)],
                ..Default::default()
            }],
            ..Default::default()
        };
        let restored: super::MermaidGraphIr =
            serde_json::from_str(&serde_json::to_string(&graph).unwrap()).unwrap();

        assert!(restored.subgraph_ancestors(IrSubgraphId(0)).is_empty());
        assert!(restored.subgraph_descendants(IrSubgraphId(0)).is_empty());
        assert_eq!(
            restored.subgraph_members_recursive(IrSubgraphId(0)),
            vec![IrNodeId(0), IrNodeId(9)]
        );
    }

    #[test]
    fn graph_ir_traversal_helpers_preserve_reachable_records_across_back_edges() {
        let graph = super::MermaidGraphIr {
            nodes: vec![IrGraphNode::default(); 4],
            subgraphs: [(2, 1), (0, 2), (1, 0), (1, 1)]
                .into_iter()
                .enumerate()
                .map(|(index, (parent, child))| IrSubgraph {
                    id: IrSubgraphId(index),
                    parent: Some(IrSubgraphId(parent)),
                    children: vec![IrSubgraphId(child)],
                    members: vec![IrNodeId(index)],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };

        assert_eq!(
            graph
                .subgraph_ancestors(IrSubgraphId(2))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(0), IrSubgraphId(1)]
        );
        assert_eq!(
            graph
                .subgraph_descendants(IrSubgraphId(0))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(1), IrSubgraphId(2)]
        );
        assert_eq!(
            graph.subgraph_members_recursive(IrSubgraphId(0)),
            vec![IrNodeId(0), IrNodeId(1), IrNodeId(2)]
        );

        // A chain may enter a cycle that does not contain the queried subgraph.
        assert_eq!(
            graph
                .subgraph_ancestors(IrSubgraphId(3))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(2), IrSubgraphId(0), IrSubgraphId(1)]
        );
        assert_eq!(
            graph
                .subgraph_descendants(IrSubgraphId(3))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(1), IrSubgraphId(2), IrSubgraphId(0)]
        );
        assert_eq!(
            graph.subgraph_members_recursive(IrSubgraphId(3)),
            vec![IrNodeId(0), IrNodeId(1), IrNodeId(2), IrNodeId(3)]
        );
    }

    #[test]
    fn graph_ir_traversal_helpers_skip_invalid_references_without_dropping_members() {
        let missing = IrSubgraphId(usize::MAX);
        let graph = super::MermaidGraphIr {
            nodes: vec![IrGraphNode::default(); 2],
            subgraphs: vec![
                IrSubgraph {
                    id: IrSubgraphId(0),
                    parent: Some(missing),
                    children: vec![missing, IrSubgraphId(1), IrSubgraphId(5), IrSubgraphId(1)],
                    members: vec![IrNodeId(9), IrNodeId(1)],
                    ..Default::default()
                },
                IrSubgraph {
                    id: IrSubgraphId(1),
                    parent: Some(IrSubgraphId(0)),
                    children: vec![missing],
                    members: vec![IrNodeId(2), IrNodeId(0), IrNodeId(usize::MAX)],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        assert!(graph.subgraph_ancestors(IrSubgraphId(0)).is_empty());
        assert_eq!(
            graph
                .subgraph_ancestors(IrSubgraphId(1))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(0)]
        );
        assert_eq!(
            graph
                .subgraph_descendants(IrSubgraphId(0))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(1)]
        );
        assert_eq!(
            graph.subgraph_members_recursive(IrSubgraphId(0)),
            vec![
                IrNodeId(0),
                IrNodeId(1),
                IrNodeId(2),
                IrNodeId(9),
                IrNodeId(usize::MAX)
            ]
        );
        for invalid in [IrSubgraphId(2), missing] {
            assert!(graph.subgraph_ancestors(invalid).is_empty());
            assert!(graph.subgraph_descendants(invalid).is_empty());
            assert!(graph.subgraph_members_recursive(invalid).is_empty());
        }
    }

    #[test]
    fn graph_ir_traversal_helpers_visit_shared_descendants_in_first_encounter_order() {
        let graph = super::MermaidGraphIr {
            nodes: vec![IrGraphNode::default(); 4],
            subgraphs: [vec![1, 2, 1], vec![3], vec![3], vec![]]
                .into_iter()
                .enumerate()
                .map(|(index, children)| IrSubgraph {
                    id: IrSubgraphId(index),
                    children: children.into_iter().map(IrSubgraphId).collect(),
                    members: vec![IrNodeId(index)],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };

        assert_eq!(
            graph
                .subgraph_descendants(IrSubgraphId(0))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            vec![IrSubgraphId(1), IrSubgraphId(3), IrSubgraphId(2)]
        );
        assert_eq!(
            graph.subgraph_members_recursive(IrSubgraphId(0)),
            vec![IrNodeId(0), IrNodeId(1), IrNodeId(2), IrNodeId(3)]
        );
    }

    #[test]
    fn graph_ir_traversal_helpers_handle_deep_shared_hierarchies_without_recursion() {
        const DEPTH: usize = 8_192;
        let graph = super::MermaidGraphIr {
            nodes: vec![IrGraphNode::default(); DEPTH],
            subgraphs: (0..DEPTH)
                .map(|index| IrSubgraph {
                    id: IrSubgraphId(index),
                    parent: index.checked_sub(1).map(IrSubgraphId),
                    children: if index + 1 < DEPTH {
                        // Repeated links must not multiply the traversal of the suffix.
                        vec![IrSubgraphId(index + 1); 2]
                    } else {
                        Vec::new()
                    },
                    members: vec![IrNodeId(index)],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };

        assert_eq!(
            graph
                .subgraph_ancestors(IrSubgraphId(DEPTH - 1))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            (0..DEPTH - 1).map(IrSubgraphId).collect::<Vec<_>>()
        );
        assert_eq!(
            graph
                .subgraph_descendants(IrSubgraphId(0))
                .iter()
                .map(|subgraph| subgraph.id)
                .collect::<Vec<_>>(),
            (1..DEPTH).map(IrSubgraphId).collect::<Vec<_>>()
        );
        assert_eq!(
            graph.subgraph_members_recursive(IrSubgraphId(0)),
            (0..DEPTH).map(IrNodeId).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cluster_nesting_depths_count_frames_without_counting_unframed_subgraphs() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.clusters = (0..5)
            .map(|index| IrCluster {
                id: IrClusterId(index),
                ..Default::default()
            })
            .collect();
        ir.graph.subgraphs = [
            (None, Some(0)),
            (Some(0), None),
            (Some(1), Some(1)),
            (Some(2), Some(2)),
            (Some(0), Some(3)),
            (None, Some(4)),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (parent, cluster))| IrSubgraph {
            id: IrSubgraphId(index),
            parent: parent.map(IrSubgraphId),
            cluster: cluster.map(IrClusterId),
            ..Default::default()
        })
        .collect();

        assert_eq!(ir.cluster_nesting_depths(), vec![0, 1, 2, 1, 0]);
    }

    #[test]
    fn cluster_nesting_depths_follow_parents_independent_of_storage_order() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.clusters = vec![IrCluster::default(); 4];
        ir.graph.subgraphs = [(Some(2), Some(2)), (None, Some(0)), (Some(1), Some(1))]
            .into_iter()
            .enumerate()
            .map(|(index, (parent, cluster))| IrSubgraph {
                id: IrSubgraphId(index),
                parent: parent.map(IrSubgraphId),
                cluster: cluster.map(IrClusterId),
                ..Default::default()
            })
            .collect();

        assert_eq!(ir.cluster_nesting_depths(), vec![0, 1, 2, 0]);
        ir.graph.subgraphs.clear();
        assert_eq!(ir.cluster_nesting_depths(), vec![0; 4]);
    }

    #[test]
    fn cluster_nesting_depths_bound_malformed_parent_chains() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.clusters = vec![IrCluster::default(); 3];
        ir.graph.subgraphs = [
            (Some(1), Some(0)),
            (Some(0), Some(1)),
            (Some(99), Some(2)),
            (Some(3), Some(99)),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (parent, cluster))| IrSubgraph {
            id: IrSubgraphId(index),
            parent: parent.map(IrSubgraphId),
            cluster: cluster.map(IrClusterId),
            ..Default::default()
        })
        .collect();

        assert_eq!(ir.cluster_nesting_depths(), vec![0; 3]);
        assert!(
            MermaidDiagramIr::empty(DiagramType::Flowchart)
                .cluster_nesting_depths()
                .is_empty()
        );
    }

    fn subgraph_members_recursive_sort_reference(
        graph: &super::MermaidGraphIr,
        subgraph_id: IrSubgraphId,
    ) -> Vec<IrNodeId> {
        let mut members = Vec::new();
        let mut stack = vec![subgraph_id];

        while let Some(current_id) = stack.pop() {
            let Some(subgraph) = graph.subgraph(current_id) else {
                continue;
            };
            members.extend(subgraph.members.iter().copied());
            stack.extend(subgraph.children.iter().copied());
        }

        members.sort_unstable();
        members.dedup();
        members
    }

    #[test]
    fn subgraph_members_recursive_preserves_out_of_range_ids() {
        let mut graph = super::MermaidGraphIr::default();
        graph.nodes.extend((0..2).map(|index| IrGraphNode {
            node_id: IrNodeId(index),
            ..Default::default()
        }));
        graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(0),
            children: vec![IrSubgraphId(1)],
            members: vec![IrNodeId(9), IrNodeId(1), IrNodeId(3), IrNodeId(1)],
            ..Default::default()
        });
        graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(1),
            parent: Some(IrSubgraphId(0)),
            members: vec![IrNodeId(0), IrNodeId(9), IrNodeId(4)],
            ..Default::default()
        });

        let expected = subgraph_members_recursive_sort_reference(&graph, IrSubgraphId(0));
        assert_eq!(
            expected,
            vec![
                IrNodeId(0),
                IrNodeId(1),
                IrNodeId(3),
                IrNodeId(4),
                IrNodeId(9)
            ]
        );
        assert_eq!(graph.subgraph_members_recursive(IrSubgraphId(0)), expected);
    }

    fn nested_subgraph_perf_graph() -> super::MermaidGraphIr {
        const NODE_COUNT: usize = 256;
        const DEPTH: usize = 12;

        let mut graph = super::MermaidGraphIr::default();
        graph.nodes.extend((0..NODE_COUNT).map(|index| IrGraphNode {
            node_id: IrNodeId(index),
            ..Default::default()
        }));
        for depth in 0..DEPTH {
            graph.subgraphs.push(IrSubgraph {
                id: IrSubgraphId(depth),
                parent: (depth > 0).then_some(IrSubgraphId(depth - 1)),
                children: if depth + 1 < DEPTH {
                    vec![IrSubgraphId(depth + 1)]
                } else {
                    Vec::new()
                },
                members: (0..NODE_COUNT).map(IrNodeId).collect(),
                ..Default::default()
            });
        }
        graph
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_subgraph_members_recursive_marking_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 1_500;
        const ROUNDS: usize = 9;

        fn marked(graph: &super::MermaidGraphIr, id: IrSubgraphId) -> Vec<IrNodeId> {
            graph.subgraph_members_recursive(id)
        }

        fn measure(
            graph: &super::MermaidGraphIr,
            traversal: fn(&super::MermaidGraphIr, IrSubgraphId) -> Vec<IrNodeId>,
        ) -> (u128, usize) {
            let mut member_count = 0usize;
            let started = Instant::now();
            for _ in 0..ITERATIONS {
                member_count += black_box(traversal(black_box(graph), IrSubgraphId(0))).len();
            }
            (started.elapsed().as_nanos(), member_count)
        }

        let graph = nested_subgraph_perf_graph();
        let expected = subgraph_members_recursive_sort_reference(&graph, IrSubgraphId(0));
        assert_eq!(graph.subgraph_members_recursive(IrSubgraphId(0)), expected);

        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (baseline, candidate) = if round % 2 == 0 {
                (
                    measure(&graph, subgraph_members_recursive_sort_reference),
                    measure(&graph, marked),
                )
            } else {
                let candidate = measure(&graph, marked);
                let baseline = measure(&graph, subgraph_members_recursive_sort_reference);
                (baseline, candidate)
            };
            assert_eq!(baseline.1, candidate.1);
            baseline_ns.push(baseline.0);
            candidate_ns.push(candidate.0);
        }

        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let improvement_pct = (baseline_median_ns as f64 - candidate_median_ns as f64) * 100.0
            / baseline_median_ns as f64;

        println!(
            "PERF subgraph_members_recursive sort_median_ns={baseline_median_ns} mark_median_ns={candidate_median_ns} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS} nodes=256 depth=12"
        );
    }

    #[test]
    fn graph_ir_serializes_and_deserializes_without_losing_hierarchy() {
        let mut graph = super::MermaidGraphIr::default();
        graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(0),
            kind: IrNodeKind::Generic,
            clusters: vec![IrClusterId(0)],
            subgraphs: vec![IrSubgraphId(0)],
        });
        graph.edges.push(IrGraphEdge {
            edge_id: 0,
            kind: IrEdgeKind::Generic,
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(0)),
            span: sample_span(1, 1, 1),
        });
        graph.clusters.push(IrGraphCluster {
            cluster_id: IrClusterId(0),
            title: Some(IrLabelId(0)),
            members: vec![IrNodeId(0)],
            subgraph: Some(IrSubgraphId(0)),
            grid_span: 1,
            span: sample_span(1, 1, 1),
        });
        graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(0),
            key: "root".to_string(),
            title: Some(IrLabelId(0)),
            parent: None,
            children: Vec::new(),
            members: vec![IrNodeId(0)],
            cluster: Some(IrClusterId(0)),
            grid_span: 1,
            span: sample_span(1, 1, 1),
            direction: None,
        });

        let json = serde_json::to_string(&graph).expect("graph IR should serialize");
        let round_trip: super::MermaidGraphIr =
            serde_json::from_str(&json).expect("graph IR should deserialize");

        assert_eq!(round_trip, graph);
        assert_eq!(
            round_trip
                .first_subgraph_by_key("root")
                .map(|subgraph| subgraph.id),
            Some(IrSubgraphId(0))
        );
        assert_eq!(round_trip.subgraphs_by_key("root").len(), 1);
        assert_eq!(
            round_trip.subgraph_members_recursive(IrSubgraphId(0)),
            vec![IrNodeId(0)]
        );
    }

    #[test]
    fn endpoint_resolution_and_graph_adjacency_helpers_handle_ports() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.ports.push(IrPort {
            node: IrNodeId(1),
            name: "out".to_string(),
            side_hint: IrPortSideHint::Horizontal,
            span: sample_span(1, 1, 1),
        });
        ir.ports.push(IrPort {
            node: IrNodeId(2),
            name: "in".to_string(),
            side_hint: IrPortSideHint::Horizontal,
            span: sample_span(1, 1, 1),
        });
        ir.graph.edges.push(IrGraphEdge {
            edge_id: 0,
            kind: IrEdgeKind::Generic,
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Port(IrPortId(0)),
            span: sample_span(1, 1, 1),
        });
        ir.graph.edges.push(IrGraphEdge {
            edge_id: 1,
            kind: IrEdgeKind::Generic,
            from: IrEndpoint::Port(IrPortId(0)),
            to: IrEndpoint::Port(IrPortId(1)),
            span: sample_span(1, 1, 1),
        });
        ir.graph.edges.push(IrGraphEdge {
            edge_id: 2,
            kind: IrEdgeKind::Generic,
            from: IrEndpoint::Node(IrNodeId(2)),
            to: IrEndpoint::Node(IrNodeId(0)),
            span: sample_span(1, 1, 1),
        });

        assert_eq!(
            IrEndpoint::Port(IrPortId(0)).resolved_node_id(&ir.ports),
            Some(IrNodeId(1))
        );
        assert_eq!(
            ir.resolve_endpoint_node(IrEndpoint::Port(IrPortId(1))),
            Some(IrNodeId(2))
        );
        assert_eq!(ir.graph_incident_edges(IrNodeId(0)).len(), 2);
        assert_eq!(ir.graph_outgoing_edges(IrNodeId(1)).len(), 1);
        assert_eq!(ir.graph_incoming_edges(IrNodeId(2)).len(), 1);
        assert_eq!(
            ir.graph_neighbors(IrNodeId(0)),
            vec![IrNodeId(1), IrNodeId(2)]
        );
        assert_eq!(
            ir.graph_neighbors(IrNodeId(1)),
            vec![IrNodeId(0), IrNodeId(2)]
        );
    }

    #[test]
    fn empty_ir_meta_matches_requested_diagram_type() {
        let ir = MermaidDiagramIr::empty(DiagramType::Class);
        assert_eq!(ir.diagram_type, DiagramType::Class);
        assert_eq!(ir.meta.diagram_type, DiagramType::Class);
        assert_eq!(ir.meta.direction, GraphDirection::TB);
        assert_eq!(ir.meta.support_level, MermaidSupportLevel::Supported);
    }

    #[test]
    fn diagram_type_support_contract_matches_surface_expectations() {
        assert_eq!(
            DiagramType::Flowchart.support_level(),
            MermaidSupportLevel::Supported
        );
        assert_eq!(DiagramType::Flowchart.support_label(), "full");

        assert_eq!(
            DiagramType::GitGraph.support_level(),
            MermaidSupportLevel::Supported
        );
        assert_eq!(DiagramType::GitGraph.support_label(), "full");

        assert_eq!(
            DiagramType::C4Context.support_level(),
            MermaidSupportLevel::Supported
        );
        assert_eq!(DiagramType::C4Context.support_label(), "full");

        assert_eq!(
            DiagramType::ArchitectureBeta.support_level(),
            MermaidSupportLevel::Supported
        );
        assert_eq!(DiagramType::ArchitectureBeta.support_label(), "full");

        assert_eq!(
            DiagramType::Sequence.support_level(),
            MermaidSupportLevel::Partial
        );
        assert_eq!(DiagramType::Sequence.support_label(), "partial");

        assert_eq!(
            DiagramType::Unknown.support_level(),
            MermaidSupportLevel::Unsupported
        );
        assert_eq!(DiagramType::Unknown.support_label(), "unknown");
    }

    #[test]
    fn capability_matrix_is_deterministic_and_has_versioned_claims() {
        let first = capability_matrix();
        let second = capability_matrix();

        assert_eq!(first, second);
        assert_eq!(first.schema_version, MERMAID_SCHEMA_VERSION);
        assert_eq!(first.project, "frankenmermaid");
        assert!(first.claims.len() >= documented_diagram_types().len());
        assert!(first.status_counts.contains_key("implemented"));
    }

    #[test]
    fn layout_guard_observability_is_deterministic_and_uses_kernel_types() {
        let (_cx, first) =
            mermaid_layout_guard_observability("cli.render", "flowchart LR\nA-->B", "sugiyama", 25);
        let (_cx, second) =
            mermaid_layout_guard_observability("cli.render", "flowchart LR\nA-->B", "sugiyama", 25);

        assert_eq!(first, second);
        assert_eq!(first.schema_version, MERMAID_SCHEMA_VERSION);
        assert_eq!(first.policy_id.name(), "fm.layout.guard");
        assert_eq!(first.policy_id.version(), 1);
        assert_ne!(first.trace_id.as_u128(), 0);
        assert_ne!(first.decision_id.as_u128(), 0);
    }

    #[test]
    fn readme_supported_diagram_types_block_matches_generated_markdown() {
        let actual = capability_readme_supported_diagram_types_markdown();

        if std::env::var("BLESS").is_ok() {
            let mut readme = load_readme();
            let start_marker = "<!-- BEGIN GENERATED: supported-diagram-types -->";
            let end_marker = "<!-- END GENERATED: supported-diagram-types -->";
            if let Some(start) = readme.find(start_marker)
                && let Some(rest) = readme.get(start..)
                && let Some(end) = rest.find(end_marker)
            {
                let full_start = start + start_marker.len();
                let full_end = start + end;
                readme.replace_range(full_start..full_end, &format!("\n{actual}\n"));
                let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                let readme_path = manifest_dir.join("../../README.md");
                std::fs::write(&readme_path, readme).unwrap();
            }
        }

        let readme = load_readme();
        let expected = extract_generated_readme_block(&readme, "supported-diagram-types");
        assert_eq!(
            actual, expected,
            "README supported diagram types block drifted from capability source of truth"
        );
    }

    #[test]
    fn readme_runtime_capability_metadata_block_matches_generated_markdown() {
        let actual = capability_readme_surface_markdown();

        if std::env::var("BLESS").is_ok() {
            let mut readme = load_readme();
            let start_marker = "<!-- BEGIN GENERATED: runtime-capability-metadata -->";
            let end_marker = "<!-- END GENERATED: runtime-capability-metadata -->";
            if let Some(start) = readme.find(start_marker)
                && let Some(rest) = readme.get(start..)
                && let Some(end) = rest.find(end_marker)
            {
                let full_start = start + start_marker.len();
                let full_end = start + end;
                readme.replace_range(full_start..full_end, &format!("\n{actual}\n"));
            } else {
                readme.push('\n');
                readme.push_str(start_marker);
                readme.push('\n');
                readme.push_str(&actual);
                readme.push('\n');
                readme.push_str(end_marker);
                readme.push('\n');
            }
            let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
            let readme_path = manifest_dir.join("../../README.md");
            std::fs::write(&readme_path, readme).unwrap();
        }

        let readme = load_readme();
        let expected = extract_generated_readme_block(&readme, "runtime-capability-metadata");

        assert_eq!(
            actual, expected,
            "README runtime capability metadata block drifted from capability source of truth"
        );
    }
    #[test]
    fn diagram_type_parity_levels_match_pinned_expectations() {
        // Reference-defined families all adjudicate Partial today; the pin makes any
        // parity change a conscious, evidence-carrying edit rather than doc drift.
        for family in documented_diagram_types() {
            let expected = match family {
                DiagramType::Treemap
                | DiagramType::Radar
                | DiagramType::Info
                | DiagramType::Ishikawa
                | DiagramType::TreeView
                | DiagramType::Venn
                | DiagramType::Wardley
                | DiagramType::EventModeling => MermaidParityLevel::NotApplicable,
                _ => MermaidParityLevel::Partial,
            };
            assert_eq!(
                family.parity_level(),
                expected,
                "family {} parity pin moved; update the pin and the generated parity table together",
                family.as_str()
            );
        }
        assert_eq!(
            DiagramType::Unknown.parity_level(),
            MermaidParityLevel::Missing
        );
    }

    #[test]
    fn family_parity_rows_agree_with_the_diagram_type_axes() {
        let rows = family_parity_rows();
        // One C4 row covers the whole C4 notation (five documented variants), so the row
        // count is allowed to sit below the variant count.
        assert!(
            rows.len() >= documented_diagram_types().len() - 4,
            "every documented family needs a parity row"
        );
        for row in rows {
            if let Some(diagram_type) = row.diagram_type {
                assert_eq!(
                    row.runtime,
                    diagram_type.support_level(),
                    "row family {} runtime disagrees with support_level",
                    row.family
                );
                assert_eq!(
                    row.parity,
                    diagram_type.parity_level(),
                    "row family {} parity disagrees with parity_level",
                    row.family
                );
            }
        }
        for family in documented_diagram_types() {
            let covered = rows.iter().any(|row| row.diagram_type == Some(*family))
                || (matches!(
                    family,
                    DiagramType::C4Container
                        | DiagramType::C4Component
                        | DiagramType::C4Dynamic
                        | DiagramType::C4Deployment
                ) && rows
                    .iter()
                    .any(|row| row.diagram_type == Some(DiagramType::C4Context)));
            assert!(
                covered,
                "documented family {} has no parity row",
                family.as_str()
            );
        }
    }

    #[test]
    fn feature_parity_doc_block_matches_generated_markdown() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let doc_path = manifest_dir.join("../../docs/planning/FEATURE_PARITY.md");
        let actual = feature_parity_parser_families_markdown();

        if std::env::var("BLESS").is_ok() {
            let mut doc =
                std::fs::read_to_string(&doc_path).expect("FEATURE_PARITY.md should exist");
            let start_marker = "<!-- BEGIN GENERATED: feature-parity-families -->";
            let end_marker = "<!-- END GENERATED: feature-parity-families -->";
            let start = doc.find(start_marker).expect("missing parity start marker");
            let body_start = start + start_marker.len();
            let end = doc[body_start..]
                .find(end_marker)
                .map(|offset| body_start + offset)
                .expect("missing parity end marker");
            doc.replace_range(body_start..end, &format!("\n{actual}\n"));
            std::fs::write(&doc_path, doc).unwrap();
        }

        let doc = std::fs::read_to_string(&doc_path).expect("FEATURE_PARITY.md should exist");
        let start_marker = "<!-- BEGIN GENERATED: feature-parity-families -->";
        let end_marker = "<!-- END GENERATED: feature-parity-families -->";
        let start = doc.find(start_marker).expect("missing parity start marker");
        let body_start = start + start_marker.len();
        let end = doc[body_start..]
            .find(end_marker)
            .map(|offset| body_start + offset)
            .expect("missing parity end marker");
        let expected = doc[body_start..end].trim();
        assert_eq!(
            actual, expected,
            "FEATURE_PARITY.md parser-families block drifted from the capability source of truth"
        );
    }

    fn load_readme() -> String {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let readme_path = manifest_dir.join("../../README.md");
        std::fs::read_to_string(&readme_path).expect("README should exist")
    }

    fn extract_generated_readme_block(readme: &str, block_name: &str) -> String {
        let start_marker = format!("<!-- BEGIN GENERATED: {block_name} -->");
        let end_marker = format!("<!-- END GENERATED: {block_name} -->");
        let start = readme
            .find(&start_marker)
            .expect("missing start marker for generated block");
        let body_start = start + start_marker.len();
        let end = readme
            .get(body_start..)
            .and_then(|s| s.find(&end_marker))
            .map(|offset| body_start + offset)
            .expect("missing end marker for generated block");

        readme.get(body_start..end).unwrap_or("").trim().to_string()
    }

    // ── IrSequenceMeta tests ───────────────────────────────────────────

    #[test]
    fn sequence_meta_default_is_empty() {
        let meta = IrSequenceMeta::default();
        assert!(!meta.autonumber);
        assert_eq!(meta.autonumber_start, 1);
        assert_eq!(meta.autonumber_increment, 1);
        assert!(!meta.hide_footbox);
        assert!(meta.activations.is_empty());
        assert!(meta.notes.is_empty());
        assert!(meta.fragments.is_empty());
        assert!(meta.participant_groups.is_empty());
        assert!(meta.lifecycle_events.is_empty());
        assert!(meta.autonumber_ranges.is_empty());
    }

    #[test]
    fn sequence_meta_serde_round_trip() {
        let meta = IrSequenceMeta {
            autonumber: true,
            autonumber_start: 10,
            autonumber_increment: 5,
            autonumber_ranges: vec![IrSequenceAutonumberRange {
                start_edge: 2,
                end_edge: Some(4),
                start: 10,
                increment: 5,
            }],
            hide_footbox: true,
            activations: vec![IrActivation {
                participant: IrNodeId(0),
                start_edge: 1,
                end_edge: 3,
                depth: 0,
                timeline_range: Some(0..3),
            }],
            notes: vec![IrSequenceNote {
                position: NotePosition::RightOf,
                participants: vec![IrNodeId(0)],
                text: "important".to_string(),
                after_edge: 0,
            }],
            fragments: vec![IrSequenceFragment {
                kind: FragmentKind::Alt,
                label: "condition".to_string(),
                color: None,
                start_edge: 0,
                end_edge: 4,
                alternatives: vec![FragmentAlternative {
                    label: "else".to_string(),
                    start_edge: 2,
                    end_edge: 4,
                }],
                children: vec![],
            }],
            participant_groups: vec![IrParticipantGroup {
                label: "Backend".to_string(),
                color: Some("#aaf".to_string()),
                participants: vec![IrNodeId(1), IrNodeId(2)],
            }],
            lifecycle_events: vec![IrLifecycleEvent {
                kind: LifecycleEventKind::Create,
                participant: IrNodeId(3),
                at_edge: 5,
            }],
            timeline: vec![
                super::IrSequenceStep::Open,
                super::IrSequenceStep::Message,
                super::IrSequenceStep::Note,
                super::IrSequenceStep::Else,
                super::IrSequenceStep::Close,
            ],
        };

        let json = serde_json::to_string(&meta).expect("serialize");
        assert!(json.contains("autonumber_start"));
        assert!(json.contains("autonumber_increment"));
        assert!(json.contains("hide_footbox"));
        let deser: IrSequenceMeta = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(meta, deser);
    }

    #[test]
    fn sequence_activation_without_timeline_range_preserves_legacy_json() {
        let legacy = r#"{"participant":0,"start_edge":1,"end_edge":3,"depth":0}"#;
        let activation: IrActivation = serde_json::from_str(legacy).expect("legacy activation");
        assert_eq!(activation.timeline_range, None);
        assert_eq!(activation.participant, IrNodeId(0));
        assert_eq!((activation.start_edge, activation.end_edge), (1, 3));
        assert_eq!(
            serde_json::to_value(activation).expect("serialize activation"),
            serde_json::from_str::<serde_json::Value>(legacy).expect("legacy JSON")
        );
    }

    #[test]
    fn sequence_meta_empty_vecs_skipped_in_json() {
        let meta = IrSequenceMeta::default();
        let json = serde_json::to_string(&meta).expect("serialize");
        // Empty vecs should be skipped, only autonumber present
        assert!(!json.contains("activations"));
        assert!(!json.contains("autonumber_start"));
        assert!(!json.contains("autonumber_increment"));
        assert!(!json.contains("hide_footbox"));
        assert!(!json.contains("notes"));
        assert!(!json.contains("fragments"));
        assert!(!json.contains("participant_groups"));
        assert!(!json.contains("lifecycle_events"));
    }

    #[test]
    fn ir_with_sequence_meta_round_trip() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        ir.sequence_meta = Some(IrSequenceMeta {
            autonumber: true,
            autonumber_start: 3,
            autonumber_increment: 2,
            ..Default::default()
        });

        let json = serde_json::to_string(&ir).expect("serialize");
        assert!(json.contains("sequence_meta"));
        let deser: MermaidDiagramIr = serde_json::from_str(&json).expect("deserialize");
        assert!(deser.sequence_meta.is_some());
        assert!(deser.sequence_meta.as_ref().unwrap().autonumber);
        assert_eq!(deser.sequence_meta.as_ref().unwrap().autonumber_start, 3);
        assert_eq!(
            deser.sequence_meta.as_ref().unwrap().autonumber_increment,
            2
        );
    }

    #[test]
    fn sequence_meta_autonumber_value_uses_start_and_increment() {
        let meta = IrSequenceMeta {
            autonumber: true,
            autonumber_start: 10,
            autonumber_increment: 5,
            ..Default::default()
        };

        assert_eq!(meta.autonumber_value(0), Some(10));
        assert_eq!(meta.autonumber_value(1), Some(15));
        assert_eq!(meta.autonumber_value(2), Some(20));
    }

    #[test]
    fn sequence_meta_autonumber_ranges_only_number_their_edges() {
        let meta = IrSequenceMeta {
            autonumber_ranges: vec![
                IrSequenceAutonumberRange {
                    start_edge: 1,
                    end_edge: Some(3),
                    start: 10,
                    increment: 5,
                },
                IrSequenceAutonumberRange {
                    start_edge: 4,
                    end_edge: None,
                    start: 1,
                    increment: 1,
                },
            ],
            ..Default::default()
        };

        assert_eq!(meta.autonumber_value(0), None);
        assert_eq!(meta.autonumber_value(1), Some(10));
        assert_eq!(meta.autonumber_value(2), Some(15));
        assert_eq!(meta.autonumber_value(3), None);
        assert_eq!(meta.autonumber_value(4), Some(1));
    }

    #[test]
    fn ir_without_sequence_meta_omits_field() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let json = serde_json::to_string(&ir).expect("serialize");
        assert!(!json.contains("sequence_meta"));
    }

    #[test]
    fn gantt_meta_serde_round_trip() {
        let meta = IrGanttMeta {
            title: Some("Release Train".to_string()),
            date_format: Some("YYYY-MM-DD".to_string()),
            axis_format: Some("%m/%d".to_string()),
            tick_interval: Some(GanttTickInterval::Week),
            today_marker_style: Some("stroke:#f97316,stroke-width:2px".to_string()),
            top_axis: true,
            inclusive_end_dates: true,
            weekday_start: Some(1),
            weekend_start: Some(5),
            excludes: vec![GanttExclude::Weekends, GanttExclude::Weekday(1)],
            sections: vec![IrGanttSection {
                name: "Planning".to_string(),
            }],
            tasks: vec![IrGanttTask {
                node: IrNodeId(0),
                section_idx: 0,
                meta: "done, plan_1, 2026-02-01, 2d".to_string(),
                task_id: Some("plan_1".to_string()),
                start: Some(GanttDate::Absolute("2026-02-01".to_string())),
                end: Some(GanttDate::UntilTasks(vec![
                    "ship".to_string(),
                    "review".to_string(),
                ])),
                depends_on: Vec::new(),
                progress: Some(0.5),
                flags: crate::GanttTaskFlags {
                    done: true,
                    ..Default::default()
                },
            }],
        };

        let json = serde_json::to_string(&meta).expect("serialize");
        let deser: IrGanttMeta = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(meta, deser);
    }

    #[test]
    fn gantt_recurring_calendar_keeps_weekend_and_tick_weekday_independent() {
        let mut meta = IrGanttMeta {
            weekday_start: Some(5),
            excludes: vec![GanttExclude::Weekends, GanttExclude::Weekday(1)],
            ..Default::default()
        };
        assert_eq!(meta.excluded_weekday_mask(), (1 << 6) | 1 | (1 << 1));
        meta.weekend_start = Some(5);
        assert_eq!(meta.excluded_weekday_mask(), (1 << 5) | (1 << 6) | (1 << 1));
        meta.weekend_start = Some(255);
        meta.excludes.push(GanttExclude::Weekday(255));
        assert_eq!(meta.excluded_weekday_mask(), (1 << 6) | 1 | (1 << 1));
    }

    #[test]
    fn ir_with_gantt_meta_round_trip() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Gantt);
        ir.gantt_meta = Some(IrGanttMeta {
            sections: vec![IrGanttSection {
                name: "Delivery".to_string(),
            }],
            tasks: vec![IrGanttTask {
                node: IrNodeId(0),
                section_idx: 0,
                task_id: Some("ship".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        });

        let json = serde_json::to_string(&ir).expect("serialize");
        assert!(json.contains("gantt_meta"));
        let deser: MermaidDiagramIr = serde_json::from_str(&json).expect("deserialize");
        assert!(deser.gantt_meta.is_some());
        assert_eq!(deser.gantt_meta.unwrap().sections[0].name, "Delivery");
    }

    #[test]
    fn xy_chart_meta_serde_round_trip() {
        let meta = IrXyChartMeta {
            horizontal: false,
            title: Some("Revenue".to_string()),
            x_axis: IrXyAxis {
                categories: vec!["Jan".to_string(), "Feb".to_string(), "Mar".to_string()],
                ..Default::default()
            },
            y_axis: IrXyAxis {
                label: Some("USD".to_string()),
                min: Some(0.0),
                max: Some(100.0),
                ..Default::default()
            },
            series: vec![
                IrXySeries {
                    kind: IrXySeriesKind::Bar,
                    name: Some("Actual".to_string()),
                    values: vec![30.0, 50.0, 70.0],
                    nodes: vec![IrNodeId(0), IrNodeId(1), IrNodeId(2)],
                },
                IrXySeries {
                    kind: IrXySeriesKind::Line,
                    name: Some("Target".to_string()),
                    values: vec![40.0, 55.0, 80.0],
                    nodes: vec![IrNodeId(3), IrNodeId(4), IrNodeId(5)],
                },
            ],
        };

        let json = serde_json::to_string(&meta).expect("serialize");
        let deser: IrXyChartMeta = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(meta, deser);
    }

    #[test]
    fn ir_with_xy_chart_meta_round_trip() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::XyChart);
        ir.xy_chart_meta = Some(IrXyChartMeta {
            horizontal: false,
            x_axis: IrXyAxis {
                categories: vec!["Q1".to_string(), "Q2".to_string()],
                ..Default::default()
            },
            series: vec![IrXySeries {
                kind: IrXySeriesKind::Bar,
                values: vec![10.0, 12.0],
                nodes: vec![IrNodeId(0), IrNodeId(1)],
                ..Default::default()
            }],
            ..Default::default()
        });

        let json = serde_json::to_string(&ir).expect("serialize");
        assert!(json.contains("xy_chart_meta"));
        let deser: MermaidDiagramIr = serde_json::from_str(&json).expect("deserialize");
        assert!(deser.xy_chart_meta.is_some());
        assert_eq!(
            deser.xy_chart_meta.unwrap().x_axis.categories,
            vec!["Q1".to_string(), "Q2".to_string()]
        );
    }

    #[test]
    fn fragment_kind_variants() {
        for kind in [
            FragmentKind::Loop,
            FragmentKind::Alt,
            FragmentKind::Opt,
            FragmentKind::Par,
            FragmentKind::Critical,
            FragmentKind::Break,
            FragmentKind::Rect,
        ] {
            let json = serde_json::to_string(&kind).expect("serialize");
            let deser: FragmentKind = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(kind, deser);
        }
    }

    #[test]
    fn note_position_variants() {
        for pos in [
            NotePosition::LeftOf,
            NotePosition::RightOf,
            NotePosition::Over,
        ] {
            let json = serde_json::to_string(&pos).expect("serialize");
            let deser: NotePosition = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(pos, deser);
        }
    }

    #[test]
    fn lifecycle_event_kind_variants() {
        for kind in [LifecycleEventKind::Create, LifecycleEventKind::Destroy] {
            let json = serde_json::to_string(&kind).expect("serialize");
            let deser: LifecycleEventKind = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(kind, deser);
        }
    }

    // ── Graph IR operations tests (bd-1c5.6) ──────────────────────────

    #[test]
    fn ir_empty_has_no_nodes_or_edges() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        assert!(ir.nodes.is_empty());
        assert!(ir.edges.is_empty());
        assert!(ir.clusters.is_empty());
        assert!(ir.labels.is_empty());
        assert!(ir.ports.is_empty());
        assert!(ir.graph.nodes.is_empty());
        assert!(ir.graph.edges.is_empty());
        assert!(ir.graph.clusters.is_empty());
        assert!(ir.graph.subgraphs.is_empty());
    }

    #[test]
    fn ir_add_nodes_and_query() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            shape: NodeShape::Rect,
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            shape: NodeShape::Diamond,
            ..IrNode::default()
        });
        assert_eq!(ir.nodes.len(), 2);
        assert_eq!(ir.nodes[0].id, "A");
        assert_eq!(ir.nodes[0].shape, NodeShape::Rect);
        assert_eq!(ir.nodes[1].id, "B");
        assert_eq!(ir.nodes[1].shape, NodeShape::Diamond);
    }

    #[test]
    fn ir_add_edges_with_endpoints() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            ..IrNode::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            ..IrEdge::default()
        });
        assert_eq!(ir.edges.len(), 1);
        assert_eq!(ir.edges[0].from, IrEndpoint::Node(IrNodeId(0)));
        assert_eq!(ir.edges[0].to, IrEndpoint::Node(IrNodeId(1)));
        assert_eq!(ir.edges[0].arrow, ArrowType::Arrow);
    }

    #[test]
    fn ir_endpoint_resolution() {
        let ports = vec![IrPort {
            node: IrNodeId(2),
            name: "port1".to_string(),
            ..IrPort::default()
        }];
        assert_eq!(
            IrEndpoint::Node(IrNodeId(5)).resolved_node_id(&ports),
            Some(IrNodeId(5))
        );
        assert_eq!(
            IrEndpoint::Port(IrPortId(0)).resolved_node_id(&ports),
            Some(IrNodeId(2))
        );
        assert_eq!(IrEndpoint::Unresolved.resolved_node_id(&ports), None);
        assert_eq!(
            IrEndpoint::Port(IrPortId(99)).resolved_node_id(&ports),
            None
        );
    }

    #[test]
    fn ir_labels_interning() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.labels.push(IrLabel {
            text: "Start".to_string(),
            ..IrLabel::default()
        });
        ir.labels.push(IrLabel {
            text: "End".to_string(),
            ..IrLabel::default()
        });

        ir.nodes.push(IrNode {
            id: "A".to_string(),
            label: Some(IrLabelId(0)),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            label: Some(IrLabelId(1)),
            ..IrNode::default()
        });

        assert_eq!(ir.labels[ir.nodes[0].label.unwrap().0].text, "Start");
        assert_eq!(ir.labels[ir.nodes[1].label.unwrap().0].text, "End");
    }

    #[test]
    fn ir_cluster_members() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "C".to_string(),
            ..IrNode::default()
        });

        ir.clusters.push(IrCluster {
            id: IrClusterId(0),
            title: None,
            members: vec![IrNodeId(0), IrNodeId(1)],
            grid_span: 0,
            span: Span::default(),
            c4_boundary_type: None,
            classes: Vec::new(),
        });
        assert_eq!(ir.clusters[0].members.len(), 2);
        assert_eq!(ir.clusters[0].members[0], IrNodeId(0));
        assert_eq!(ir.clusters[0].members[1], IrNodeId(1));
    }

    #[test]
    fn ir_subgraph_parent_child_hierarchy() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(0),
            key: "root".to_string(),
            parent: None,
            children: vec![IrSubgraphId(1)],
            ..IrSubgraph::default()
        });
        ir.graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(1),
            key: "child".to_string(),
            parent: Some(IrSubgraphId(0)),
            children: vec![],
            ..IrSubgraph::default()
        });

        let roots = ir.graph.root_subgraphs();
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].key, "root");

        let leaves = ir.graph.leaf_subgraphs();
        assert_eq!(leaves.len(), 1);
        assert_eq!(leaves[0].key, "child");
    }

    #[test]
    fn graph_ir_node_query_by_id() {
        let mut graph = super::MermaidGraphIr::default();
        graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(0),
            kind: IrNodeKind::Generic,
            clusters: vec![],
            subgraphs: vec![],
        });
        graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(1),
            kind: IrNodeKind::Entity,
            clusters: vec![],
            subgraphs: vec![],
        });
        assert_eq!(graph.node(IrNodeId(0)).unwrap().kind, IrNodeKind::Generic);
        assert_eq!(graph.node(IrNodeId(1)).unwrap().kind, IrNodeKind::Entity);
        assert!(graph.node(IrNodeId(99)).is_none());
    }

    #[test]
    fn graph_ir_edge_query() {
        let mut graph = super::MermaidGraphIr::default();
        graph.edges.push(IrGraphEdge {
            edge_id: 0,
            kind: IrEdgeKind::Generic,
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            span: Span::default(),
        });
        assert_eq!(graph.edge(0).unwrap().kind, IrEdgeKind::Generic);
        assert!(graph.edge(99).is_none());
    }

    #[test]
    fn graph_ir_cluster_query() {
        let mut graph = super::MermaidGraphIr::default();
        graph.clusters.push(IrGraphCluster {
            cluster_id: IrClusterId(0),
            title: None,
            members: vec![IrNodeId(0), IrNodeId(1)],
            subgraph: None,
            grid_span: 0,
            span: Span::default(),
        });
        let cluster = graph.cluster(IrClusterId(0)).unwrap();
        assert_eq!(cluster.members.len(), 2);
        assert!(graph.cluster(IrClusterId(99)).is_none());
    }

    #[test]
    fn graph_ir_subgraph_by_key() {
        let mut graph = super::MermaidGraphIr::default();
        graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(0),
            key: "alpha".to_string(),
            ..IrSubgraph::default()
        });
        graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(1),
            key: "beta".to_string(),
            ..IrSubgraph::default()
        });
        graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(2),
            key: "alpha".to_string(),
            ..IrSubgraph::default()
        });

        let alpha = graph.subgraphs_by_key("alpha");
        assert_eq!(alpha.len(), 2);
        assert_eq!(
            graph.first_subgraph_by_key("beta").unwrap().id,
            IrSubgraphId(1)
        );
        assert!(graph.first_subgraph_by_key("missing").is_none());
    }

    #[test]
    fn graph_ir_node_clusters_and_subgraphs() {
        let mut graph = super::MermaidGraphIr::default();
        graph.nodes.push(IrGraphNode {
            node_id: IrNodeId(0),
            kind: IrNodeKind::Generic,
            clusters: vec![IrClusterId(0)],
            subgraphs: vec![IrSubgraphId(0)],
        });
        graph.clusters.push(IrGraphCluster {
            cluster_id: IrClusterId(0),
            title: None,
            members: vec![IrNodeId(0)],
            subgraph: Some(IrSubgraphId(0)),
            grid_span: 0,
            span: Span::default(),
        });
        graph.subgraphs.push(IrSubgraph {
            id: IrSubgraphId(0),
            key: "sub1".to_string(),
            members: vec![IrNodeId(0)],
            cluster: Some(IrClusterId(0)),
            ..IrSubgraph::default()
        });

        let node_clusters = graph.node_clusters(IrNodeId(0));
        assert_eq!(node_clusters.len(), 1);
        let node_subgraphs = graph.node_subgraphs(IrNodeId(0));
        assert_eq!(node_subgraphs.len(), 1);
        assert_eq!(node_subgraphs[0].key, "sub1");
    }

    #[test]
    fn ir_serde_roundtrip_preserves_all_fields() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.direction = GraphDirection::LR;
        ir.labels.push(IrLabel {
            text: "Hello".to_string(),
            ..IrLabel::default()
        });
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            label: Some(IrLabelId(0)),
            shape: NodeShape::Diamond,
            implicit: true,
            ..IrNode::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(0)),
            arrow: ArrowType::DottedArrow,
            ..IrEdge::default()
        });

        let json = serde_json::to_string(&ir).expect("serialize");
        let deser: MermaidDiagramIr = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deser.diagram_type, DiagramType::Flowchart);
        assert_eq!(deser.direction, GraphDirection::LR);
        assert_eq!(deser.nodes.len(), 1);
        assert_eq!(deser.nodes[0].id, "A");
        assert_eq!(deser.nodes[0].shape, NodeShape::Diamond);
        assert!(deser.nodes[0].implicit);
        assert_eq!(deser.edges.len(), 1);
        assert_eq!(deser.edges[0].arrow, ArrowType::DottedArrow);
        assert_eq!(deser.labels.len(), 1);
        assert_eq!(deser.labels[0].text, "Hello");
    }

    #[test]
    fn ir_diagnostics_add_and_filter() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.add_diagnostic(Diagnostic {
            severity: DiagnosticSeverity::Warning,
            category: DiagnosticCategory::Recovery,
            message: "auto-created node".to_string(),
            ..Diagnostic::default()
        });
        ir.add_diagnostic(Diagnostic {
            severity: DiagnosticSeverity::Error,
            category: DiagnosticCategory::Parser,
            message: "syntax error".to_string(),
            ..Diagnostic::default()
        });
        ir.add_diagnostic(Diagnostic {
            severity: DiagnosticSeverity::Info,
            category: DiagnosticCategory::Inference,
            message: "fuzzy match".to_string(),
            ..Diagnostic::default()
        });

        assert_eq!(ir.diagnostics.len(), 3);
        assert!(ir.has_errors());
        let warnings: Vec<_> = ir
            .diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Warning)
            .collect();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].message, "auto-created node");
    }

    #[test]
    fn ir_implicit_node_flag() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "Explicit".to_string(),
            implicit: false,
            ..IrNode::default()
        });
        ir.nodes.push(IrNode {
            id: "Implicit".to_string(),
            implicit: true,
            ..IrNode::default()
        });
        let implicit_count = ir.nodes.iter().filter(|n| n.implicit).count();
        assert_eq!(implicit_count, 1);
    }

    #[test]
    fn ir_edge_kinds_are_distinct() {
        let kinds = [
            IrEdgeKind::Generic,
            IrEdgeKind::Relationship,
            IrEdgeKind::Message,
            IrEdgeKind::Timeline,
            IrEdgeKind::Dependency,
            IrEdgeKind::Commit,
        ];
        for (i, a) in kinds.iter().enumerate() {
            for (j, b) in kinds.iter().enumerate() {
                if i == j {
                    assert_eq!(a, b);
                } else {
                    assert_ne!(a, b);
                }
            }
        }
    }

    #[test]
    fn ir_node_kinds_are_distinct() {
        let kinds = [
            IrNodeKind::Generic,
            IrNodeKind::Entity,
            IrNodeKind::Participant,
            IrNodeKind::State,
            IrNodeKind::Task,
            IrNodeKind::Event,
            IrNodeKind::Commit,
            IrNodeKind::Requirement,
            IrNodeKind::Slice,
            IrNodeKind::Point,
        ];
        for (i, a) in kinds.iter().enumerate() {
            for (j, b) in kinds.iter().enumerate() {
                if i == j {
                    assert_eq!(a, b);
                } else {
                    assert_ne!(a, b);
                }
            }
        }
    }

    // ── Styling type tests ──────────────────────────────────────────

    #[test]
    fn css_color_keywords_have_standard_srgb_values() {
        for (keyword, expected) in [
            ("aliceblue", [240, 248, 255]),
            ("navy", [0, 0, 128]),
            ("green", [0, 128, 0]),
            ("lime", [0, 255, 0]),
            ("rebeccapurple", [102, 51, 153]),
            ("darkslategray", [47, 79, 79]),
            ("papayawhip", [255, 239, 213]),
            ("yellowgreen", [154, 205, 50]),
        ] {
            assert!(super::is_css_named_color(keyword), "{keyword}");
            assert_eq!(
                super::css_named_color_rgb(keyword),
                Some(expected),
                "{keyword}"
            );
        }
        for (left, right) in [
            ("aqua", "cyan"),
            ("fuchsia", "magenta"),
            ("gray", "grey"),
            ("darkgray", "darkgrey"),
            ("darkslategray", "darkslategrey"),
            ("dimgray", "dimgrey"),
            ("lightgray", "lightgrey"),
            ("lightslategray", "lightslategrey"),
            ("slategray", "slategrey"),
        ] {
            let color = super::css_named_color_rgb(left).expect("standard color");
            assert_eq!(
                super::css_named_color_rgb(right),
                Some(color),
                "{left}/{right}"
            );
        }
        assert!(super::is_css_named_color("transparent"));
        assert_eq!(super::css_named_color_rgb("transparent"), None);
        for value in [
            "currentcolor",
            "canvastext",
            "unknown",
            "#ffffff",
            "Blue",
            " blue",
        ] {
            assert!(!super::is_css_named_color(value), "{value}");
            assert_eq!(super::css_named_color_rgb(value), None, "{value}");
        }
    }

    #[test]
    fn parse_style_string_basic() {
        let style = parse_style_string("fill:#f9f,stroke:#333,stroke-width:4px");
        assert_eq!(style.properties.get("fill").unwrap(), "#f9f");
        assert_eq!(style.properties.get("stroke").unwrap(), "#333");
        assert_eq!(style.properties.get("stroke-width").unwrap(), "4px");
    }

    #[test]
    fn parse_style_string_semicolons() {
        let style = parse_style_string("fill: #fff; stroke: #000; opacity: 0.5");
        assert_eq!(style.properties.get("fill").unwrap(), "#fff");
        assert_eq!(style.properties.get("stroke").unwrap(), "#000");
        assert_eq!(style.properties.get("opacity").unwrap(), "0.5");
    }

    #[test]
    fn parse_style_string_preserves_parens() {
        let style = parse_style_string("fill:rgb(255,128,0),stroke:rgba(0,0,0,0.5)");
        assert_eq!(style.properties.get("fill").unwrap(), "rgb(255,128,0)");
        assert_eq!(style.properties.get("stroke").unwrap(), "rgba(0,0,0,0.5)");
    }

    #[test]
    fn parse_style_string_preserves_dasharray_commas() {
        let style = parse_style_string("stroke-dasharray:5,5,10,stroke:#333");
        assert_eq!(style.properties.get("stroke-dasharray").unwrap(), "5,5,10");
        assert_eq!(style.properties.get("stroke").unwrap(), "#333");
    }

    #[test]
    fn parse_style_string_with_rejections_reports_unknown_and_unsafe() {
        let (style, rejected) =
            parse_style_string_with_rejections("fill:#fff,shadow:2px,color:javascript:alert(1)");
        assert!(style.properties.contains_key("fill"));
        assert!(rejected.contains(&"shadow".to_string()));
        assert!(rejected.contains(&"color".to_string()));
    }

    #[test]
    fn parse_style_string_empty_input() {
        let style = parse_style_string("");
        assert!(style.is_empty());
    }

    #[test]
    fn parse_style_string_whitespace_only() {
        let style = parse_style_string("   ,  ;  ");
        assert!(style.is_empty());
    }

    #[test]
    fn sanitize_rejects_url() {
        assert!(sanitize_style_value("url(http://evil.com)").is_none());
    }

    #[test]
    fn sanitize_rejects_url_with_whitespace() {
        assert!(sanitize_style_value("url (http://evil.com)").is_none());
        assert!(sanitize_style_value("url\t(#id)").is_none());
    }

    #[test]
    fn sanitize_rejects_javascript() {
        assert!(sanitize_style_value("javascript:alert(1)").is_none());
        assert!(sanitize_style_value("JaVaScRiPt:alert(1)").is_none());
    }

    #[test]
    fn sanitize_rejects_event_handlers() {
        assert!(sanitize_style_value("onclick=alert(1)").is_none());
        assert!(sanitize_style_value("onerror=fetch()").is_none());
        assert!(sanitize_style_value("OnLoAd=alert(1)").is_none());
    }

    #[test]
    fn sanitize_rejects_xml_injection() {
        assert!(sanitize_style_value("<script>").is_none());
        assert!(sanitize_style_value("val>ue").is_none());
    }

    #[test]
    fn sanitize_rejects_brace_injection() {
        assert!(sanitize_style_value("red} .evil{color:red").is_none());
    }

    #[test]
    fn sanitize_rejects_backslash_escape() {
        assert!(sanitize_style_value("url\\(http://evil.com)").is_none());
    }

    #[test]
    fn sanitize_rejects_css_comment_obfuscation() {
        assert!(sanitize_style_value("u/**/rl(#id)").is_none());
        assert!(sanitize_style_value("ja/**/vascript:alert(1)").is_none());
    }

    #[test]
    fn sanitize_rejects_control_characters() {
        assert!(sanitize_style_value("rgb(1,\n2,3)").is_none());
    }

    #[test]
    fn sanitize_rejects_expression() {
        assert!(sanitize_style_value("expression(alert(1))").is_none());
        assert!(sanitize_style_value("ExPrEsSiOn(alert(1))").is_none());
    }

    #[test]
    fn sanitize_accepts_normal_values() {
        assert_eq!(sanitize_style_value("#f9f").unwrap(), "#f9f");
        assert_eq!(sanitize_style_value("4px").unwrap(), "4px");
        assert_eq!(
            sanitize_style_value("rgb(255,128,0)").unwrap(),
            "rgb(255,128,0)"
        );
        assert_eq!(sanitize_style_value("bold").unwrap(), "bold");
    }

    #[test]
    fn sanitize_trims_whitespace() {
        assert_eq!(sanitize_style_value("  #fff  ").unwrap(), "#fff");
    }

    fn sanitize_style_value_double_lowercase_reference(value: &str) -> Option<String> {
        let lower = value.to_ascii_lowercase();
        let trimmed = lower.trim();

        let contains_url_function = |input: &str| -> bool {
            let bytes = input.as_bytes();
            let mut index = 0usize;
            while index + 3 <= bytes.len() {
                if bytes[index] == b'u' && bytes[index + 1] == b'r' && bytes[index + 2] == b'l' {
                    if index > 0
                        && (bytes[index - 1].is_ascii_alphanumeric()
                            || bytes[index - 1] == b'-'
                            || bytes[index - 1] == b'_')
                    {
                        index += 1;
                        continue;
                    }
                    let mut cursor = index + 3;
                    while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                        cursor += 1;
                    }
                    if cursor < bytes.len() && bytes[cursor] == b'(' {
                        return true;
                    }
                }
                index += 1;
            }
            false
        };

        if contains_url_function(trimmed) {
            return None;
        }
        if value.contains("/*") || value.contains("*/") {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains("javascript:") {
            return None;
        }
        if lower.contains("onclick")
            || lower.contains("onerror")
            || lower.contains("onload")
            || lower.contains("onmouseover")
        {
            return None;
        }
        if value.contains('<') || value.contains('>') {
            return None;
        }
        if value.contains('{') || value.contains('}') {
            return None;
        }
        if value.contains('\\') || value.chars().any(char::is_control) {
            return None;
        }
        if lower.contains("expression(") {
            return None;
        }

        Some(value.trim().to_owned())
    }

    const SANITIZE_STYLE_VALUE_PERF_CORPUS: &[&str] = &[
        "#f9f",
        "  #334155  ",
        "2px",
        "0.75",
        "rgb(255,128,0)",
        "rgba(15,23,42,0.65)",
        "bold",
        "Inter, sans-serif",
        "drop-shadow(0 1px 2px #000)",
        "5,5,10",
        "round",
        "none",
        "JaVaScRiPt:alert(1)",
        "url (#marker)",
        "OnLoAd=alert(1)",
        "red} .evil{color:red",
    ];

    #[test]
    fn sanitize_style_value_single_lowercase_matches_reference() {
        for value in SANITIZE_STYLE_VALUE_PERF_CORPUS {
            assert_eq!(
                sanitize_style_value(value),
                sanitize_style_value_double_lowercase_reference(value),
                "style value {value:?}"
            );
        }
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_sanitize_style_value_redundant_lowercase_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 40_000;
        const ROUNDS: usize = 9;

        fn measure(
            sanitizer: fn(&str) -> Option<String>,
            iterations: usize,
        ) -> std::time::Duration {
            let started = Instant::now();
            for _ in 0..iterations {
                for value in SANITIZE_STYLE_VALUE_PERF_CORPUS {
                    black_box(sanitizer(black_box(value)));
                }
            }
            started.elapsed()
        }

        for value in SANITIZE_STYLE_VALUE_PERF_CORPUS {
            assert_eq!(
                sanitize_style_value(value),
                sanitize_style_value_double_lowercase_reference(value)
            );
        }

        black_box(measure(
            sanitize_style_value_double_lowercase_reference,
            ITERATIONS / 10,
        ));
        black_box(measure(sanitize_style_value, ITERATIONS / 10));

        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            if round % 2 == 0 {
                baseline_ns.push(
                    measure(sanitize_style_value_double_lowercase_reference, ITERATIONS).as_nanos(),
                );
                candidate_ns.push(measure(sanitize_style_value, ITERATIONS).as_nanos());
            } else {
                candidate_ns.push(measure(sanitize_style_value, ITERATIONS).as_nanos());
                baseline_ns.push(
                    measure(sanitize_style_value_double_lowercase_reference, ITERATIONS).as_nanos(),
                );
            }
        }
        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let improvement_pct = (baseline_median_ns as f64 - candidate_median_ns as f64) * 100.0
            / baseline_median_ns as f64;

        println!(
            "PERF sanitize_style_value redundant_lowercase baseline_median_ns={baseline_median_ns} candidate_median_ns={candidate_median_ns} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS} values={}",
            SANITIZE_STYLE_VALUE_PERF_CORPUS.len()
        );
    }

    #[test]
    fn safe_link_target_blocks_unsafe_schemes_in_strict_mode() {
        assert!(!is_safe_link_target(
            "javascript:alert(1)",
            MermaidSanitizeMode::Strict
        ));
        assert!(!is_safe_link_target(
            "data:text/html,evil",
            MermaidSanitizeMode::Strict
        ));
        assert!(!is_safe_link_target(
            "//example.com",
            MermaidSanitizeMode::Strict
        ));
    }

    #[test]
    fn safe_link_target_allows_http_and_relative_in_strict_mode() {
        assert!(is_safe_link_target(
            "https://example.com",
            MermaidSanitizeMode::Strict
        ));
        assert!(is_safe_link_target(
            "/docs/index.html",
            MermaidSanitizeMode::Strict
        ));
    }

    #[test]
    fn safe_link_target_lenient_allows_anything() {
        assert!(is_safe_link_target(
            "javascript:alert(1)",
            MermaidSanitizeMode::Lenient
        ));
    }

    fn decode_percent_triplets_linear_reference(input: &str) -> String {
        let bytes = input.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut index = 0usize;

        while index < bytes.len() {
            if bytes[index] == b'%' && index + 2 < bytes.len() {
                let high = super::decode_hex_nibble(bytes[index + 1]);
                let low = super::decode_hex_nibble(bytes[index + 2]);
                if let (Some(high), Some(low)) = (high, low) {
                    decoded.push((high << 4) | low);
                    index += 3;
                    continue;
                }
            }

            decoded.push(bytes[index]);
            index += 1;
        }

        String::from_utf8_lossy(&decoded).to_string()
    }

    fn is_safe_link_target_linear_decode_reference(
        target: &str,
        sanitize_mode: MermaidSanitizeMode,
    ) -> bool {
        let decoded = decode_percent_triplets_linear_reference(target);
        let trimmed = decoded.trim_matches(|c: char| c.is_whitespace() || c.is_control());
        if trimmed.is_empty() {
            return false;
        }
        if sanitize_mode == MermaidSanitizeMode::Lenient {
            return true;
        }
        if trimmed.starts_with("//") || trimmed.starts_with("\\\\") {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();

        if let Some(colon_idx) = lower.find(':') {
            matches!(&lower[..colon_idx], "http" | "https" | "mailto" | "tel")
        } else {
            !lower.contains("&#") && !lower.contains("&colon")
        }
    }

    const SAFE_LINK_TARGET_PERF_CORPUS: &[&str] = &[
        "https://example.com/docs/index.html",
        "http://example.com/a?b=c#fragment",
        "mailto:user@example.com",
        "tel:+15551234567",
        "/docs/guide/index.html",
        "../relative/path",
        "#section-anchor",
        "docs/My Diagram.html",
        "https://例え.テスト/路径",
        "  HTTPS://EXAMPLE.COM/docs  ",
        "javascript:alert(1)",
        "data:text/html,evil",
        "//evil.example/path",
        "\\\\evil.example\\share",
        "java&#115;cript:alert(1)",
        "relative&colon;payload",
        "",
        "   ",
        "%68ttps://example.com",
        "java%73cript:alert(1)",
        "https%3A//example.com/docs",
        "%2F%2Fevil.example/path",
        "%FF",
        "relative%20path",
    ];

    #[test]
    fn safe_link_target_no_percent_fast_path_matches_reference() {
        for mode in [MermaidSanitizeMode::Strict, MermaidSanitizeMode::Lenient] {
            for target in SAFE_LINK_TARGET_PERF_CORPUS {
                assert_eq!(
                    is_safe_link_target(target, mode),
                    is_safe_link_target_linear_decode_reference(target, mode),
                    "link target {target:?} in {mode:?} mode"
                );
            }
        }
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_safe_link_target_no_percent_decode_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 30_000;
        const ROUNDS: usize = 9;

        fn measure(
            validator: fn(&str, MermaidSanitizeMode) -> bool,
            iterations: usize,
        ) -> (u128, usize) {
            let mut accepted = 0usize;
            let started = Instant::now();
            for _ in 0..iterations {
                for mode in [MermaidSanitizeMode::Strict, MermaidSanitizeMode::Lenient] {
                    for target in SAFE_LINK_TARGET_PERF_CORPUS {
                        accepted +=
                            usize::from(black_box(validator(black_box(target), black_box(mode))));
                    }
                }
            }
            (started.elapsed().as_nanos(), accepted)
        }

        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (baseline, candidate) = if round % 2 == 0 {
                (
                    measure(is_safe_link_target_linear_decode_reference, ITERATIONS),
                    measure(is_safe_link_target, ITERATIONS),
                )
            } else {
                let candidate = measure(is_safe_link_target, ITERATIONS);
                let baseline = measure(is_safe_link_target_linear_decode_reference, ITERATIONS);
                (baseline, candidate)
            };
            assert_eq!(baseline.1, candidate.1);
            baseline_ns.push(baseline.0);
            candidate_ns.push(candidate.0);
        }

        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let improvement_pct = (baseline_median_ns as f64 - candidate_median_ns as f64) * 100.0
            / baseline_median_ns as f64;

        println!(
            "PERF safe_link_target_decode linear_median_ns={baseline_median_ns} no_percent_fast_median_ns={candidate_median_ns} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS} targets={} modes=2",
            SAFE_LINK_TARGET_PERF_CORPUS.len()
        );
    }

    #[test]
    fn ir_inline_style_to_css_string() {
        let style = IrInlineStyle::from_pairs(vec![
            ("fill".to_string(), "#f9f".to_string()),
            ("stroke".to_string(), "#333".to_string()),
        ]);
        let css = style.to_css_string();
        assert!(css.contains("fill: #f9f"));
        assert!(css.contains("stroke: #333"));
    }

    #[test]
    fn ir_inline_style_from_pairs_sanitizes() {
        let style = IrInlineStyle::from_pairs(vec![
            ("fill".to_string(), "#fff".to_string()),
            ("bad".to_string(), "javascript:alert(1)".to_string()),
        ]);
        assert_eq!(style.properties.len(), 1);
        assert!(style.properties.contains_key("fill"));
    }

    #[test]
    fn ir_inline_style_from_pairs_filters_disallowed_keys() {
        let style = IrInlineStyle::from_pairs(vec![
            (" FiLl ".to_string(), "#fff".to_string()),
            ("stroke-width".to_string(), "2px".to_string()),
            ("onclick".to_string(), "alert(1)".to_string()),
            ("--custom".to_string(), "5".to_string()),
            ("".to_string(), "ignored".to_string()),
        ]);
        assert_eq!(style.properties.len(), 2);
        assert_eq!(style.properties.get("fill"), Some(&"#fff".to_string()));
        assert_eq!(
            style.properties.get("stroke-width"),
            Some(&"2px".to_string())
        );
    }

    #[test]
    fn ir_style_def_serde_roundtrip() {
        let def = IrStyleDef {
            name: "important".to_string(),
            properties: BTreeMap::from([
                ("fill".to_string(), "#f9f".to_string()),
                ("stroke".to_string(), "#333".to_string()),
            ]),
            span: Span::default(),
        };
        let json = serde_json::to_string(&def).unwrap();
        let deser: IrStyleDef = serde_json::from_str(&json).unwrap();
        assert_eq!(deser, def);
    }

    #[test]
    fn ir_inline_style_serde_roundtrip() {
        let style = IrInlineStyle {
            properties: BTreeMap::from([("fill".to_string(), "#fff".to_string())]),
        };
        let json = serde_json::to_string(&style).unwrap();
        let deser: IrInlineStyle = serde_json::from_str(&json).unwrap();
        assert_eq!(deser, style);
    }

    #[test]
    fn populate_structured_styles_classdef() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            classes: vec!["important".to_string()],
            ..Default::default()
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::Class("important".to_string()),
            style: "fill:#f9f,stroke:#333".to_string(),
            span: Span::default(),
        });

        ir.populate_structured_styles();

        assert_eq!(ir.style_defs.len(), 1);
        assert_eq!(ir.style_defs[0].name, "important");
        assert_eq!(ir.style_defs[0].properties.get("fill").unwrap(), "#f9f");

        let node_style = ir.nodes[0].inline_style.as_ref().unwrap();
        assert_eq!(node_style.properties.get("fill").unwrap(), "#f9f");
        assert_eq!(node_style.properties.get("stroke").unwrap(), "#333");
    }

    #[test]
    fn populate_structured_styles_node_override() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            classes: vec!["cls".to_string()],
            ..Default::default()
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::Class("cls".to_string()),
            style: "fill:#fff".to_string(),
            span: Span::default(),
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::Node(IrNodeId(0)),
            style: "fill:#000".to_string(),
            span: Span::default(),
        });

        ir.populate_structured_styles();

        // Node-level style overrides classDef.
        let node_style = ir.nodes[0].inline_style.as_ref().unwrap();
        assert_eq!(node_style.properties.get("fill").unwrap(), "#000");
    }

    #[test]
    fn populate_structured_styles_default_named_and_direct_precedence() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        for (id, classes) in [
            ("plain", vec![]),
            ("named", vec!["accent".to_string()]),
            ("direct", vec!["accent".to_string()]),
            ("undefined", vec!["missing".to_string()]),
        ] {
            ir.nodes.push(IrNode {
                id: id.to_string(),
                classes,
                ..Default::default()
            });
        }
        // The named class precedes default both alphabetically and in source order.
        // Neither ordering may let default erase its more specific properties.
        for (target, style) in [
            (IrStyleTarget::Class("accent".to_string()), "fill:#f80"),
            (
                IrStyleTarget::Class("default".to_string()),
                "fill:#ddd,stroke:#123,color:#456,stroke-width:2px",
            ),
            (IrStyleTarget::Node(IrNodeId(2)), "fill:#0af,color:#fff"),
            (IrStyleTarget::Class("default".to_string()), "stroke:#789"),
        ] {
            ir.style_refs.push(IrStyleRef {
                target,
                style: style.to_string(),
                span: Span::default(),
            });
        }

        ir.populate_structured_styles();

        for (index, fill, color) in [
            (0, "#ddd", "#456"),
            (1, "#f80", "#456"),
            (2, "#0af", "#fff"),
            (3, "#ddd", "#456"),
        ] {
            let expected = BTreeMap::from([
                ("fill".to_string(), fill.to_string()),
                ("stroke".to_string(), "#789".to_string()),
                ("color".to_string(), color.to_string()),
                ("stroke-width".to_string(), "2px".to_string()),
            ]);
            assert_eq!(
                ir.nodes[index].inline_style.as_ref().unwrap().properties,
                expected,
                "node {index}"
            );
            assert_eq!(ir.resolved_node_style(index), expected);
        }
        assert!(ir.nodes[0].classes.is_empty());
        assert_eq!(ir.nodes[1].classes, ["accent"]);
        assert_eq!(ir.nodes[3].classes, ["missing"]);
    }

    #[test]
    fn populate_structured_styles_default_repopulates_after_edits() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            classes: vec!["accent".to_string()],
            ..Default::default()
        });
        for (target, style) in [
            (
                IrStyleTarget::Class("default".to_string()),
                "fill:#111,stroke:#222",
            ),
            (IrStyleTarget::Class("accent".to_string()), "fill:#333"),
            (IrStyleTarget::Node(IrNodeId(0)), "color:#444"),
        ] {
            ir.style_refs.push(IrStyleRef {
                target,
                style: style.to_string(),
                span: Span::default(),
            });
        }
        ir.populate_structured_styles();

        ir.style_refs[0].style = "fill:#aaa,stroke-width:3px".to_string();
        ir.style_refs[1].style = "fill:#bbb".to_string();
        ir.style_refs[2].style = "color:#ccc".to_string();
        ir.populate_structured_styles();

        // The prior derived inline values must not override edited declarations or
        // retain properties that were removed from them.
        assert_eq!(
            ir.resolved_node_style(0),
            BTreeMap::from([
                ("fill".to_string(), "#bbb".to_string()),
                ("color".to_string(), "#ccc".to_string()),
                ("stroke-width".to_string(), "3px".to_string()),
            ])
        );
        let styles = ir.style_defs.clone();
        let inline = ir.nodes[0].inline_style.clone();
        ir.populate_structured_styles();
        assert_eq!(ir.style_defs, styles);
        assert_eq!(ir.nodes[0].inline_style, inline);
    }

    #[test]
    fn populate_structured_styles_default_does_not_style_edges_or_clusters() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes = vec![IrNode::default(), IrNode::default()];
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            ..Default::default()
        });
        ir.clusters.push(IrCluster {
            members: vec![IrNodeId(0), IrNodeId(1)],
            classes: vec!["boundary".to_string()],
            ..Default::default()
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::Class("default".to_string()),
            style: "fill:#abc,stroke:#123".to_string(),
            span: Span::default(),
        });
        let clusters = ir.clusters.clone();
        let refs = ir.style_refs.clone();

        ir.populate_structured_styles();

        let expected = BTreeMap::from([
            ("fill".to_string(), "#abc".to_string()),
            ("stroke".to_string(), "#123".to_string()),
        ]);
        assert_eq!(ir.resolved_node_style(0), expected);
        assert_eq!(ir.resolved_node_style(1), expected);
        assert!(ir.edges[0].inline_style.is_none());
        assert_eq!(ir.clusters, clusters);
        assert_eq!(ir.style_refs, refs);
    }

    #[test]
    fn populate_structured_styles_resolver_raw_fallback_and_inline_priority() {
        let mut raw = MermaidDiagramIr::empty(DiagramType::Flowchart);
        raw.nodes.push(IrNode {
            id: "A".to_string(),
            classes: vec!["accent".to_string()],
            ..Default::default()
        });
        for (target, style) in [
            (
                IrStyleTarget::Class("default".to_string()),
                "fill:#abc,stroke:#123,stroke-width:2px,position:absolute",
            ),
            (
                IrStyleTarget::Class("accent".to_string()),
                "fill:#def,color:#456",
            ),
            (
                IrStyleTarget::Node(IrNodeId(0)),
                "fill:#fed,color:url(https://example.com/unsafe)",
            ),
        ] {
            raw.style_refs.push(IrStyleRef {
                target,
                style: style.to_string(),
                span: Span::default(),
            });
        }
        let mut populated = raw.clone();
        populated.populate_structured_styles();
        assert_eq!(raw.resolved_node_style(0), populated.resolved_node_style(0));

        let inline = IrInlineStyle {
            properties: BTreeMap::from([
                ("fill".to_string(), "#000".to_string()),
                ("color".to_string(), "#789".to_string()),
            ]),
        };
        raw.nodes[0].inline_style = Some(Box::new(inline.clone()));
        populated.nodes[0].inline_style = Some(Box::new(inline));
        let expected = BTreeMap::from([
            ("fill".to_string(), "#000".to_string()),
            ("color".to_string(), "#789".to_string()),
            ("stroke".to_string(), "#123".to_string()),
            ("stroke-width".to_string(), "2px".to_string()),
        ]);
        assert_eq!(raw.resolved_node_style(0), expected);
        assert_eq!(populated.resolved_node_style(0), expected);
        assert!(raw.resolved_node_style(usize::MAX).is_empty());
    }

    #[test]
    fn populate_structured_styles_link_default_and_specific() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            ..Default::default()
        });
        ir.nodes.push(IrNode {
            id: "B".to_string(),
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            ..IrEdge::default()
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::LinkDefault,
            style: "stroke:#aaa".to_string(),
            span: Span::default(),
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::Link(0),
            style: "stroke:#f00".to_string(),
            span: Span::default(),
        });

        ir.populate_structured_styles();

        let edge_style = ir.edges[0].inline_style.as_ref().unwrap();
        // Specific linkStyle overrides default.
        assert_eq!(edge_style.properties.get("stroke").unwrap(), "#f00");
    }

    #[test]
    fn populate_structured_styles_keeps_semantic_edge_dashes() {
        for (default, stroke) in [
            ("stroke:#f00", Some("#f00")),
            ("stroke-dasharray:none", None),
            ("stroke:#f00,stroke-dasharray:none", Some("#f00")),
        ] {
            let mut ir = MermaidDiagramIr::empty(DiagramType::Class);
            // This is how the class parser represents a realization: the enum carries its
            // hollow triangle, while the inline declaration carries the semantic dashed line.
            ir.edges.push(IrEdge {
                arrow: ArrowType::InheritanceReverse,
                inline_style: Some(Box::new(parse_style_string("stroke-dasharray:5"))),
                ..Default::default()
            });
            ir.style_refs.push(IrStyleRef {
                target: IrStyleTarget::LinkDefault,
                style: default.to_string(),
                span: Span::default(),
            });

            ir.populate_structured_styles();

            let properties = &ir.edges[0].inline_style.as_ref().unwrap().properties;
            assert_eq!(
                properties.get("stroke-dasharray").unwrap(),
                "5",
                "{default}"
            );
            assert_eq!(
                properties.get("stroke").map(String::as_str),
                stroke,
                "{default}"
            );
        }
    }

    #[test]
    fn populate_structured_styles_source_edge_inline_overrides_indexed_and_default() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.edges.push(IrEdge {
            inline_style: Some(Box::new(parse_style_string("stroke:#0f0,stroke-width:4"))),
            ..Default::default()
        });
        ir.edges.push(IrEdge::default());
        for (target, style) in [
            (
                IrStyleTarget::LinkDefault,
                "stroke:#aaa,stroke-width:1,color:#123",
            ),
            (
                IrStyleTarget::Link(0),
                "stroke:#00f,stroke-width:2,opacity:0.5",
            ),
            (IrStyleTarget::Link(1), "stroke:#f00"),
        ] {
            ir.style_refs.push(IrStyleRef {
                target,
                style: style.to_string(),
                span: Span::default(),
            });
        }

        ir.populate_structured_styles();

        assert_eq!(
            ir.edges[0].inline_style.as_ref().unwrap().properties,
            BTreeMap::from([
                ("stroke".into(), "#0f0".into()),
                ("stroke-width".into(), "4".into()),
                ("color".into(), "#123".into()),
                ("opacity".into(), "0.5".into()),
            ])
        );
        assert_eq!(
            ir.edges[1].inline_style.as_ref().unwrap().properties,
            BTreeMap::from([
                ("stroke".into(), "#f00".into()),
                ("stroke-width".into(), "1".into()),
                ("color".into(), "#123".into()),
            ])
        );
    }

    #[test]
    fn populate_structured_styles_edges_repopulate_after_ref_edits_and_roundtrip() {
        let mut original = MermaidDiagramIr::empty(DiagramType::Class);
        original.edges.push(IrEdge {
            arrow: ArrowType::InheritanceReverse,
            inline_style: Some(Box::new(parse_style_string("stroke-dasharray:5"))),
            extras: Some(Box::new(super::IrEdgeExtras {
                co_arrow: Some(ArrowType::CompositionReverse),
                ..Default::default()
            })),
            ..Default::default()
        });
        original.edges.push(IrEdge::default());
        for (target, style) in [
            (
                IrStyleTarget::LinkDefault,
                "stroke:#f00,stroke-width:2,color:#123",
            ),
            (IrStyleTarget::Link(0), "stroke-width:3"),
        ] {
            original.style_refs.push(IrStyleRef {
                target,
                style: style.to_string(),
                span: Span::default(),
            });
        }
        original.populate_structured_styles();
        let restored: MermaidDiagramIr =
            serde_json::from_str(&serde_json::to_string(&original).unwrap()).unwrap();
        assert_eq!(restored, original);

        for mut ir in [original, restored] {
            ir.style_refs[0].style = "stroke:#00f,opacity:0.5".into();
            ir.style_refs[1].style = "stroke-width:4".into();
            ir.populate_structured_styles();
            assert_eq!(
                ir.edges[0].inline_style.as_ref().unwrap().properties,
                BTreeMap::from([
                    ("stroke".into(), "#00f".into()),
                    ("stroke-dasharray".into(), "5".into()),
                    ("stroke-width".into(), "4".into()),
                    ("opacity".into(), "0.5".into()),
                ])
            );
            assert_eq!(
                ir.edges[1].inline_style.as_ref().unwrap().properties,
                BTreeMap::from([
                    ("stroke".into(), "#00f".into()),
                    ("opacity".into(), "0.5".into()),
                ])
            );
            let once = ir.clone();
            ir.populate_structured_styles();
            assert_eq!(ir, once);

            ir.style_refs.clear();
            ir.populate_structured_styles();
            assert_eq!(
                ir.edges[0].inline_style.as_ref().unwrap().properties,
                BTreeMap::from([("stroke-dasharray".into(), "5".into())])
            );
            assert_eq!(ir.edges[0].co_arrow(), Some(ArrowType::CompositionReverse));
            assert!(
                ir.edges[0]
                    .extras
                    .as_ref()
                    .unwrap()
                    .style_provenance
                    .is_none()
            );
            assert!(ir.edges[1].inline_style.is_none());
            assert!(ir.edges[1].extras.is_none());
        }
    }

    #[test]
    fn populate_structured_styles_recognizes_inline_edge_edits() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Class);
        ir.edges.push(IrEdge {
            inline_style: Some(Box::new(parse_style_string("stroke-dasharray:5"))),
            ..Default::default()
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::LinkDefault,
            style: "stroke:#f00,stroke-width:2".into(),
            span: Span::default(),
        });
        ir.populate_structured_styles();
        let current = &mut ir.edges[0].inline_style.as_mut().unwrap().properties;
        current.insert("stroke".into(), "#a0a".into());
        current.insert("opacity".into(), "0.7".into());
        current.remove("stroke-dasharray");
        ir.style_refs[0].style = "stroke:#00f,stroke-width:4,stroke-dasharray:none".into();

        ir.populate_structured_styles();

        assert_eq!(
            ir.edges[0].inline_style.as_ref().unwrap().properties,
            BTreeMap::from([
                ("stroke".into(), "#a0a".into()),
                ("stroke-width".into(), "4".into()),
                ("stroke-dasharray".into(), "none".into()),
                ("opacity".into(), "0.7".into()),
            ])
        );
        ir.style_refs.clear();
        ir.populate_structured_styles();
        assert_eq!(
            ir.edges[0].inline_style.as_ref().unwrap().properties,
            BTreeMap::from([
                ("stroke".into(), "#a0a".into()),
                ("opacity".into(), "0.7".into()),
            ])
        );
    }

    #[test]
    fn populate_structured_styles_idempotent() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            classes: vec!["cls".to_string()],
            ..Default::default()
        });
        ir.style_refs.push(IrStyleRef {
            target: IrStyleTarget::Class("cls".to_string()),
            style: "fill:#fff".to_string(),
            span: Span::default(),
        });

        ir.populate_structured_styles();
        let first = ir.nodes[0].inline_style.clone();
        let first_defs = ir.style_defs.clone();

        ir.populate_structured_styles();
        assert_eq!(ir.nodes[0].inline_style, first);
        assert_eq!(ir.style_defs, first_defs);
    }

    #[test]
    fn is_allowed_style_property_checks() {
        assert!(is_allowed_style_property("fill"));
        assert!(is_allowed_style_property("stroke-width"));
        assert!(is_allowed_style_property("font-size"));
        assert!(is_allowed_style_property("filter"));
        assert!(!is_allowed_style_property("display"));
        assert!(!is_allowed_style_property("position"));
    }

    const REJECTED_STYLE_PROPERTIES: &[&str] = &[
        "",
        "Fill",
        "display",
        "position",
        "visibility",
        "transform",
        "stroke_width",
        "font",
        "font-colour",
        "onclick",
        "--custom",
    ];

    fn is_allowed_style_property_linear_reference(property: &str) -> bool {
        ALLOWED_STYLE_PROPERTIES_REFERENCE.contains(&property)
    }

    #[test]
    fn style_property_literal_match_equals_linear_reference() {
        for property in ALLOWED_STYLE_PROPERTIES_REFERENCE
            .iter()
            .chain(REJECTED_STYLE_PROPERTIES)
        {
            assert_eq!(
                is_allowed_style_property(property),
                is_allowed_style_property_linear_reference(property),
                "style property {property:?}"
            );
        }
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn perf_style_property_literal_match_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 250_000;
        const ROUNDS: usize = 9;

        fn measure(validator: fn(&str) -> bool, iterations: usize) -> (u128, usize) {
            let mut accepted = 0usize;
            let started = Instant::now();
            for _ in 0..iterations {
                for property in ALLOWED_STYLE_PROPERTIES_REFERENCE
                    .iter()
                    .chain(REJECTED_STYLE_PROPERTIES)
                {
                    accepted += usize::from(black_box(validator(black_box(property))));
                }
            }
            (started.elapsed().as_nanos(), accepted)
        }

        let expected_accepted = ALLOWED_STYLE_PROPERTIES_REFERENCE.len() * ITERATIONS;
        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (first, first_accepted, second, second_accepted) = if round % 2 == 0 {
                let baseline = measure(is_allowed_style_property_linear_reference, ITERATIONS);
                let candidate = measure(is_allowed_style_property, ITERATIONS);
                (baseline.0, baseline.1, candidate.0, candidate.1)
            } else {
                let candidate = measure(is_allowed_style_property, ITERATIONS);
                let baseline = measure(is_allowed_style_property_linear_reference, ITERATIONS);
                (baseline.0, baseline.1, candidate.0, candidate.1)
            };
            assert_eq!(first_accepted, expected_accepted);
            assert_eq!(second_accepted, expected_accepted);
            baseline_ns.push(first);
            candidate_ns.push(second);
        }

        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let improvement_pct = (baseline_median_ns as f64 - candidate_median_ns as f64) * 100.0
            / baseline_median_ns as f64;

        println!(
            "PERF style_property_lookup linear_median_ns={baseline_median_ns} literal_match_median_ns={candidate_median_ns} improvement_pct={improvement_pct:.3} parity=exact accepted={expected_accepted} rounds={ROUNDS} iterations={ITERATIONS} values={}",
            ALLOWED_STYLE_PROPERTIES_REFERENCE.len() + REJECTED_STYLE_PROPERTIES.len()
        );
    }

    #[test]
    fn parse_style_string_rejects_unsafe_values() {
        let style =
            parse_style_string("fill:url(http://evil.com),stroke:#333,color:javascript:alert(1)");
        // fill and color should be rejected, stroke should remain.
        assert!(!style.properties.contains_key("fill"));
        assert!(!style.properties.contains_key("color"));
        assert_eq!(style.properties.get("stroke").unwrap(), "#333");
    }

    #[test]
    fn node_inline_style_serializes_in_ir() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            id: "A".to_string(),
            inline_style: Some(Box::new(IrInlineStyle {
                properties: BTreeMap::from([("fill".to_string(), "#abc".to_string())]),
            })),
            ..Default::default()
        });

        let json = serde_json::to_string(&ir).unwrap();
        let deser: MermaidDiagramIr = serde_json::from_str(&json).unwrap();
        let node_style = deser.nodes[0].inline_style.as_ref().unwrap();
        assert_eq!(node_style.properties.get("fill").unwrap(), "#abc");
    }

    // ── FxHash collection type tests ─────────────────────────────────

    #[test]
    fn node_map_and_set_work_with_sequential_ids() {
        let mut map: NodeMap<&str> = NodeMap::default();
        map.insert(IrNodeId(0), "alpha");
        map.insert(IrNodeId(1), "beta");
        map.insert(IrNodeId(2), "gamma");
        assert_eq!(map.len(), 3);
        assert_eq!(map.get(&IrNodeId(1)), Some(&"beta"));

        let mut set: NodeSet = NodeSet::default();
        set.insert(IrNodeId(0));
        set.insert(IrNodeId(5));
        assert!(set.contains(&IrNodeId(0)));
        assert!(!set.contains(&IrNodeId(3)));
    }

    #[test]
    fn edge_map_works_with_index_keys() {
        let mut map: EdgeMap<f32> = EdgeMap::default();
        map.insert(0, 1.5);
        map.insert(42, 2.7);
        assert_eq!(map.get(&0), Some(&1.5));
        assert_eq!(map.get(&42), Some(&2.7));
    }

    #[test]
    fn ir_constraint_set_and_alien_data_structures_work_end_to_end() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        for id in ["api_gateway", "api_auth", "db_primary", "worker_cron"] {
            ir.nodes.push(IrNode {
                id: id.to_string(),
                ..Default::default()
            });
        }
        // Edges: 0 -> 1, 1 -> 2, duplicate 0 -> 1
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(1)),
            to: IrEndpoint::Node(IrNodeId(2)),
            arrow: ArrowType::Arrow,
            ..Default::default()
        });
        ir.edges.push(IrEdge {
            from: IrEndpoint::Node(IrNodeId(0)),
            to: IrEndpoint::Node(IrNodeId(1)),
            arrow: ArrowType::Arrow,
            ..Default::default()
        });

        // Clusters: c0=[0, 1], c1=[1, 2]
        ir.clusters.push(IrCluster {
            id: IrClusterId(0),
            members: vec![IrNodeId(0), IrNodeId(1)],
            ..Default::default()
        });
        ir.clusters.push(IrCluster {
            id: IrClusterId(1),
            members: vec![IrNodeId(1), IrNodeId(2)],
            ..Default::default()
        });

        // 1. StringArt prefix search
        assert_eq!(ir.nodes_with_prefix("api_"), vec![IrNodeId(0), IrNodeId(1)]);

        // 2. CsrGraph + BitVector reachability
        let csr = ir.csr_graph(true);
        assert!(csr.has_edge(0, 1));
        assert!(csr.has_edge(1, 2));
        assert!(!csr.has_edge(0, 3));
        let reach = ir.reachability_bitvector(IrNodeId(0));
        assert!(reach.get(0) && reach.get(1) && reach.get(2));
        assert!(!reach.get(3));
        assert_eq!(reach.count_ones(), 3);

        // 3. QuotientFilter duplicate edge count
        assert_eq!(ir.duplicate_edge_count(), 1);

        // 4. Leapfrog join, anti-join & union on clusters/neighbors
        assert_eq!(ir.shared_cluster_members(&[0, 1]), vec![IrNodeId(1)]);
        assert_eq!(ir.unclustered_nodes(), vec![IrNodeId(3)]);
        assert_eq!(ir.succinct_edge_count(true), 3);
        assert_eq!(
            ir.union_outgoing_neighbors_leapfrog(&[IrNodeId(0), IrNodeId(1)]),
            vec![IrNodeId(1), IrNodeId(2)]
        );

        // 5. ConstraintSet conflict detection & alignment_constraints
        ir.constraints.push(super::IrConstraint::Pin {
            node_id: "api_gateway".to_string(),
            x: 10.0,
            y: 20.0,
            span: Span::default(),
        });
        ir.constraints.push(super::IrConstraint::Pin {
            node_id: "api_gateway".to_string(),
            x: 50.0,
            y: 60.0,
            span: Span::default(),
        });
        ir.constraints.push(super::IrConstraint::SameRank {
            node_ids: vec!["api_gateway".to_string(), "auth_service".to_string()],
            span: Span::default(),
        });
        let cset = ir.constraint_set();
        assert_eq!(cset.len(), 3);
        assert!(cset.has_conflicts());
        assert_eq!(ir.alignment_constraints().len(), 1);
    }
}
