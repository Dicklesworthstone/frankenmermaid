//! Bounded, renderer-independent Mermaid display-list emitter.
//!
//! This module exposes a stable, versioned, serializable display-list boundary
//! for downstream terminal (`ftui-extras`) and document (`franken_markdown`)
//! clients without requiring terminal ownership, host environment discovery,
//! or linking any target-specific renderer.
//!
//! # Contract
//! - **Coordinates & units**: explicit [`CoordinateSystem`] (logical pixels,
//!   top-left origin, +X right, +Y down) with finite non-negative bounds.
//! - **Paint & text order**: flat, strictly ordered [`DisplayListItem`] stream
//!   (`order == 0, 1, 2, ...`) with balanced `PushGroup`/`PopGroup` and
//!   `PushClip`/`PopClip` scopes.
//! - **Clipping**: explicit [`DisplayClip`] pushed and popped in paint order,
//!   starting with the diagram root clip rect.
//! - **Text metrics**: caller-pinned [`TextMetricsInput`] drives both layout
//!   sizing and per-text-run measured bounds, and is recorded verbatim in the
//!   emitted [`DisplayList`].
//! - **Caller-owned presentation**: every primitive carries its semantic
//!   [`DisplaySource`] and [`DisplayRole`]; resolved paints can be retained as
//!   authored hints or stripped (`include_resolved_paints = false`).
//! - **Atomic failure under budgets & malformed input**: validation, layout
//!   geometry invariants, and all output budgets are enforced before returning
//!   `Ok(DisplayList)`. Over-budget or malformed inputs return
//!   `Err(DisplayListError)` with deterministic diagnostics and never publish
//!   a partial display list.

use std::fmt;

use fm_core::{
    DiagnosticSeverity, DiagramType, FontMetrics, FontMetricsConfig, FontPreset, IrEndpoint,
    MermaidDiagramIr, Span,
};
use serde::{Deserialize, Serialize};

use crate::{
    CycleStrategy, DiagramLayout, EdgeRouting, FillStyle, LayoutAlgorithm, LayoutConfig,
    LayoutGuardrails, LayoutSpacing, LineCap, LineJoin, MarkerKind, PathCmd, RenderClip,
    RenderFont, RenderGroup, RenderItem, RenderPath, RenderRect, RenderScene, RenderSource,
    RenderText, RenderTransform, StrokeStyle, TextAlign, TextBaseline,
    build_render_scene_with_metrics, layout_diagram_traced_with_config_and_guardrails,
};

/// Current schema version of [`DisplayList`].
pub const DISPLAY_LIST_SCHEMA_VERSION: u32 = 1;

/// Physical or logical measurement unit for display-list coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinateUnit {
    /// Device-independent logical CSS/layout pixels (`1.0` == `1px`).
    #[default]
    LogicalPx,
}

/// Origin corner of the display-list coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordinateOrigin {
    #[default]
    TopLeft,
}

/// Positive axis orientation in the display-list coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxisDirection {
    PositiveRight,
    PositiveDown,
}

/// Complete coordinate-system specification attached to every [`DisplayList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinateSystem {
    pub unit: CoordinateUnit,
    pub origin: CoordinateOrigin,
    pub x_axis: AxisDirection,
    pub y_axis: AxisDirection,
}

impl Default for CoordinateSystem {
    fn default() -> Self {
        Self::logical_px_top_left()
    }
}

impl CoordinateSystem {
    /// Canonical logical-pixel coordinate system: origin top-left, +X right, +Y down.
    #[must_use]
    pub const fn logical_px_top_left() -> Self {
        Self {
            unit: CoordinateUnit::LogicalPx,
            origin: CoordinateOrigin::TopLeft,
            x_axis: AxisDirection::PositiveRight,
            y_axis: AxisDirection::PositiveDown,
        }
    }
}

/// Caller-pinned text measurement parameters driving both layout and display-list text spans.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextMetricsInput {
    pub preset: FontPreset,
    pub font_size: f32,
    pub line_height: f32,
    #[serde(default)]
    pub fallback_chain: Vec<FontPreset>,
}

impl Default for TextMetricsInput {
    fn default() -> Self {
        Self::from(FontMetricsConfig::default())
    }
}

impl From<FontMetricsConfig> for TextMetricsInput {
    fn from(config: FontMetricsConfig) -> Self {
        Self {
            preset: config.preset,
            font_size: normalize_f32(config.font_size),
            line_height: normalize_f32(config.line_height),
            fallback_chain: config.fallback_chain,
        }
    }
}

impl TextMetricsInput {
    /// Construct monospace text metrics with explicit font size and line height.
    #[must_use]
    pub fn monospace(font_size: f32, line_height: f32) -> Self {
        Self {
            preset: FontPreset::Monospace,
            font_size: normalize_f32(font_size),
            line_height: normalize_f32(line_height),
            fallback_chain: Vec::new(),
        }
    }

    /// Convert to [`FontMetricsConfig`].
    #[must_use]
    pub fn to_font_metrics_config(&self) -> FontMetricsConfig {
        FontMetricsConfig {
            preset: self.preset,
            font_size: self.font_size,
            line_height: self.line_height,
            fallback_chain: self.fallback_chain.clone(),
            trace_fallbacks: false,
        }
    }

    /// Construct deterministic [`FontMetrics`] from this input.
    #[must_use]
    pub fn to_font_metrics(&self) -> FontMetrics {
        FontMetrics::new(self.to_font_metrics_config())
    }

    fn validate(&self) -> Result<(), String> {
        if !self.font_size.is_finite() || self.font_size <= 0.0 || self.font_size > 512.0 {
            return Err(format!(
                "text_metrics.font_size must be finite and in (0, 512], got {}",
                self.font_size
            ));
        }
        if !self.line_height.is_finite() || self.line_height <= 0.0 || self.line_height > 16.0 {
            return Err(format!(
                "text_metrics.line_height must be finite and in (0, 16], got {}",
                self.line_height
            ));
        }
        Ok(())
    }
}

/// Hard resource and output-item budgets enforced atomically during display-list emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayListBudget {
    /// Maximum accepted IR / layout nodes.
    pub max_nodes: usize,
    /// Maximum accepted IR / layout edges.
    pub max_edges: usize,
    /// Maximum accepted IR / layout clusters.
    pub max_clusters: usize,
    /// Maximum emitted [`DisplayListItem`] entries (including group/clip push & pop).
    pub max_commands: usize,
    /// Maximum total [`DisplayPathCmd`] verbs across all emitted `DrawPath` commands.
    pub max_path_commands: usize,
    /// Maximum total UTF-8 text bytes across all emitted `DrawText` commands.
    pub max_text_bytes: usize,
    /// Maximum active group/clip nesting depth.
    pub max_nesting_depth: usize,
    /// Maximum deterministic diagnostics carried in the output.
    pub max_diagnostics: usize,
}

impl Default for DisplayListBudget {
    fn default() -> Self {
        Self {
            max_nodes: 10_000,
            max_edges: 50_000,
            max_clusters: 2_000,
            max_commands: 100_000,
            max_path_commands: 500_000,
            max_text_bytes: 1_048_576,
            max_nesting_depth: 64,
            max_diagnostics: 1_024,
        }
    }
}

/// Resource category that triggered [`DisplayListError::BudgetExceeded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetResource {
    Nodes,
    Edges,
    Clusters,
    Commands,
    PathCommands,
    TextBytes,
    NestingDepth,
    Diagnostics,
}

impl BudgetResource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nodes => "nodes",
            Self::Edges => "edges",
            Self::Clusters => "clusters",
            Self::Commands => "commands",
            Self::PathCommands => "path_commands",
            Self::TextBytes => "text_bytes",
            Self::NestingDepth => "nesting_depth",
            Self::Diagnostics => "diagnostics",
        }
    }
}

/// Caller configuration for bounded display-list emission.
///
/// Every parameter is caller-supplied; emission never reads environment variables,
/// clocks, filesystem state, or terminal capabilities.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayListConfig {
    pub layout_algorithm: LayoutAlgorithm,
    pub cycle_strategy: CycleStrategy,
    pub edge_routing: EdgeRouting,
    pub spacing: LayoutSpacing,
    pub text_metrics: TextMetricsInput,
    pub budget: DisplayListBudget,
    /// When `true` (default), authored/resolved fill & stroke paint hints are included.
    /// When `false`, primitives omit paints so presentation-only callers can apply their own palette.
    pub include_resolved_paints: bool,
    /// Reject IR containing parser or init errors instead of emitting a partial/recovered list.
    pub reject_parse_errors: bool,
    /// Reject diagrams with no renderable nodes, edges, clusters, or specialized chart payload.
    pub reject_empty_diagram: bool,
}

impl Default for DisplayListConfig {
    fn default() -> Self {
        Self {
            layout_algorithm: LayoutAlgorithm::Auto,
            cycle_strategy: CycleStrategy::default(),
            edge_routing: EdgeRouting::default(),
            spacing: LayoutSpacing::default(),
            text_metrics: TextMetricsInput::default(),
            budget: DisplayListBudget::default(),
            include_resolved_paints: true,
            reject_parse_errors: true,
            reject_empty_diagram: true,
        }
    }
}

impl DisplayListConfig {
    fn validate(&self) -> Result<(), String> {
        self.text_metrics.validate()?;
        for (name, val) in [
            ("node_spacing", self.spacing.node_spacing),
            ("rank_spacing", self.spacing.rank_spacing),
            ("cluster_padding", self.spacing.cluster_padding),
            (
                "sequence_participant_gap_extra",
                self.spacing.sequence_participant_gap_extra,
            ),
            (
                "sequence_min_message_gap",
                self.spacing.sequence_min_message_gap,
            ),
            (
                "sequence_self_loop_width",
                self.spacing.sequence_self_loop_width,
            ),
            (
                "sequence_activation_width",
                self.spacing.sequence_activation_width,
            ),
            ("chart_legend_padding", self.spacing.chart_legend_padding),
            (
                "chart_legend_min_width",
                self.spacing.chart_legend_min_width,
            ),
            (
                "chart_legend_max_width",
                self.spacing.chart_legend_max_width,
            ),
            ("chart_title_height", self.spacing.chart_title_height),
        ] {
            if !val.is_finite() || val < 0.0 {
                return Err(format!(
                    "spacing.{name} must be finite and non-negative, got {val}"
                ));
            }
        }
        Ok(())
    }
}

/// Axis-aligned rectangle in display-list coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplayRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl DisplayRect {
    fn from_render_rect(rect: RenderRect) -> Result<Self, String> {
        check_finite("rect.x", rect.x)?;
        check_finite("rect.y", rect.y)?;
        check_finite("rect.width", rect.width)?;
        check_finite("rect.height", rect.height)?;
        if rect.width < 0.0 || rect.height < 0.0 {
            return Err(format!(
                "negative rect extent: width={}, height={}",
                rect.width, rect.height
            ));
        }
        Ok(Self {
            x: normalize_f32(rect.x),
            y: normalize_f32(rect.y),
            width: normalize_f32(rect.width),
            height: normalize_f32(rect.height),
        })
    }
}

/// 2D affine matrix transform `[a, b, c, d, e, f]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DisplayTransform {
    pub a: f32,
    pub b: f32,
    pub c: f32,
    pub d: f32,
    pub e: f32,
    pub f: f32,
}

impl DisplayTransform {
    fn from_render_transform(transform: RenderTransform) -> Result<Self, String> {
        let RenderTransform::Matrix { a, b, c, d, e, f } = transform;
        for (label, value) in [
            ("transform.a", a),
            ("transform.b", b),
            ("transform.c", c),
            ("transform.d", d),
            ("transform.e", e),
            ("transform.f", f),
        ] {
            check_finite(label, value)?;
        }
        Ok(Self {
            a: normalize_f32(a),
            b: normalize_f32(b),
            c: normalize_f32(c),
            d: normalize_f32(d),
            e: normalize_f32(e),
            f: normalize_f32(f),
        })
    }
}

/// Vector path verb in display-list coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DisplayPathCmd {
    MoveTo {
        x: f32,
        y: f32,
    },
    LineTo {
        x: f32,
        y: f32,
    },
    CubicTo {
        c1x: f32,
        c1y: f32,
        c2x: f32,
        c2y: f32,
        x: f32,
        y: f32,
    },
    QuadTo {
        cx: f32,
        cy: f32,
        x: f32,
        y: f32,
    },
    Close,
}

impl DisplayPathCmd {
    fn from_path_cmd(cmd: PathCmd) -> Result<Self, String> {
        match cmd {
            PathCmd::MoveTo { x, y } => {
                check_finite("move_to.x", x)?;
                check_finite("move_to.y", y)?;
                Ok(Self::MoveTo {
                    x: normalize_f32(x),
                    y: normalize_f32(y),
                })
            }
            PathCmd::LineTo { x, y } => {
                check_finite("line_to.x", x)?;
                check_finite("line_to.y", y)?;
                Ok(Self::LineTo {
                    x: normalize_f32(x),
                    y: normalize_f32(y),
                })
            }
            PathCmd::CubicTo {
                c1x,
                c1y,
                c2x,
                c2y,
                x,
                y,
            } => {
                for (label, value) in [
                    ("cubic_to.c1x", c1x),
                    ("cubic_to.c1y", c1y),
                    ("cubic_to.c2x", c2x),
                    ("cubic_to.c2y", c2y),
                    ("cubic_to.x", x),
                    ("cubic_to.y", y),
                ] {
                    check_finite(label, value)?;
                }
                Ok(Self::CubicTo {
                    c1x: normalize_f32(c1x),
                    c1y: normalize_f32(c1y),
                    c2x: normalize_f32(c2x),
                    c2y: normalize_f32(c2y),
                    x: normalize_f32(x),
                    y: normalize_f32(y),
                })
            }
            PathCmd::QuadTo { cx, cy, x, y } => {
                for (label, value) in [
                    ("quad_to.cx", cx),
                    ("quad_to.cy", cy),
                    ("quad_to.x", x),
                    ("quad_to.y", y),
                ] {
                    check_finite(label, value)?;
                }
                Ok(Self::QuadTo {
                    cx: normalize_f32(cx),
                    cy: normalize_f32(cy),
                    x: normalize_f32(x),
                    y: normalize_f32(y),
                })
            }
            PathCmd::Close => Ok(Self::Close),
        }
    }
}

/// Clipping region applied to subsequent commands until the matching `PopClip`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DisplayClip {
    Rect { rect: DisplayRect },
    Path { commands: Vec<DisplayPathCmd> },
}

/// Semantic origin of a display-list primitive or diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DisplaySource {
    #[default]
    Diagram,
    Node {
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        classes: Vec<String>,
    },
    Edge {
        index: usize,
    },
    Cluster {
        index: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        classes: Vec<String>,
    },
}

impl DisplaySource {
    fn from_render_source(source: RenderSource, ir: &MermaidDiagramIr) -> Self {
        match source {
            RenderSource::Diagram => Self::Diagram,
            RenderSource::Node(index) => {
                let (id, classes) = ir.nodes.get(index).map_or((None, Vec::new()), |node| {
                    (Some(node.id.clone()), node.classes.clone())
                });
                Self::Node { index, id, classes }
            }
            RenderSource::Edge(index) => Self::Edge { index },
            RenderSource::Cluster(index) => {
                let classes = ir
                    .clusters
                    .get(index)
                    .map_or_else(Vec::new, |cluster| cluster.classes.clone());
                Self::Cluster { index, classes }
            }
        }
    }
}

/// Semantic paint role so presentation-owning callers can style primitives cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayRole {
    Root,
    Band,
    Cluster,
    Edge,
    Node,
    Label,
    Annotation,
    Decoration,
}

/// Fill paint hint for a path or text primitive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayFill {
    pub color: String,
    pub opacity: f32,
}

impl DisplayFill {
    fn from_fill_style(fill: &FillStyle) -> Result<Self, String> {
        let FillStyle::Solid { color, opacity } = fill;
        check_finite("fill.opacity", *opacity)?;
        Ok(Self {
            color: color.clone(),
            opacity: normalize_f32(opacity.clamp(0.0, 1.0)),
        })
    }
}

/// Stroke cap style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayLineCap {
    #[default]
    Butt,
    Round,
    Square,
}

impl From<LineCap> for DisplayLineCap {
    fn from(cap: LineCap) -> Self {
        match cap {
            LineCap::Butt => Self::Butt,
            LineCap::Round => Self::Round,
            LineCap::Square => Self::Square,
        }
    }
}

/// Stroke join style.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayLineJoin {
    #[default]
    Miter,
    Round,
    Bevel,
}

impl From<LineJoin> for DisplayLineJoin {
    fn from(join: LineJoin) -> Self {
        match join {
            LineJoin::Miter => Self::Miter,
            LineJoin::Round => Self::Round,
            LineJoin::Bevel => Self::Bevel,
        }
    }
}

/// Stroke paint hint for a path primitive.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayStroke {
    pub color: String,
    pub width: f32,
    pub opacity: f32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dash_array: Vec<f32>,
    pub line_cap: DisplayLineCap,
    pub line_join: DisplayLineJoin,
}

impl DisplayStroke {
    fn from_stroke_style(stroke: &StrokeStyle) -> Result<Self, String> {
        check_finite("stroke.width", stroke.width)?;
        check_finite("stroke.opacity", stroke.opacity)?;
        if stroke.width < 0.0 {
            return Err(format!("negative stroke width: {}", stroke.width));
        }
        let mut dash_array = Vec::with_capacity(stroke.dash_array.len());
        for &dash in &stroke.dash_array {
            check_finite("stroke.dash_array", dash)?;
            if dash < 0.0 {
                return Err(format!("negative dash length: {dash}"));
            }
            dash_array.push(normalize_f32(dash));
        }
        Ok(Self {
            color: stroke.color.clone(),
            width: normalize_f32(stroke.width),
            opacity: normalize_f32(stroke.opacity.clamp(0.0, 1.0)),
            dash_array,
            line_cap: stroke.line_cap.into(),
            line_join: stroke.line_join.into(),
        })
    }
}

/// Endpoint marker kind on a `DrawPath` primitive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMarkerKind {
    #[default]
    None,
    Arrow,
    HalfArrowTop,
    HalfArrowBottom,
    StickArrowTop,
    StickArrowBottom,
    ThickArrow,
    DottedArrow,
    Circle,
    Cross,
    Diamond,
    DiamondOpen,
    TriangleOpen,
    TriangleOpenStart,
    Lollipop,
    LollipopStart,
    Open,
    ErOnlyOneStart,
    ErOnlyOneEnd,
    ErZeroOrOneStart,
    ErZeroOrOneEnd,
    ErOneOrMoreStart,
    ErOneOrMoreEnd,
    ErZeroOrMoreStart,
    ErZeroOrMoreEnd,
}

impl From<MarkerKind> for DisplayMarkerKind {
    fn from(kind: MarkerKind) -> Self {
        match kind {
            MarkerKind::None => Self::None,
            MarkerKind::Arrow => Self::Arrow,
            MarkerKind::HalfArrowTop => Self::HalfArrowTop,
            MarkerKind::HalfArrowBottom => Self::HalfArrowBottom,
            MarkerKind::StickArrowTop => Self::StickArrowTop,
            MarkerKind::StickArrowBottom => Self::StickArrowBottom,
            MarkerKind::ThickArrow => Self::ThickArrow,
            MarkerKind::DottedArrow => Self::DottedArrow,
            MarkerKind::Circle => Self::Circle,
            MarkerKind::Cross => Self::Cross,
            MarkerKind::Diamond => Self::Diamond,
            MarkerKind::DiamondOpen => Self::DiamondOpen,
            MarkerKind::TriangleOpen => Self::TriangleOpen,
            MarkerKind::TriangleOpenStart => Self::TriangleOpenStart,
            MarkerKind::Lollipop => Self::Lollipop,
            MarkerKind::LollipopStart => Self::LollipopStart,
            MarkerKind::Open => Self::Open,
            MarkerKind::ErOnlyOneStart => Self::ErOnlyOneStart,
            MarkerKind::ErOnlyOneEnd => Self::ErOnlyOneEnd,
            MarkerKind::ErZeroOrOneStart => Self::ErZeroOrOneStart,
            MarkerKind::ErZeroOrOneEnd => Self::ErZeroOrOneEnd,
            MarkerKind::ErOneOrMoreStart => Self::ErOneOrMoreStart,
            MarkerKind::ErOneOrMoreEnd => Self::ErOneOrMoreEnd,
            MarkerKind::ErZeroOrMoreStart => Self::ErZeroOrMoreStart,
            MarkerKind::ErZeroOrMoreEnd => Self::ErZeroOrMoreEnd,
        }
    }
}

/// Horizontal text alignment anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayTextAlign {
    #[default]
    Start,
    Middle,
    End,
}

impl From<TextAlign> for DisplayTextAlign {
    fn from(align: TextAlign) -> Self {
        match align {
            TextAlign::Start => Self::Start,
            TextAlign::Middle => Self::Middle,
            TextAlign::End => Self::End,
        }
    }
}

/// Vertical text baseline anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayTextBaseline {
    Top,
    #[default]
    Middle,
    Bottom,
    Alphabetic,
}

impl From<TextBaseline> for DisplayTextBaseline {
    fn from(baseline: TextBaseline) -> Self {
        match baseline {
            TextBaseline::Top => Self::Top,
            TextBaseline::Middle => Self::Middle,
            TextBaseline::Bottom => Self::Bottom,
            TextBaseline::Alphabetic => Self::Alphabetic,
        }
    }
}

/// Validated font face hints carried by `DrawText`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DisplayFont {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

impl From<&RenderFont> for DisplayFont {
    fn from(font: &RenderFont) -> Self {
        Self {
            family: font.family().map(str::to_owned),
            weight: font.weight().map(str::to_owned),
            style: font.style().map(str::to_owned),
        }
    }
}

/// A single bounded command in the display-list stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DisplayCommand {
    PushGroup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        source: DisplaySource,
        role: DisplayRole,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transform: Option<DisplayTransform>,
        paints_resolved: bool,
    },
    PopGroup,
    PushClip {
        clip: DisplayClip,
    },
    PopClip,
    DrawPath {
        source: DisplaySource,
        role: DisplayRole,
        commands: Vec<DisplayPathCmd>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fill: Option<DisplayFill>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stroke: Option<DisplayStroke>,
        marker_start: DisplayMarkerKind,
        marker_end: DisplayMarkerKind,
    },
    DrawText {
        source: DisplaySource,
        role: DisplayRole,
        text: String,
        x: f32,
        y: f32,
        font_size: f32,
        font: DisplayFont,
        align: DisplayTextAlign,
        baseline: DisplayTextBaseline,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fill: Option<DisplayFill>,
        measured_width: f32,
        measured_height: f32,
        bounds: DisplayRect,
    },
}

/// An ordered display-list entry (`order` strictly increases `0, 1, 2, ...`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayListItem {
    pub order: u32,
    pub command: DisplayCommand,
}

/// Severity of a deterministic display-list diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayDiagnosticSeverity {
    Info,
    Warning,
    Error,
}

/// Machine-readable diagnostic classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayDiagnosticCode {
    ParseError,
    ParseWarning,
    EmptyDiagram,
    DanglingReference,
    InvalidConfig,
    InvalidGeometry,
    BudgetExceeded,
}

/// Deterministic structured diagnostic produced during display-list validation or emission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayListDiagnostic {
    pub code: DisplayDiagnosticCode,
    pub severity: DisplayDiagnosticSeverity,
    pub message: String,
    pub source: DisplaySource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<Span>,
}

/// Summary counters for an emitted [`DisplayList`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DisplayListStats {
    pub command_count: usize,
    pub path_count: usize,
    pub text_count: usize,
    pub group_count: usize,
    pub clip_count: usize,
    pub path_command_count: usize,
    pub text_bytes: usize,
    pub max_nesting_depth: usize,
    pub node_count: usize,
    pub edge_count: usize,
    pub cluster_count: usize,
}

/// Bounded, renderer-independent Mermaid display list ready for terminal or document clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayList {
    pub schema_version: u32,
    pub diagram_type: DiagramType,
    pub coordinate_system: CoordinateSystem,
    pub bounds: DisplayRect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    pub text_metrics: TextMetricsInput,
    pub budget: DisplayListBudget,
    pub stats: DisplayListStats,
    pub items: Vec<DisplayListItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<DisplayListDiagnostic>,
}

impl DisplayList {
    /// Serialize this display list into deterministic compact JSON.
    pub fn canonical_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Compute a deterministic 64-bit FNV-1a hex digest over [`Self::canonical_json`].
    #[must_use]
    pub fn digest_fnv1a64(&self) -> String {
        let json = self.canonical_json().unwrap_or_default();
        fm_core::fnv1a_hex(json.as_bytes())
    }

    /// Return all `DrawText` items in strict paint/text order.
    pub fn text_items(&self) -> impl Iterator<Item = &DisplayListItem> {
        self.items
            .iter()
            .filter(|item| matches!(item.command, DisplayCommand::DrawText { .. }))
    }

    /// Return all `DrawPath` items in strict paint order.
    pub fn path_items(&self) -> impl Iterator<Item = &DisplayListItem> {
        self.items
            .iter()
            .filter(|item| matches!(item.command, DisplayCommand::DrawPath { .. }))
    }
}

/// Fail-closed atomic rejection from display-list emission.
///
/// Whenever emission fails, no partial [`DisplayList`] is returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum DisplayListError {
    MalformedInput {
        reason: String,
        diagnostics: Vec<DisplayListDiagnostic>,
    },
    InvalidConfig {
        reason: String,
        diagnostics: Vec<DisplayListDiagnostic>,
    },
    InvalidGeometry {
        reason: String,
        diagnostics: Vec<DisplayListDiagnostic>,
    },
    BudgetExceeded {
        resource: BudgetResource,
        limit: usize,
        observed: usize,
        diagnostics: Vec<DisplayListDiagnostic>,
    },
}

impl DisplayListError {
    /// Access deterministic diagnostics associated with this failure.
    #[must_use]
    pub fn diagnostics(&self) -> &[DisplayListDiagnostic] {
        match self {
            Self::MalformedInput { diagnostics, .. }
            | Self::InvalidConfig { diagnostics, .. }
            | Self::InvalidGeometry { diagnostics, .. }
            | Self::BudgetExceeded { diagnostics, .. } => diagnostics,
        }
    }
}

impl fmt::Display for DisplayListError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedInput { reason, .. } => write!(f, "malformed diagram input: {reason}"),
            Self::InvalidConfig { reason, .. } => {
                write!(f, "invalid display-list config: {reason}")
            }
            Self::InvalidGeometry { reason, .. } => {
                write!(f, "invalid layout geometry: {reason}")
            }
            Self::BudgetExceeded {
                resource,
                limit,
                observed,
                ..
            } => write!(
                f,
                "display-list budget exceeded for {}: observed {} > limit {}",
                resource.as_str(),
                observed,
                limit
            ),
        }
    }
}

impl std::error::Error for DisplayListError {}

/// Emit a bounded, renderer-independent [`DisplayList`] by running canonical layout
/// with the caller's pinned [`TextMetricsInput`] and budgets.
pub fn emit_display_list(
    ir: &MermaidDiagramIr,
    config: &DisplayListConfig,
) -> Result<DisplayList, DisplayListError> {
    validate_config_and_ir(ir, config)?;

    let metrics = config.text_metrics.to_font_metrics();
    let layout_config = LayoutConfig {
        cycle_strategy: config.cycle_strategy,
        spacing: config.spacing,
        edge_routing: config.edge_routing,
        font_metrics: Some(metrics),
        ..LayoutConfig::default()
    };
    let traced = layout_diagram_traced_with_config_and_guardrails(
        ir,
        config.layout_algorithm,
        layout_config,
        LayoutGuardrails::default(),
    );

    emit_display_list_from_layout(ir, traced.layout.as_ref(), config)
}

/// Emit a bounded, renderer-independent [`DisplayList`] from a pre-computed [`DiagramLayout`].
///
/// Enforces the exact same malformed-input, geometry-invariant, and resource-budget gates
/// atomically before publishing a [`DisplayList`].
pub fn emit_display_list_from_layout(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    config: &DisplayListConfig,
) -> Result<DisplayList, DisplayListError> {
    let diagnostics = validate_config_and_ir(ir, config)?;

    // Check layout-level counts against input budgets too (callers may pass custom layouts).
    if layout.nodes.len() > config.budget.max_nodes {
        return Err(budget_error(
            BudgetResource::Nodes,
            config.budget.max_nodes,
            layout.nodes.len(),
            diagnostics,
        ));
    }
    if layout.edges.len() > config.budget.max_edges {
        return Err(budget_error(
            BudgetResource::Edges,
            config.budget.max_edges,
            layout.edges.len(),
            diagnostics,
        ));
    }
    if layout.clusters.len() > config.budget.max_clusters {
        return Err(budget_error(
            BudgetResource::Clusters,
            config.budget.max_clusters,
            layout.clusters.len(),
            diagnostics,
        ));
    }

    // Fail closed on any non-finite coordinate or negative extent in the layout.
    if let Some(violation) = layout.first_geometry_violation() {
        let mut diagnostics = diagnostics;
        let reason = violation.to_string();
        diagnostics.push(DisplayListDiagnostic {
            code: DisplayDiagnosticCode::InvalidGeometry,
            severity: DisplayDiagnosticSeverity::Error,
            message: reason.clone(),
            source: DisplaySource::Diagram,
            span: None,
        });
        return Err(DisplayListError::InvalidGeometry {
            reason,
            diagnostics,
        });
    }

    let metrics = config.text_metrics.to_font_metrics();
    let scene = build_render_scene_with_metrics(ir, layout, &metrics);
    lower_scene_bounded(ir, layout, &scene, &metrics, config, diagnostics)
}

fn validate_config_and_ir(
    ir: &MermaidDiagramIr,
    config: &DisplayListConfig,
) -> Result<Vec<DisplayListDiagnostic>, DisplayListError> {
    if let Err(reason) = config.validate() {
        let diag = DisplayListDiagnostic {
            code: DisplayDiagnosticCode::InvalidConfig,
            severity: DisplayDiagnosticSeverity::Error,
            message: reason.clone(),
            source: DisplaySource::Diagram,
            span: None,
        };
        return Err(DisplayListError::InvalidConfig {
            reason,
            diagnostics: vec![diag],
        });
    }

    let mut error_diagnostics = Vec::new();
    let mut non_fatal_diagnostics = Vec::new();

    if config.reject_parse_errors {
        for err in &ir.meta.init.errors {
            error_diagnostics.push(DisplayListDiagnostic {
                code: DisplayDiagnosticCode::ParseError,
                severity: DisplayDiagnosticSeverity::Error,
                message: err.to_string(),
                source: DisplaySource::Diagram,
                span: Some(err.span()).filter(|span| !span.is_unknown()),
            });
        }
        for diag in &ir.diagnostics {
            if diag.is_error() {
                error_diagnostics.push(DisplayListDiagnostic {
                    code: DisplayDiagnosticCode::ParseError,
                    severity: DisplayDiagnosticSeverity::Error,
                    message: diag.message.clone(),
                    source: DisplaySource::Diagram,
                    span: diag.span.filter(|span| !span.is_unknown()),
                });
            }
        }
    }

    // Collect non-fatal parse diagnostics deterministically (excluding terminal-only notes,
    // because the display list is renderer-independent).
    for diag in &ir.diagnostics {
        if diag.is_error() || diag.rule_id.as_deref() == Some("style-directive-not-applied") {
            continue;
        }
        let severity = match diag.severity {
            DiagnosticSeverity::Error => DisplayDiagnosticSeverity::Error,
            DiagnosticSeverity::Warning => DisplayDiagnosticSeverity::Warning,
            DiagnosticSeverity::Info | DiagnosticSeverity::Hint => DisplayDiagnosticSeverity::Info,
        };
        non_fatal_diagnostics.push(DisplayListDiagnostic {
            code: DisplayDiagnosticCode::ParseWarning,
            severity,
            message: diag.message.clone(),
            source: DisplaySource::Diagram,
            span: diag.span.filter(|span| !span.is_unknown()),
        });
    }

    // Validate structural integrity of edges and cluster member references.
    for (edge_index, edge) in ir.edges.iter().enumerate() {
        for (slot, endpoint) in [("from", edge.from), ("to", edge.to)] {
            if !endpoint_is_valid(endpoint, ir) {
                error_diagnostics.push(DisplayListDiagnostic {
                    code: DisplayDiagnosticCode::DanglingReference,
                    severity: DisplayDiagnosticSeverity::Error,
                    message: format!(
                        "edge[{edge_index}] has invalid or unresolved `{slot}` endpoint"
                    ),
                    source: DisplaySource::Edge { index: edge_index },
                    span: (!edge.span.is_unknown()).then_some(edge.span),
                });
            }
        }
    }

    for (cluster_index, cluster) in ir.clusters.iter().enumerate() {
        for member in &cluster.members {
            if member.0 >= ir.nodes.len() {
                error_diagnostics.push(DisplayListDiagnostic {
                    code: DisplayDiagnosticCode::DanglingReference,
                    severity: DisplayDiagnosticSeverity::Error,
                    message: format!(
                        "cluster[{cluster_index}] references out-of-bounds node index {}",
                        member.0
                    ),
                    source: DisplaySource::Cluster {
                        index: cluster_index,
                        classes: cluster.classes.clone(),
                    },
                    span: (!cluster.span.is_unknown()).then_some(cluster.span),
                });
            }
        }
    }

    if !error_diagnostics.is_empty() {
        let reason = error_diagnostics
            .first()
            .map_or_else(|| String::from("malformed IR"), |d| d.message.clone());
        return Err(DisplayListError::MalformedInput {
            reason,
            diagnostics: error_diagnostics,
        });
    }

    if config.reject_empty_diagram && !has_renderable_content(ir) {
        let reason = String::from("diagram contains no renderable nodes, edges, or chart data");
        return Err(DisplayListError::MalformedInput {
            reason: reason.clone(),
            diagnostics: vec![DisplayListDiagnostic {
                code: DisplayDiagnosticCode::EmptyDiagram,
                severity: DisplayDiagnosticSeverity::Error,
                message: reason,
                source: DisplaySource::Diagram,
                span: None,
            }],
        });
    }

    // Enforce input-stage budgets BEFORE running layout.
    if ir.nodes.len() > config.budget.max_nodes {
        return Err(budget_error(
            BudgetResource::Nodes,
            config.budget.max_nodes,
            ir.nodes.len(),
            non_fatal_diagnostics,
        ));
    }
    if ir.edges.len() > config.budget.max_edges {
        return Err(budget_error(
            BudgetResource::Edges,
            config.budget.max_edges,
            ir.edges.len(),
            non_fatal_diagnostics,
        ));
    }
    if ir.clusters.len() > config.budget.max_clusters {
        return Err(budget_error(
            BudgetResource::Clusters,
            config.budget.max_clusters,
            ir.clusters.len(),
            non_fatal_diagnostics,
        ));
    }
    if non_fatal_diagnostics.len() > config.budget.max_diagnostics {
        return Err(budget_error(
            BudgetResource::Diagnostics,
            config.budget.max_diagnostics,
            non_fatal_diagnostics.len(),
            Vec::new(),
        ));
    }

    Ok(non_fatal_diagnostics)
}

fn endpoint_is_valid(endpoint: IrEndpoint, ir: &MermaidDiagramIr) -> bool {
    match endpoint {
        IrEndpoint::Unresolved => false,
        IrEndpoint::Node(node_id) => node_id.0 < ir.nodes.len(),
        IrEndpoint::Port(port_id) => ir
            .ports
            .get(port_id.0)
            .is_some_and(|port| port.node.0 < ir.nodes.len()),
    }
}

fn has_renderable_content(ir: &MermaidDiagramIr) -> bool {
    !ir.nodes.is_empty()
        || !ir.edges.is_empty()
        || !ir.clusters.is_empty()
        || ir.diagram_type == DiagramType::Info
        || ir.pie_meta.as_ref().is_some_and(|m| !m.slices.is_empty())
        || ir.gantt_meta.as_ref().is_some_and(|m| !m.tasks.is_empty())
        || ir
            .xy_chart_meta
            .as_ref()
            .is_some_and(|m| !m.series.is_empty())
        || ir
            .treemap_meta
            .as_ref()
            .is_some_and(|m| !m.nodes.is_empty())
        || ir
            .radar_meta
            .as_ref()
            .is_some_and(|m| !m.axes.is_empty() || !m.curves.is_empty())
        || ir.venn_meta.as_ref().is_some_and(|m| !m.sets.is_empty())
        || ir
            .wardley_meta
            .as_ref()
            .is_some_and(|m| !m.points.is_empty() || !m.marks.is_empty())
        || ir
            .event_model_meta
            .as_ref()
            .is_some_and(|m| !m.lanes.is_empty() || !m.frames.is_empty())
        || ir
            .quadrant_meta
            .as_ref()
            .is_some_and(|m| !m.points.is_empty())
        || ir
            .packet_meta
            .as_ref()
            .is_some_and(|m| !m.fields.is_empty())
        || ir
            .kanban_meta
            .as_ref()
            .is_some_and(|m| !m.columns.is_empty() || !m.cards.is_empty())
        || ir
            .git_graph_meta
            .as_ref()
            .is_some_and(|m| !m.branches.is_empty() || !m.commit_lanes.is_empty())
}

struct BoundedBuilder<'a> {
    ir: &'a MermaidDiagramIr,
    metrics: &'a FontMetrics,
    config: &'a DisplayListConfig,
    items: Vec<DisplayListItem>,
    stats: DisplayListStats,
    current_depth: usize,
    diagnostics: Vec<DisplayListDiagnostic>,
}

impl<'a> BoundedBuilder<'a> {
    fn push_command(&mut self, command: DisplayCommand) -> Result<(), DisplayListError> {
        let next_count = self.items.len().saturating_add(1);
        if next_count > self.config.budget.max_commands {
            return Err(budget_error(
                BudgetResource::Commands,
                self.config.budget.max_commands,
                next_count,
                std::mem::take(&mut self.diagnostics),
            ));
        }
        let order = u32::try_from(self.items.len()).map_err(|_| {
            budget_error(
                BudgetResource::Commands,
                usize::try_from(u32::MAX).unwrap_or(usize::MAX),
                next_count,
                std::mem::take(&mut self.diagnostics),
            )
        })?;
        self.items.push(DisplayListItem { order, command });
        self.stats.command_count = self.items.len();
        Ok(())
    }

    fn enter_scope(&mut self) -> Result<(), DisplayListError> {
        self.current_depth = self.current_depth.saturating_add(1);
        if self.current_depth > self.config.budget.max_nesting_depth {
            return Err(budget_error(
                BudgetResource::NestingDepth,
                self.config.budget.max_nesting_depth,
                self.current_depth,
                std::mem::take(&mut self.diagnostics),
            ));
        }
        self.stats.max_nesting_depth = self.stats.max_nesting_depth.max(self.current_depth);
        Ok(())
    }

    fn leave_scope(&mut self) {
        self.current_depth = self.current_depth.saturating_sub(1);
    }

    fn lower_group(
        &mut self,
        group: &RenderGroup,
        inherited_role: DisplayRole,
    ) -> Result<(), DisplayListError> {
        let role = role_for_group(group, inherited_role);
        let source = DisplaySource::from_render_source(group.source, self.ir);
        let transform = match group.transform {
            Some(t) => Some(
                DisplayTransform::from_render_transform(t)
                    .map_err(|reason| self.geometry_error(reason, source.clone()))?,
            ),
            None => None,
        };

        self.enter_scope()?;
        self.stats.group_count = self.stats.group_count.saturating_add(1);
        self.push_command(DisplayCommand::PushGroup {
            id: group.id.clone(),
            source: source.clone(),
            role,
            transform,
            paints_resolved: group.paints_resolved && self.config.include_resolved_paints,
        })?;

        let has_clip = if let Some(clip) = &group.clip {
            let converted = self.convert_clip(clip, &source)?;
            self.enter_scope()?;
            self.stats.clip_count = self.stats.clip_count.saturating_add(1);
            self.push_command(DisplayCommand::PushClip { clip: converted })?;
            true
        } else {
            false
        };

        for child in &group.children {
            match child {
                RenderItem::Group(child_group) => self.lower_group(child_group, role)?,
                RenderItem::Path(path) => self.lower_path(path, role)?,
                RenderItem::Text(text) => self.lower_text(text, role)?,
            }
        }

        if has_clip {
            self.push_command(DisplayCommand::PopClip)?;
            self.leave_scope();
        }
        self.push_command(DisplayCommand::PopGroup)?;
        self.leave_scope();
        Ok(())
    }

    fn convert_clip(
        &mut self,
        clip: &RenderClip,
        source: &DisplaySource,
    ) -> Result<DisplayClip, DisplayListError> {
        match clip {
            RenderClip::Rect(rect) => {
                let rect = DisplayRect::from_render_rect(*rect)
                    .map_err(|reason| self.geometry_error(reason, source.clone()))?;
                Ok(DisplayClip::Rect { rect })
            }
            RenderClip::Path(cmds) => {
                let next_total = self.stats.path_command_count.saturating_add(cmds.len());
                if next_total > self.config.budget.max_path_commands {
                    return Err(budget_error(
                        BudgetResource::PathCommands,
                        self.config.budget.max_path_commands,
                        next_total,
                        std::mem::take(&mut self.diagnostics),
                    ));
                }
                let mut converted = Vec::with_capacity(cmds.len());
                for &cmd in cmds {
                    converted.push(
                        DisplayPathCmd::from_path_cmd(cmd)
                            .map_err(|reason| self.geometry_error(reason, source.clone()))?,
                    );
                }
                self.stats.path_command_count = next_total;
                Ok(DisplayClip::Path {
                    commands: converted,
                })
            }
        }
    }

    fn lower_path(
        &mut self,
        path: &RenderPath,
        inherited_role: DisplayRole,
    ) -> Result<(), DisplayListError> {
        let source = DisplaySource::from_render_source(path.source, self.ir);
        let next_total = self
            .stats
            .path_command_count
            .saturating_add(path.commands.len());
        if next_total > self.config.budget.max_path_commands {
            return Err(budget_error(
                BudgetResource::PathCommands,
                self.config.budget.max_path_commands,
                next_total,
                std::mem::take(&mut self.diagnostics),
            ));
        }

        let mut commands = Vec::with_capacity(path.commands.len());
        for &cmd in &path.commands {
            commands.push(
                DisplayPathCmd::from_path_cmd(cmd)
                    .map_err(|reason| self.geometry_error(reason, source.clone()))?,
            );
        }
        self.stats.path_command_count = next_total;

        let fill = if self.config.include_resolved_paints {
            match &path.fill {
                Some(fill) => Some(
                    DisplayFill::from_fill_style(fill)
                        .map_err(|reason| self.geometry_error(reason, source.clone()))?,
                ),
                None => None,
            }
        } else {
            None
        };

        let stroke = if self.config.include_resolved_paints {
            match &path.stroke {
                Some(stroke) => Some(
                    DisplayStroke::from_stroke_style(stroke)
                        .map_err(|reason| self.geometry_error(reason, source.clone()))?,
                ),
                None => None,
            }
        } else {
            None
        };

        let role = role_for_path(path.source, inherited_role);
        self.stats.path_count = self.stats.path_count.saturating_add(1);
        self.push_command(DisplayCommand::DrawPath {
            source,
            role,
            commands,
            fill,
            stroke,
            marker_start: path.marker_start.into(),
            marker_end: path.marker_end.into(),
        })
    }

    fn lower_text(
        &mut self,
        text: &RenderText,
        inherited_role: DisplayRole,
    ) -> Result<(), DisplayListError> {
        let source = DisplaySource::from_render_source(text.source, self.ir);
        let next_bytes = self.stats.text_bytes.saturating_add(text.text.len());
        if next_bytes > self.config.budget.max_text_bytes {
            return Err(budget_error(
                BudgetResource::TextBytes,
                self.config.budget.max_text_bytes,
                next_bytes,
                std::mem::take(&mut self.diagnostics),
            ));
        }
        self.stats.text_bytes = next_bytes;

        check_finite("text.x", text.x)
            .map_err(|reason| self.geometry_error(reason, source.clone()))?;
        check_finite("text.y", text.y)
            .map_err(|reason| self.geometry_error(reason, source.clone()))?;
        check_finite("text.font_size", text.font_size)
            .map_err(|reason| self.geometry_error(reason, source.clone()))?;
        if text.font_size <= 0.0 {
            return Err(self.geometry_error(
                format!("non-positive text font_size: {}", text.font_size),
                source,
            ));
        }

        let fill = if self.config.include_resolved_paints {
            Some(
                DisplayFill::from_fill_style(&text.fill)
                    .map_err(|reason| self.geometry_error(reason, source.clone()))?,
            )
        } else {
            None
        };

        let row_metrics = FontMetrics::new(FontMetricsConfig {
            font_size: text.font_size,
            ..self.metrics.config().clone()
        });
        let measured_width = normalize_f32(
            text.text
                .lines()
                .map(|line| row_metrics.estimate_width(line))
                .fold(0.0_f32, f32::max)
                .max(0.0),
        );
        let line_count = text.text.lines().count().max(1) as f32;
        let line_height = (text.font_size * row_metrics.config().line_height).max(text.font_size);
        let measured_height = normalize_f32((line_count * line_height).max(0.0));

        let x = normalize_f32(text.x);
        let y = normalize_f32(text.y);
        let align = DisplayTextAlign::from(text.align);
        let baseline = DisplayTextBaseline::from(text.baseline);
        let left = match align {
            DisplayTextAlign::Start => x,
            DisplayTextAlign::Middle => x - measured_width * 0.5,
            DisplayTextAlign::End => x - measured_width,
        };
        let top = match baseline {
            DisplayTextBaseline::Top => y,
            DisplayTextBaseline::Middle => y - measured_height * 0.5,
            DisplayTextBaseline::Bottom => y - measured_height,
            DisplayTextBaseline::Alphabetic => y - text.font_size * 0.8,
        };
        let bounds = DisplayRect {
            x: normalize_f32(left),
            y: normalize_f32(top),
            width: measured_width,
            height: measured_height,
        };
        for (field, value) in [
            ("text.bounds.x", bounds.x),
            ("text.bounds.y", bounds.y),
            ("text.bounds.width", bounds.width),
            ("text.bounds.height", bounds.height),
        ] {
            check_finite(field, value)
                .map_err(|reason| self.geometry_error(reason, source.clone()))?;
        }

        let role = match inherited_role {
            DisplayRole::Annotation => DisplayRole::Annotation,
            _ => DisplayRole::Label,
        };
        self.stats.text_count = self.stats.text_count.saturating_add(1);
        self.push_command(DisplayCommand::DrawText {
            source,
            role,
            text: text.text.clone(),
            x,
            y,
            font_size: normalize_f32(text.font_size),
            font: DisplayFont::from(&text.font),
            align,
            baseline,
            fill,
            measured_width,
            measured_height,
            bounds,
        })
    }

    fn geometry_error(&mut self, reason: String, source: DisplaySource) -> DisplayListError {
        let mut diagnostics = std::mem::take(&mut self.diagnostics);
        diagnostics.push(DisplayListDiagnostic {
            code: DisplayDiagnosticCode::InvalidGeometry,
            severity: DisplayDiagnosticSeverity::Error,
            message: reason.clone(),
            source,
            span: None,
        });
        DisplayListError::InvalidGeometry {
            reason,
            diagnostics,
        }
    }
}

fn lower_scene_bounded(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    scene: &RenderScene,
    metrics: &FontMetrics,
    config: &DisplayListConfig,
    diagnostics: Vec<DisplayListDiagnostic>,
) -> Result<DisplayList, DisplayListError> {
    let bounds = DisplayRect::from_render_rect(scene.bounds).map_err(|reason| {
        let mut diags = diagnostics.clone();
        diags.push(DisplayListDiagnostic {
            code: DisplayDiagnosticCode::InvalidGeometry,
            severity: DisplayDiagnosticSeverity::Error,
            message: reason.clone(),
            source: DisplaySource::Diagram,
            span: None,
        });
        DisplayListError::InvalidGeometry {
            reason,
            diagnostics: diags,
        }
    })?;

    let mut builder = BoundedBuilder {
        ir,
        metrics,
        config,
        items: Vec::new(),
        stats: DisplayListStats {
            node_count: layout.nodes.len(),
            edge_count: layout.edges.len(),
            cluster_count: layout.clusters.len(),
            ..DisplayListStats::default()
        },
        current_depth: 0,
        diagnostics,
    };

    builder.lower_group(&scene.root, DisplayRole::Root)?;

    if builder.current_depth != 0 {
        return Err(builder.geometry_error(
            format!(
                "unbalanced display-list nesting depth after lowering: {}",
                builder.current_depth
            ),
            DisplaySource::Diagram,
        ));
    }

    Ok(DisplayList {
        schema_version: DISPLAY_LIST_SCHEMA_VERSION,
        diagram_type: ir.diagram_type,
        coordinate_system: CoordinateSystem::logical_px_top_left(),
        bounds,
        background: config
            .include_resolved_paints
            .then(|| scene.background.clone())
            .flatten(),
        text_metrics: config.text_metrics.clone(),
        budget: config.budget,
        stats: builder.stats,
        items: builder.items,
        diagnostics: builder.diagnostics,
    })
}

fn role_for_group(group: &RenderGroup, inherited: DisplayRole) -> DisplayRole {
    match group.id.as_deref() {
        Some("diagram-root") => DisplayRole::Root,
        Some("layout-bands" | "gantt-sections" | "gantt-axes") => DisplayRole::Band,
        Some("clusters") => DisplayRole::Cluster,
        Some("edges" | "gantt-dependencies" | "sequence-connections") => DisplayRole::Edge,
        Some("nodes" | "gantt-tasks" | "gantt-progress") => DisplayRole::Node,
        Some(
            "labels" | "gantt-labels" | "layout-band-labels" | "packet-bit-labels"
            | "journey-title" | "gantt-title" | "sequence-numbers",
        ) => DisplayRole::Label,
        Some("state-notes" | "sequence-notes" | "sequence-fragments") => DisplayRole::Annotation,
        _ => match group.source {
            RenderSource::Node(_) => DisplayRole::Node,
            RenderSource::Edge(_) => DisplayRole::Edge,
            RenderSource::Cluster(_) => DisplayRole::Cluster,
            RenderSource::Diagram => inherited,
        },
    }
}

fn role_for_path(source: RenderSource, inherited: DisplayRole) -> DisplayRole {
    match source {
        RenderSource::Node(_) => DisplayRole::Node,
        RenderSource::Edge(_) => DisplayRole::Edge,
        RenderSource::Cluster(_) => DisplayRole::Cluster,
        RenderSource::Diagram => match inherited {
            DisplayRole::Root => DisplayRole::Decoration,
            other => other,
        },
    }
}

fn budget_error(
    resource: BudgetResource,
    limit: usize,
    observed: usize,
    mut diagnostics: Vec<DisplayListDiagnostic>,
) -> DisplayListError {
    diagnostics.push(DisplayListDiagnostic {
        code: DisplayDiagnosticCode::BudgetExceeded,
        severity: DisplayDiagnosticSeverity::Error,
        message: format!(
            "display-list budget exceeded for {}: observed {observed} > limit {limit}",
            resource.as_str()
        ),
        source: DisplaySource::Diagram,
        span: None,
    });
    DisplayListError::BudgetExceeded {
        resource,
        limit,
        observed,
        diagnostics,
    }
}

fn check_finite(field: &str, value: f32) -> Result<(), String> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(format!("non-finite coordinate/scalar in {field}: {value}"))
    }
}

#[inline]
fn normalize_f32(value: f32) -> f32 {
    if value == 0.0 { 0.0 } else { value }
}
