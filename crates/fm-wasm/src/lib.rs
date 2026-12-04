#![forbid(unsafe_code)]

#[cfg(all(feature = "webgpu", any(target_arch = "wasm32", test)))]
mod browser_glyph_atlas;
#[cfg(any(target_arch = "wasm32", test))]
mod canvas_selection;

use std::sync::{LazyLock, RwLock};
// The browser Diagram transfers its layout into the retained CanvasSession by Arc.
#[cfg(target_arch = "wasm32")]
use std::sync::Arc;
// NOT `std::time::Instant`: wasm32-unknown-unknown std has no clock, so `Instant::now()`
// panics and `panic = "abort"` turns that into an `unreachable` trap — which is exactly what
// made every browser `renderSvg`/`Diagram::render` call fail with `RuntimeError: unreachable`
// while `parse`/`detectType` (untimed) kept working (GH#3). `web_time::Instant` is a drop-in
// re-export of `std::time::Instant` off-wasm and `performance.now()` in the browser.
use web_time::Instant;

#[cfg(any(not(target_arch = "wasm32"), test))]
use fm_core::MermaidGuardReport;
// Raw-layout CGA helpers remain test oracles; browser picking uses the draw viewport.
#[cfg(test)]
use fm_core::cga::{CgaLineSegment, CgaPoint, CgaRect};
#[cfg(any(not(target_arch = "wasm32"), test))]
use fm_core::mermaid_layout_guard_observability;
use fm_core::{
    Diagnostic, MermaidBudgetLedger, MermaidDiagramIr, MermaidLayoutDecisionExplanation,
    MermaidLinkMode, MermaidWasmPressureSignals,
};
#[cfg(any(not(target_arch = "wasm32"), test))]
use fm_core::{MermaidSourceMap, MermaidSourceMapKind, Span};
#[cfg(any(not(target_arch = "wasm32"), test))]
use fm_layout::build_layout_guard_report_with_pressure;
use fm_layout::layout_lens::{LayoutLens, LayoutLensError, LayoutLensSnapshot};
use fm_layout::{
    LayoutConfig, LayoutGuardrails, TracedLayout, build_layout_decision_explanation,
    layout_diagram_traced, layout_diagram_traced_with_config_and_guardrails,
};
use fm_parser::{
    ClassParseLens, DiagramParseLens, ErParseLens, FlowchartParseLens, FlowchartParseLensError,
    ParseLensSnapshot, SequenceParseLens, StateParseLens, apply_parse_lens_delete,
    apply_parse_lens_edit, apply_parse_lens_insert_line_after, build_parse_lens,
    detect_type_with_confidence, parse,
};
#[cfg(target_arch = "wasm32")]
use fm_render_canvas::{
    Canvas2dContext, CanvasRenderResult, LineCap, LineJoin, TextAlign, TextBaseline, TextMetrics,
};
use fm_render_canvas::{CanvasRenderConfig, GpuRenderPlan};
use fm_render_svg::{
    SvgRenderConfig, ThemeColors, ThemePreset, describe_diagram_with_layout, render_svg_with_layout,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::wasm_bindgen;

#[cfg(any(not(target_arch = "wasm32"), test))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmRenderOutput {
    pub svg: String,
    pub detected_type: String,
    pub accessibility_summary: String,
    pub trace_id: String,
    pub decision_id: String,
    pub policy_id: String,
    pub schema_version: String,
    pub guard: MermaidGuardReport,
    pub layout_decision_explanation: MermaidLayoutDecisionExplanation,
    pub layout: LayoutRuntimeSummary,
    pub source_spans: Vec<SourceSpanRecord>,
    /// FNX analysis witness metadata for telemetry (optional, additive field).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fnx_witness: Option<WasmFnxWitness>,
}

/// FNX analysis witness for WASM API consumers.
#[cfg(any(not(target_arch = "wasm32"), test))]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmFnxWitness {
    /// Whether FNX integration was available.
    pub enabled: bool,
    /// Whether FNX analysis was used for this render.
    pub used: bool,
    /// Projection mode used for analysis.
    pub projection_mode: String,
    /// List of algorithms invoked.
    pub algorithms_invoked: Vec<String>,
    /// Analysis time in microseconds.
    pub analysis_time_us: u64,
    /// Whether budget was exceeded.
    pub budget_exceeded: bool,
    /// Fallback level if degradation occurred.
    pub fallback_level: String,
    /// Fallback reason code.
    pub fallback_reason: String,
}

#[cfg(any(not(target_arch = "wasm32"), test))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceSpanRecord {
    kind: &'static str,
    index: usize,
    id: Option<String>,
    element_id: String,
    span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
enum WebRendererKind {
    #[default]
    #[serde(rename = "canvas2d")]
    Canvas2d,
    #[serde(rename = "webgpu")]
    WebGpu,
}

impl WebRendererKind {
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    const fn as_str(self) -> &'static str {
        match self {
            Self::Canvas2d => "canvas2d",
            Self::WebGpu => "webgpu",
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct RendererRuntimeSummary {
    requested: String,
    actual: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback_reason: Option<String>,
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ResolvedRenderer {
    requested: WebRendererKind,
    actual: WebRendererKind,
    fallback_reason: Option<&'static str>,
}

#[cfg(target_arch = "wasm32")]
impl ResolvedRenderer {
    #[must_use]
    fn summary(self) -> RendererRuntimeSummary {
        RendererRuntimeSummary {
            requested: self.requested.as_str().to_string(),
            actual: self.actual.as_str().to_string(),
            fallback_reason: self.fallback_reason.map(str::to_string),
        }
    }
}

#[cfg(target_arch = "wasm32")]
const WEBGPU_RENDERER_IMPLEMENTED: bool = false;

#[derive(Debug, Clone)]
struct RuntimeConfig {
    renderer: WebRendererKind,
    svg: SvgRenderConfig,
    canvas: CanvasRenderConfig,
    pressure: MermaidWasmPressureSignals,
    mermaid: Value,
}

/// A source-to-layout lens for a flowchart editor.
///
/// This composes the formatting-preserving parser lens with the ordering-preserving layout lens:
/// label edits and safe declaration-order permutations produce a new source snapshot and a freshly
/// derived layout. Reordering requires standalone node declarations before their first references;
/// ambiguous source forms and topology changes are refused. The source stores declaration order,
/// not pixel coordinates: the selected layout algorithm still determines the resulting geometry.
#[derive(Debug, Clone)]
pub struct DiagramLens {
    parse: DiagramParseLens,
    layout: LayoutLens,
    config: LayoutConfig,
}

/// The distinct failure modes of the composed source/layout lens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagramLensError {
    Parse(FlowchartParseLensError),
    Layout(LayoutLensError),
    LayoutEditCannotBeReemitted,
}

impl std::fmt::Display for DiagramLensError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(error) => error.fmt(formatter),
            Self::Layout(error) => error.fmt(formatter),
            Self::LayoutEditCannotBeReemitted => formatter.write_str(
                "this layout edit cannot be safely re-emitted; use standalone node declarations before their first references",
            ),
        }
    }
}

impl std::error::Error for DiagramLensError {}

impl From<FlowchartParseLensError> for DiagramLensError {
    fn from(error: FlowchartParseLensError) -> Self {
        Self::Parse(error)
    }
}

impl From<LayoutLensError> for DiagramLensError {
    fn from(error: LayoutLensError) -> Self {
        Self::Layout(error)
    }
}

impl DiagramLens {
    /// Parse and lay out a diagram (`Flowchart`, `Sequence`, `Class`, `State`, or `Er`),
    /// retaining both complements for later safe putback.
    pub fn from_source(input: &str, config: LayoutConfig) -> Result<Self, DiagramLensError> {
        let parse = DiagramParseLens::parse(input)?;
        let layout = LayoutLens::new(parse.ir(), config.clone())?;
        Ok(Self {
            parse,
            layout,
            config,
        })
    }

    /// The exact source that supplied this source/layout snapshot.
    #[must_use]
    pub fn source(&self) -> &str {
        self.parse.original_source()
    }

    /// The immutable semantic graph read from [`Self::source`].
    #[must_use]
    pub fn ir(&self) -> &MermaidDiagramIr {
        self.parse.ir()
    }

    /// The positioned graph a diagram editor can display.
    #[must_use]
    pub fn positioned_graph(&self) -> &LayoutLensSnapshot {
        self.layout.get()
    }

    /// Apply a supported semantic edit, then derive a fresh source and positioned graph.
    pub fn put_ir(&self, edited: &MermaidDiagramIr) -> Result<Self, DiagramLensError> {
        let source = self.parse.put(edited)?;
        Self::from_source(&source, self.config.clone())
    }

    /// Apply an in-rank diagram edit only when its resulting IR can be faithfully re-emitted.
    ///
    /// The parser verifies that the rewritten source reparses to the requested declaration order
    /// without changing graph meaning. Unsupported source forms fail without mutating this snapshot.
    /// The returned geometry is recomputed from the new source; arbitrary dragged coordinates are
    /// not persisted because Mermaid declarations do not encode them.
    pub fn put_layout(&self, edited: &LayoutLensSnapshot) -> Result<Self, DiagramLensError> {
        let edited_ir = self.layout.put(edited)?;
        match self.parse.put(&edited_ir) {
            Ok(source) => Self::from_source(&source, self.config.clone()),
            Err(FlowchartParseLensError::UnsupportedIrChange) => {
                Err(Self::layout_reemission_error())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn layout_reemission_error() -> DiagramLensError {
        DiagramLensError::LayoutEditCannotBeReemitted
    }
}

/// A semantic edit's source and freshly parsed bindings, ready for the next editor operation.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IrLensEditResponse {
    pub updated_source: String,
    pub snapshot: ParseLensSnapshot,
}

/// Re-emit a supported IR edit through the diagram family's formatting-preserving lens.
///
/// Start with the IR returned by `parseLens`, change existing label text, and pass the complete
/// edited IR with the original source. New plain labels can also be attached to existing unlabeled
/// edges/messages in all five families, and to bare flowchart nodes, by appending an `IrLabel` and
/// setting the target's previously absent label reference. Reusing an existing plain label is
/// supported too. Each family reparses the candidate and verifies the entire requested graph
/// before returning it. Flowcharts also accept the independent declaration-order permutations
/// supported by [`FlowchartParseLens`]. Other structural changes are rejected.
///
/// Labels are interned: changing one label's text changes every node or edge referring to that
/// label ID. The family lens must be able to update all those occurrences faithfully. The response
/// supplies new spans and bindings because even a label-only edit can move subsequent source text.
///
/// # Errors
/// Returns the family lens's reason when an edit cannot be faithfully re-emitted, or an explicit
/// unsupported-family error. It never falls back to replacing a whole source statement.
pub fn apply_ir_lens_edit(
    input: &str,
    edited: &MermaidDiagramIr,
) -> Result<IrLensEditResponse, String> {
    let updated_source = match edited.diagram_type {
        fm_core::DiagramType::Flowchart => FlowchartParseLens::parse(input)
            .and_then(|lens| lens.put(edited))
            .map_err(|error| error.to_string()),
        fm_core::DiagramType::Sequence => SequenceParseLens::parse(input)
            .and_then(|lens| lens.put(edited))
            .map_err(|error| error.to_string()),
        fm_core::DiagramType::Class => ClassParseLens::parse(input)
            .and_then(|lens| lens.put(edited))
            .map_err(|error| error.to_string()),
        fm_core::DiagramType::State => StateParseLens::parse(input)
            .and_then(|lens| lens.put(edited))
            .map_err(|error| error.to_string()),
        fm_core::DiagramType::Er => ErParseLens::parse(input)
            .and_then(|lens| lens.put(edited))
            .map_err(|error| error.to_string()),
        family => Err(format!(
            "semantic IR edits are unsupported for {}; supported families are flowchart, sequence, class, state, and ER",
            family.as_str()
        )),
    }?;
    let snapshot = build_parse_lens(&updated_source);
    Ok(IrLensEditResponse {
        updated_source,
        snapshot,
    })
}

/// A browser-consumable description of the primitive sets prepared for WebGPU.
///
/// The device submission remains in `fm-render-canvas`: this boundary owns parsing, layout and
/// canvas-context acquisition, while the device-pass owner owns buffer uploads and draw encoding.
/// Returning counts and bounds lets a host reject an empty or mismatched plan before it creates GPU
/// resources, without duplicating the renderer's primitive extraction in JavaScript.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WebGpuPlanSummary {
    bounds: [f32; 4],
    cluster_instances: usize,
    cluster_border_segments: usize,
    edge_segments: usize,
    arrowheads: usize,
    node_instances: usize,
    node_fill_triangles: usize,
    text_quads: usize,
    text_runs: usize,
}

impl From<&GpuRenderPlan> for WebGpuPlanSummary {
    fn from(plan: &GpuRenderPlan) -> Self {
        Self {
            bounds: [
                plan.bounds.x,
                plan.bounds.y,
                plan.bounds.width,
                plan.bounds.height,
            ],
            cluster_instances: plan.cluster_instances.len(),
            cluster_border_segments: plan.cluster_border_segments.len(),
            edge_segments: plan.edge_segments.len(),
            arrowheads: plan.arrowheads.len(),
            node_instances: plan.node_instances.len(),
            node_fill_triangles: plan.node_fill_triangles.len(),
            text_quads: plan.text_quads.len(),
            text_runs: plan.text_runs.len(),
        }
    }
}

struct PlannedWebGpuDiagram {
    #[cfg(test)]
    ir: fm_core::MermaidDiagramIr,
    plan: GpuRenderPlan,
}

/// A parsed diagram and the geometry every raster surface reads from it.
///
/// Extracted so the WebGPU plan and the hit regions cannot be computed from two different layouts.
/// They must agree about where a node landed — that is the whole content of a hit region — and the
/// layout depends on the resolved font metrics, so recomputing it from a separately-merged config
/// would make the regions drift from the picture whenever a theme or a font override moved.
struct DiagramGeometry {
    ir: fm_core::MermaidDiagramIr,
    layout: fm_layout::DiagramLayout,
    canvas: CanvasRenderConfig,
}

/// Resolve the runtime config, parse, and lay the diagram out — the step before any raster backend.
fn build_diagram_geometry(input: &str, config: Option<JsValue>) -> Result<DiagramGeometry, String> {
    let overrides: RuntimeInitConfig = parse_js_value_or_default(config);
    build_diagram_geometry_with_overrides(input, &overrides)
}

fn build_diagram_geometry_with_overrides(
    input: &str,
    overrides: &RuntimeInitConfig,
) -> Result<DiagramGeometry, String> {
    let runtime = read_runtime_config();
    let requested_theme = requested_theme_preset(overrides)?;
    let effective_svg = overrides.effective_svg_overrides();
    let theme_name = overrides
        .theme
        .as_deref()
        .or(effective_svg.theme.as_deref());
    let svg = merge_svg_config(&runtime.svg, &effective_svg, theme_name)?;
    let canvas_base = requested_theme.map_or_else(
        || runtime.canvas.clone(),
        |preset| apply_canvas_theme_preset(runtime.canvas.clone(), preset),
    );
    let canvas = align_canvas_typography_with_svg(
        merge_canvas_config(&canvas_base, &overrides.canvas, effective_svg.padding),
        &svg,
    );
    let parsed = parse_for_render(input, &overrides.mermaid_defaults(&runtime.mermaid));
    let canvas = resolve_canvas_source_theme(canvas, &svg, &parsed.ir);
    let pressure = merge_pressure_config(&runtime.pressure, &overrides.pressure).into_report();
    let budget_broker = MermaidBudgetLedger::new(&pressure);
    let traced_layout = layout_diagram_traced_with_config_and_guardrails(
        &parsed.ir,
        fm_layout::LayoutAlgorithm::Auto,
        render_layout_config(&parsed.ir, &svg),
        LayoutGuardrails::from(&budget_broker),
    );

    Ok(DiagramGeometry {
        ir: parsed.ir,
        layout: std::sync::Arc::unwrap_or_clone(traced_layout.layout),
        canvas,
    })
}

fn build_webgpu_plan(input: &str, config: Option<JsValue>) -> Result<PlannedWebGpuDiagram, String> {
    let geometry = build_diagram_geometry(input, config)?;
    let scene = fm_layout::build_render_scene(&geometry.ir, &geometry.layout);
    let plan = GpuRenderPlan::from_layout_and_scene_with_config(
        &geometry.ir,
        &geometry.layout,
        &scene,
        &geometry.canvas,
    );

    Ok(PlannedWebGpuDiagram {
        #[cfg(test)]
        ir: geometry.ir,
        plan,
    })
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        let svg = SvgRenderConfig {
            preserve_labels: true,
            ..Default::default()
        };
        let canvas = align_canvas_typography_with_svg(
            apply_canvas_theme_preset(CanvasRenderConfig::default(), svg.theme),
            &svg,
        );
        Self {
            renderer: WebRendererKind::Canvas2d,
            svg,
            canvas,
            pressure: MermaidWasmPressureSignals::default(),
            mermaid: Value::Null,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RuntimeInitConfig {
    theme: Option<String>,
    // Per-call input to renderDeck. Never retained as global initialization state.
    deck: Option<Value>,
    renderer: Option<WebRendererKind>,
    #[serde(default)]
    svg: SvgConfigOverrides,
    #[serde(default)]
    canvas: CanvasConfigOverrides,
    #[serde(default)]
    pressure: PressureConfigOverrides,
    // Mermaid initialization sections belong to the shared parser, where source directives
    // and explicit diagram syntax can override them without changing source spans.
    theme_variables: Option<Value>,
    class: Option<Value>,
    flowchart: Option<Value>,
    sequence: Option<Value>,
    gantt: Option<Value>,
    xy_chart: Option<Value>,
    constraints: Option<Value>,
    security_level: Option<Value>,
    // Top-level SVG override fields for direct JS options: { theme, responsive, fontSize, ... }
    responsive: Option<bool>,
    accessible: Option<bool>,
    font_size: Option<f32>,
    padding: Option<f32>,
    shadows: Option<bool>,
    rounded_corners: Option<f32>,
    embed_theme_css: Option<bool>,
    semantic_colors: Option<bool>,
    enable_links: Option<bool>,
    link_mode: Option<String>,
    node_gradients: Option<bool>,
    cluster_fill_opacity: Option<f32>,
    debug_overlay: Option<bool>,
    detail_tier: Option<String>,
    preserve_labels: Option<bool>,
}

impl RuntimeInitConfig {
    fn mermaid_defaults(&self, base: &Value) -> Value {
        fn merge(base: &mut Value, overrides: &Value) {
            if let (Some(base), Some(overrides)) = (base.as_object_mut(), overrides.as_object()) {
                for (key, value) in overrides {
                    merge(base.entry(key.clone()).or_insert(Value::Null), value);
                }
            } else {
                *base = overrides.clone();
            }
        }

        let mut merged = base.clone();
        for (key, value) in [
            ("themeVariables", &self.theme_variables),
            ("class", &self.class),
            ("flowchart", &self.flowchart),
            ("sequence", &self.sequence),
            ("gantt", &self.gantt),
            ("xyChart", &self.xy_chart),
            ("constraints", &self.constraints),
            ("securityLevel", &self.security_level),
        ] {
            if let Some(value) = value {
                if !merged.is_object() {
                    merged = Value::Object(serde_json::Map::new());
                }
                if let Some(config) = merged.as_object_mut() {
                    let target = config.entry(key).or_insert(Value::Null);
                    if key == "flowchart"
                        && let (Some(existing), Some(fields)) =
                            (target.as_object_mut(), value.as_object())
                    {
                        // These spellings address the same field. An inherited alias must not
                        // beat a later override merely because the parser visits it last.
                        match (
                            fields.contains_key("direction"),
                            fields.contains_key("rankDir"),
                        ) {
                            (true, false) => {
                                existing.remove("rankDir");
                            }
                            (false, true) => {
                                existing.remove("direction");
                            }
                            _ => {}
                        }
                    }
                    merge(target, value);
                }
            }
        }
        merged
    }

    fn effective_svg_overrides(&self) -> SvgConfigOverrides {
        let mut merged = SvgConfigOverrides {
            responsive: self.responsive,
            accessible: self.accessible,
            font_size: self.font_size,
            padding: self.padding,
            shadows: self.shadows,
            rounded_corners: self.rounded_corners,
            embed_theme_css: self.embed_theme_css,
            theme: self.theme.clone(),
            semantic_colors: self.semantic_colors,
            enable_links: self.enable_links,
            link_mode: self.link_mode.clone(),
            node_gradients: self.node_gradients,
            cluster_fill_opacity: self.cluster_fill_opacity,
            debug_overlay: self.debug_overlay,
            detail_tier: self.detail_tier.clone(),
            preserve_labels: self.preserve_labels,
        };
        if self.svg.responsive.is_some() {
            merged.responsive = self.svg.responsive;
        }
        if self.svg.accessible.is_some() {
            merged.accessible = self.svg.accessible;
        }
        if self.svg.font_size.is_some() {
            merged.font_size = self.svg.font_size;
        }
        if self.svg.padding.is_some() {
            merged.padding = self.svg.padding;
        }
        if self.svg.shadows.is_some() {
            merged.shadows = self.svg.shadows;
        }
        if self.svg.rounded_corners.is_some() {
            merged.rounded_corners = self.svg.rounded_corners;
        }
        if self.svg.embed_theme_css.is_some() {
            merged.embed_theme_css = self.svg.embed_theme_css;
        }
        if self.svg.theme.is_some() {
            merged.theme = self.svg.theme.clone();
        }
        if self.svg.semantic_colors.is_some() {
            merged.semantic_colors = self.svg.semantic_colors;
        }
        if self.svg.enable_links.is_some() {
            merged.enable_links = self.svg.enable_links;
        }
        if self.svg.link_mode.is_some() {
            merged.link_mode = self.svg.link_mode.clone();
        }
        if self.svg.node_gradients.is_some() {
            merged.node_gradients = self.svg.node_gradients;
        }
        if self.svg.cluster_fill_opacity.is_some() {
            merged.cluster_fill_opacity = self.svg.cluster_fill_opacity;
        }
        if self.svg.debug_overlay.is_some() {
            merged.debug_overlay = self.svg.debug_overlay;
        }
        if self.svg.detail_tier.is_some() {
            merged.detail_tier = self.svg.detail_tier.clone();
        }
        if self.svg.preserve_labels.is_some() {
            merged.preserve_labels = self.svg.preserve_labels;
        }
        merged
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct SvgConfigOverrides {
    responsive: Option<bool>,
    accessible: Option<bool>,
    font_size: Option<f32>,
    padding: Option<f32>,
    shadows: Option<bool>,
    rounded_corners: Option<f32>,
    embed_theme_css: Option<bool>,
    theme: Option<String>,
    semantic_colors: Option<bool>,
    enable_links: Option<bool>,
    link_mode: Option<String>,
    node_gradients: Option<bool>,
    cluster_fill_opacity: Option<f32>,
    debug_overlay: Option<bool>,
    detail_tier: Option<String>,
    preserve_labels: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CanvasConfigOverrides {
    font_size: Option<f64>,
    padding: Option<f64>,
    auto_fit: Option<bool>,
    debug_overlay: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct PressureConfigOverrides {
    frame_budget_ms: Option<u16>,
    frame_time_ms: Option<u16>,
    event_loop_lag_ms: Option<u16>,
    worker_saturation_permille: Option<u16>,
}

/// Where a browser host should send a render (bd-2u0.6 scope item 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "camelCase")]
pub enum CanvasTarget {
    /// Render in the worker against a transferred `OffscreenCanvas`.
    OffscreenInWorker,
    /// Render in the worker to SVG text and hand the string back for the main thread to insert.
    ///
    /// The useful middle case, and the reason this is not a boolean: a browser without
    /// `OffscreenCanvas` can still keep parse and layout off the main thread, which is where the
    /// time goes on a large diagram. Falling straight back to a main-thread canvas would give up
    /// the entire benefit over one missing API.
    SvgInWorker,
    /// Render on the main thread. The last resort.
    MainThreadCanvas,
}

/// What the host observed about the environment it is running in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HostCapabilities {
    /// `typeof OffscreenCanvas !== "undefined"`.
    pub offscreen_canvas: bool,
    /// `typeof Worker !== "undefined"`.
    pub worker: bool,
    /// Whether the canvas has already been transferred to the worker.
    ///
    /// Separate from `offscreen_canvas` on purpose: `transferControlToOffscreen` may be present and
    /// still fail, and a canvas can be transferred only ONCE per element. A host that re-transfers
    /// gets a DOM exception, so the decision has to see whether the transfer actually happened
    /// rather than whether the API exists.
    pub canvas_transferred: bool,
}

/// Choose a render target from what the host can actually do.
///
/// Ordered by how much work leaves the main thread, most first. Every step down is a real
/// degradation rather than an equivalent alternative, so the decision is explicit and testable off
/// the browser — the wasm paths themselves cannot be unit-tested here, which makes this the only
/// part of the routing that can carry a proof.
#[must_use]
pub fn choose_canvas_target(capabilities: HostCapabilities) -> CanvasTarget {
    if !capabilities.worker {
        // No worker: nothing can leave the main thread, and an OffscreenCanvas on the main thread
        // buys nothing because the work still blocks the same event loop.
        return CanvasTarget::MainThreadCanvas;
    }
    if capabilities.offscreen_canvas && capabilities.canvas_transferred {
        return CanvasTarget::OffscreenInWorker;
    }
    CanvasTarget::SvgInWorker
}

/// A structured-clone-safe request for the browser worker render path.
///
/// Configuration stays JSON text so callers can forward the same payload to a
/// worker without depending on a browser-only `JsValue` representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRenderRequest {
    pub request_id: u64,
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_json: Option<String>,
}

/// Messages accepted by the dedicated diagram render worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WorkerRenderMessage {
    Render(WorkerRenderRequest),
    Cancel { request_id: u64 },
}

/// The action a worker host must perform after receiving a protocol message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerRenderAction {
    Start(WorkerRenderRequest),
    Supersede {
        cancelled_request_id: u64,
        next: WorkerRenderRequest,
    },
    Cancelled {
        request_id: u64,
    },
    Ignored {
        request_id: u64,
    },
}

/// Per-stage wall time for one worker render, in milliseconds.
///
/// Reported so a UI can attribute a slow keystroke to parse, layout, or render instead of guessing
/// from one total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRenderTimings {
    pub parse_ms: u64,
    pub layout_ms: u64,
    pub render_ms: u64,
    pub total_ms: u64,
}

/// What a worker sends back to the UI thread.
///
/// Structured-clone-safe and `serde`-round-trippable, like [`WorkerRenderMessage`], so the host can
/// forward it across `postMessage` without a browser-only representation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum WorkerRenderResponse {
    /// The render finished and its output is safe to publish.
    Completed {
        request_id: u64,
        svg: String,
        detected_type: String,
        accessibility_summary: String,
        node_count: usize,
        edge_count: usize,
        svg_bytes: usize,
        timings: WorkerRenderTimings,
        /// Parse diagnostics verbatim, so the UI can surface the same severities, messages, spans
        /// and remediation the CLI shows rather than a lossy summary.
        diagnostics: Vec<Diagnostic>,
    },
    /// The request could not be rendered. Carries an actionable reason, and any diagnostics that
    /// were produced before the failure.
    Failed {
        request_id: u64,
        error: String,
        diagnostics: Vec<Diagnostic>,
    },
    /// A newer request replaced this one, so its output must be discarded rather than published.
    Superseded { request_id: u64 },
}

impl WorkerRenderResponse {
    /// The request this response belongs to.
    #[must_use]
    pub const fn request_id(&self) -> u64 {
        match self {
            Self::Completed { request_id, .. }
            | Self::Failed { request_id, .. }
            | Self::Superseded { request_id } => *request_id,
        }
    }
}

/// Run one worker render request, honoring its per-request configuration.
///
/// `config_json` is applied here through the same `merge_svg_config` / `merge_pressure_config` path
/// the `renderSvg` entry point uses, so a worker and a main-thread render with the same config
/// produce the same bytes. Before this existed the field was carried across the protocol and
/// silently dropped, which meant a themed worker render came back with default styling.
#[must_use]
pub fn render_worker_request(request: &WorkerRenderRequest) -> WorkerRenderResponse {
    let overrides: RuntimeInitConfig = match request.config_json.as_deref() {
        None => RuntimeInitConfig::default(),
        Some(json) => match serde_json::from_str(json) {
            Ok(parsed) => parsed,
            Err(error) => {
                return WorkerRenderResponse::Failed {
                    request_id: request.request_id,
                    error: format!(
                        "invalid configJson: {error}; expected a JSON object of render overrides"
                    ),
                    diagnostics: Vec::new(),
                };
            }
        },
    };

    let runtime = read_runtime_config();
    let effective_svg = overrides.effective_svg_overrides();
    let theme_name = overrides
        .theme
        .as_deref()
        .or(effective_svg.theme.as_deref());
    let svg_config = match merge_svg_config(&runtime.svg, &effective_svg, theme_name) {
        Ok(config) => config,
        Err(error) => {
            return WorkerRenderResponse::Failed {
                request_id: request.request_id,
                error,
                diagnostics: Vec::new(),
            };
        }
    };
    let pressure = merge_pressure_config(&runtime.pressure, &overrides.pressure).into_report();
    let mut budget_broker = MermaidBudgetLedger::new(&pressure);

    let parse_start = Instant::now();
    let parsed = parse_for_render(
        &request.input,
        &overrides.mermaid_defaults(&runtime.mermaid),
    );
    let parse_ms = elapsed_ms(parse_start);
    budget_broker.record_parse(parse_ms);

    let layout_guardrails = LayoutGuardrails::from(&budget_broker);
    let layout_config = render_layout_config(&parsed.ir, &svg_config);
    let layout_start = Instant::now();
    let traced_layout = layout_diagram_traced_with_config_and_guardrails(
        &parsed.ir,
        fm_layout::LayoutAlgorithm::Auto,
        layout_config,
        layout_guardrails,
    );
    let layout_ms = elapsed_ms(layout_start);
    budget_broker.record_layout(layout_ms);

    let mut svg_config = svg_config;
    apply_budget_svg_simplifications(&mut svg_config, &budget_broker);
    let degradation = compute_wasm_degradation_plan(&parsed.ir, &traced_layout, &pressure);
    apply_degradation_to_svg(&mut svg_config, &degradation);
    let render_start = Instant::now();
    let svg = render_svg_with_layout(&parsed.ir, &traced_layout.layout, &svg_config);
    let render_ms = elapsed_ms(render_start);

    WorkerRenderResponse::Completed {
        request_id: request.request_id,
        detected_type: parsed.ir.diagram_type.as_str().to_string(),
        accessibility_summary: describe_diagram_with_layout(
            &parsed.ir,
            Some(&traced_layout.layout),
        ),
        node_count: traced_layout.layout.nodes.len(),
        edge_count: traced_layout.layout.edges.len(),
        svg_bytes: svg.len(),
        timings: WorkerRenderTimings {
            parse_ms,
            layout_ms,
            render_ms,
            total_ms: parse_ms.saturating_add(layout_ms).saturating_add(render_ms),
        },
        diagnostics: parsed.ir.diagnostics.clone(),
        svg,
    }
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

/// Tracks the one live worker render so typing updates never publish stale output.
#[derive(Debug, Default)]
pub struct WorkerRenderCoordinator {
    active_request_id: Option<u64>,
}

impl WorkerRenderCoordinator {
    /// Applies a message in arrival order and returns the host action.
    #[must_use]
    pub fn handle(&mut self, message: WorkerRenderMessage) -> WorkerRenderAction {
        match message {
            WorkerRenderMessage::Render(next) => {
                if let Some(cancelled_request_id) = self.active_request_id.replace(next.request_id)
                {
                    WorkerRenderAction::Supersede {
                        cancelled_request_id,
                        next,
                    }
                } else {
                    WorkerRenderAction::Start(next)
                }
            }
            WorkerRenderMessage::Cancel { request_id }
                if self.active_request_id == Some(request_id) =>
            {
                self.active_request_id = None;
                WorkerRenderAction::Cancelled { request_id }
            }
            WorkerRenderMessage::Cancel { request_id } => {
                WorkerRenderAction::Ignored { request_id }
            }
        }
    }

    /// Reports completion only when it belongs to the current request.
    ///
    /// A host must discard a `false` result because a newer typing update has
    /// already replaced that request.
    pub fn complete(&mut self, request_id: u64) -> bool {
        if self.active_request_id == Some(request_id) {
            self.active_request_id = None;
            true
        } else {
            false
        }
    }

    /// Gate a finished render before it reaches the UI.
    ///
    /// Returns the response when it belongs to the live request, and
    /// [`WorkerRenderResponse::Superseded`] when a newer typing update already replaced it. Hosts
    /// should publish whatever comes back: the substitution is what stops stale output from
    /// overwriting a newer diagram, and it stays observable instead of vanishing silently.
    #[must_use]
    pub fn publish(&mut self, response: WorkerRenderResponse) -> WorkerRenderResponse {
        let request_id = response.request_id();
        if self.complete(request_id) {
            response
        } else {
            WorkerRenderResponse::Superseded { request_id }
        }
    }
}

/// Handle one protocol message end to end: decide the action, render when the action says to, and
/// gate the result against a newer request.
///
/// This is the whole worker loop minus the `postMessage` plumbing, which keeps the decision logic
/// testable without a browser.
#[must_use]
pub fn handle_worker_message(
    coordinator: &mut WorkerRenderCoordinator,
    message: WorkerRenderMessage,
) -> Option<WorkerRenderResponse> {
    match coordinator.handle(message) {
        WorkerRenderAction::Start(request)
        | WorkerRenderAction::Supersede { next: request, .. } => {
            let response = render_worker_request(&request);
            Some(coordinator.publish(response))
        }
        // A cancel produces no render, and an unknown request id is not ours to answer.
        WorkerRenderAction::Cancelled { .. } | WorkerRenderAction::Ignored { .. } => None,
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagramRenderOutput {
    renderer: RendererRuntimeSummary,
    guard: WasmGuardSummary,
    layout_decision_explanation: MermaidLayoutDecisionExplanation,
    layout: LayoutRuntimeSummary,
    canvas: CanvasRenderSummary,
}

#[cfg(target_arch = "wasm32")]
impl DiagramRenderOutput {
    fn new(
        traced_layout: &TracedLayout,
        layout_config: &LayoutConfig,
        renderer: RendererRuntimeSummary,
        guard: WasmGuardSummary,
        layout_decision_explanation: MermaidLayoutDecisionExplanation,
        canvas: &CanvasRenderResult,
    ) -> Self {
        Self {
            renderer,
            guard,
            layout_decision_explanation,
            layout: LayoutRuntimeSummary::new(traced_layout, layout_config),
            canvas: CanvasRenderSummary::from(canvas),
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone, Serialize)]
struct WasmGuardSummary {
    budget_exceeded: bool,
    route_budget_exceeded: bool,
    layout_budget_exceeded: bool,
    route_ops_estimate: usize,
    layout_iterations_estimate: usize,
    layout_time_estimate_ms: usize,
    layout_requested_algorithm: Option<String>,
    layout_selected_algorithm: Option<String>,
    guard_reason: Option<String>,
    pressure: WasmPressureSummary,
}

#[cfg(target_arch = "wasm32")]
impl WasmGuardSummary {
    fn from_layout(
        traced_layout: &TracedLayout,
        pressure: &fm_core::MermaidPressureReport,
    ) -> Self {
        let guard = traced_layout.trace.guard;
        let layout_budget_exceeded = guard.time_budget_exceeded || guard.iteration_budget_exceeded;
        Self {
            budget_exceeded: guard.time_budget_exceeded
                || guard.iteration_budget_exceeded
                || guard.route_budget_exceeded,
            route_budget_exceeded: guard.route_budget_exceeded,
            layout_budget_exceeded,
            route_ops_estimate: guard.estimated_route_ops,
            layout_iterations_estimate: guard.estimated_layout_iterations,
            layout_time_estimate_ms: guard.estimated_layout_time_ms,
            layout_requested_algorithm: Some(
                traced_layout.trace.dispatch.requested.as_str().to_string(),
            ),
            layout_selected_algorithm: Some(
                traced_layout.trace.dispatch.selected.as_str().to_string(),
            ),
            guard_reason: Some(guard.reason.to_string()),
            pressure: WasmPressureSummary::from(pressure),
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone, Serialize)]
struct WasmPressureSummary {
    tier: String,
}

#[cfg(target_arch = "wasm32")]
impl From<&fm_core::MermaidPressureReport> for WasmPressureSummary {
    fn from(pressure: &fm_core::MermaidPressureReport) -> Self {
        Self {
            tier: pressure.tier.as_str().to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutRuntimeSummary {
    cycle_strategy: String,
    cycle_clusters_collapsed: bool,
    node_count: usize,
    edge_count: usize,
    reversed_edges: usize,
    cycle_count: usize,
    cycle_node_count: usize,
    max_cycle_size: usize,
    reversed_edge_total_length: f32,
    total_edge_length: f32,
    phase_iterations: usize,
    /// Whether this layout used the incremental fast path.
    incremental: bool,
    /// Number of nodes that were recomputed (0 = full layout or cache hit).
    recomputed_nodes: usize,
    /// Incremental layout duration in microseconds.
    recompute_duration_us: u64,
}

impl LayoutRuntimeSummary {
    fn new(traced_layout: &TracedLayout, layout_config: &LayoutConfig) -> Self {
        let layout = &traced_layout.layout;
        Self {
            cycle_strategy: layout_config.cycle_strategy.as_str().to_string(),
            cycle_clusters_collapsed: layout_config.collapse_cycle_clusters,
            node_count: layout.stats.node_count,
            edge_count: layout.stats.edge_count,
            reversed_edges: layout.stats.reversed_edges,
            cycle_count: layout.stats.cycle_count,
            cycle_node_count: layout.stats.cycle_node_count,
            max_cycle_size: layout.stats.max_cycle_size,
            reversed_edge_total_length: layout.stats.reversed_edge_total_length,
            total_edge_length: layout.stats.total_edge_length,
            phase_iterations: layout.stats.phase_iterations,
            incremental: traced_layout.trace.incremental.cache_hit
                || traced_layout
                    .trace
                    .incremental
                    .query_type
                    .contains("incremental"),
            recomputed_nodes: traced_layout.trace.incremental.recomputed_nodes,
            recompute_duration_us: traced_layout.trace.incremental.recompute_duration_us,
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CanvasRenderSummary {
    draw_calls: usize,
    edges_drawn: usize,
    labels_drawn: usize,
}

#[cfg(target_arch = "wasm32")]
impl From<&CanvasRenderResult> for CanvasRenderSummary {
    fn from(value: &CanvasRenderResult) -> Self {
        Self {
            draw_calls: value.draw_calls,
            edges_drawn: value.edges_drawn,
            labels_drawn: value.labels_drawn,
        }
    }
}

static RUNTIME_CONFIG: LazyLock<RwLock<RuntimeConfig>> =
    LazyLock::new(|| RwLock::new(RuntimeConfig::default()));

#[cfg(any(not(target_arch = "wasm32"), test))]
fn source_map_records(source_map: MermaidSourceMap) -> Vec<SourceSpanRecord> {
    source_map
        .entries
        .into_iter()
        .map(|entry| SourceSpanRecord {
            kind: match entry.kind {
                MermaidSourceMapKind::Node => "node",
                MermaidSourceMapKind::Edge => "edge",
                MermaidSourceMapKind::Cluster => "cluster",
            },
            index: entry.index,
            id: entry.source_id,
            element_id: entry.element_id,
            span: entry.span,
        })
        .collect()
}

#[cfg(any(not(target_arch = "wasm32"), test))]
fn collect_source_spans(
    ir: &fm_core::MermaidDiagramIr,
    _layout: &fm_layout::DiagramLayout,
) -> Vec<SourceSpanRecord> {
    source_map_records(ir.source_map())
}

fn read_runtime_config() -> RuntimeConfig {
    match RUNTIME_CONFIG.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn with_runtime_config<R>(f: impl FnOnce(&RuntimeConfig) -> R) -> R {
    match RUNTIME_CONFIG.read() {
        Ok(guard) => f(&guard),
        Err(poisoned) => f(&poisoned.into_inner()),
    }
}

fn write_runtime_config(config: RuntimeConfig) {
    match RUNTIME_CONFIG.write() {
        Ok(mut guard) => *guard = config,
        Err(poisoned) => {
            let mut guard = poisoned.into_inner();
            *guard = config;
        }
    }
}

fn js_error(message: impl Into<String>) -> JsValue {
    JsValue::from_str(&message.into())
}

#[cfg(target_arch = "wasm32")]
fn js_error_with_value(prefix: &str, value: JsValue) -> JsValue {
    let detail = value
        .as_string()
        .unwrap_or_else(|| format!("non-string JS error: {value:?}"));
    js_error(format!("{prefix}: {detail}"))
}

fn parse_js_value_or_default<T>(value: Option<JsValue>) -> T
where
    T: for<'de> Deserialize<'de> + Default,
{
    match value {
        None => T::default(),
        Some(raw) if raw.is_undefined() || raw.is_null() => T::default(),
        Some(raw) => {
            #[cfg(target_arch = "wasm32")]
            {
                serde_wasm_bindgen::from_value(raw).unwrap_or_else(|_| T::default())
            }
            #[cfg(not(target_arch = "wasm32"))]
            {
                let _ = raw;
                T::default()
            }
        }
    }
}

fn parse_for_render(input: &str, defaults: &Value) -> fm_parser::ParseResult {
    if defaults.is_null() {
        parse(input)
    } else {
        fm_parser::parse_with_mermaid_config(input, defaults)
    }
}

fn source_theme_preset(ir: &MermaidDiagramIr) -> Option<ThemePreset> {
    ir.meta
        .theme_overrides
        .theme
        .as_deref()
        .and_then(|name| name.parse().ok())
}

/// Keep exported, retained, worker and GPU geometry on the same font and routing defaults.
/// Source themes have the same precedence here as in SVG and Canvas painting. Authored curve
/// hints remain in the IR and override this theme default inside the shared layout engine.
fn render_layout_config(ir: &MermaidDiagramIr, svg: &SvgRenderConfig) -> LayoutConfig {
    LayoutConfig {
        font_metrics: Some(svg.font_metrics()),
        edge_routing: if source_theme_preset(ir).unwrap_or(svg.theme) == ThemePreset::Mermaid {
            fm_layout::EdgeRouting::Spline
        } else {
            fm_layout::EdgeRouting::Orthogonal
        },
        ..Default::default()
    }
}

fn to_js_value<T>(value: &T) -> Result<JsValue, JsValue>
where
    T: Serialize,
{
    #[cfg(target_arch = "wasm32")]
    {
        // Maps must cross the boundary as plain objects: the published TS contract declares
        // `Record<string, …>` (nodeSlideIndex, nodeGeometry, edgeEndpoints), and
        // serde_wasm_bindgen's default JS `Map` output made `manifest.nodeSlideIndex[id]`
        // silently undefined in every consumer (bd-tm1q7).
        use serde_wasm_bindgen::Serializer;
        value
            .serialize(&Serializer::new().serialize_maps_as_objects(true))
            .map_err(|err| js_error(format!("failed to serialize response: {err}")))
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        serde_json::to_string(value)
            .map(|json| JsValue::from_str(&json))
            .map_err(|err| js_error(format!("failed to serialize response: {err}")))
    }
}

/// Merge SVG overrides onto `base`.
///
/// Errors are `String`, not `JsValue`, so the merge is callable from contexts with no JS at all —
/// the worker render path builds its config from JSON text, and a `JsValue` error there could not
/// be read back into a structured response. Callers at the JS boundary map with [`js_error`].
fn merge_svg_config(
    base: &SvgRenderConfig,
    overrides: &SvgConfigOverrides,
    theme_override: Option<&str>,
) -> Result<SvgRenderConfig, String> {
    let mut merged = base.clone();
    let parse_link_mode = |value: &str| -> Result<MermaidLinkMode, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" => Ok(MermaidLinkMode::Off),
            "inline" | "on" | "enabled" => Ok(MermaidLinkMode::Inline),
            "footnote" | "notes" => Ok(MermaidLinkMode::Footnote),
            other => Err(format!(
                "invalid link mode '{other}': expected off, inline, or footnote"
            )),
        }
    };

    if let Some(value) = overrides.responsive {
        merged.responsive = value;
    }
    if let Some(value) = overrides.accessible {
        merged.accessible = value;
    }
    if let Some(value) = overrides.preserve_labels {
        merged.preserve_labels = value;
    }
    if let Some(value) = overrides.semantic_colors {
        merged.semantic_colors = value;
    }
    if let Some(value) = overrides.detail_tier.as_deref() {
        merged.detail_tier = match value.trim().to_ascii_lowercase().as_str() {
            "auto" => fm_core::MermaidTier::Auto,
            "compact" => fm_core::MermaidTier::Compact,
            "normal" => fm_core::MermaidTier::Normal,
            "rich" => fm_core::MermaidTier::Rich,
            other => {
                return Err(format!(
                    "invalid detail tier '{other}': expected auto, compact, normal, or rich"
                ));
            }
        };
    }
    if let Some(value) = overrides.font_size
        && value.is_finite()
        && value > 0.0
    {
        // Resize the existing calibration with the glyphs. Layout already measures at the new
        // font size; leaving this width unchanged undersizes label plates and their clearance.
        // Use a wider intermediate so a large change of scale cannot overflow the ratio alone.
        let avg_char_width = (f64::from(merged.avg_char_width) * f64::from(value)
            / f64::from(merged.font_size)) as f32;
        if avg_char_width.is_finite() && avg_char_width > 0.0 {
            merged.avg_char_width = avg_char_width;
            merged.font_size = value;
        }
    }
    if let Some(value) = overrides.padding
        && value.is_finite()
        && value >= 0.0
    {
        merged.padding = value;
    }
    if let Some(value) = overrides.shadows {
        merged.shadows = value;
    }
    if let Some(value) = overrides.rounded_corners
        && value.is_finite()
        && value >= 0.0
    {
        merged.rounded_corners = value;
    }
    if let Some(value) = overrides.embed_theme_css {
        merged.embed_theme_css = value;
    }
    if let Some(value) = overrides.link_mode.as_deref() {
        merged.link_mode = parse_link_mode(value)?;
    }
    if let Some(value) = overrides.enable_links {
        if !value {
            merged.link_mode = MermaidLinkMode::Off;
        } else if overrides.link_mode.is_none() {
            merged.link_mode = MermaidLinkMode::Inline;
        }
    }

    let theme_name = overrides.theme.as_deref().or(theme_override);
    if let Some(name) = theme_name {
        let preset = parse_theme_preset(name)?;
        merged.theme = preset;
        if preset == ThemePreset::Mermaid {
            merged.cluster_fill_opacity = 1.0;
            merged.node_gradients = false;
            merged.rounded_corners = 5.0;
        }
    }

    if let Some(value) = overrides.node_gradients {
        merged.node_gradients = value;
    }
    if let Some(value) = overrides.cluster_fill_opacity {
        merged.cluster_fill_opacity = value;
    }
    if let Some(value) = overrides.debug_overlay {
        merged.debug_overlay = value;
    }

    Ok(merged)
}

fn merge_canvas_config(
    base: &CanvasRenderConfig,
    overrides: &CanvasConfigOverrides,
    shared_padding: Option<f32>,
) -> CanvasRenderConfig {
    let mut merged = base.clone();

    if let Some(value) = overrides.font_size
        && value.is_finite()
        && value > 0.0
    {
        merged.font_size = value;
    }
    // Shared padding applies to SVG export and the raster viewport. An explicit canvas
    // margin remains more specific, and an unrelated update preserves the previous margin.
    let padding = overrides
        .padding
        .filter(|value| value.is_finite() && *value >= 0.0)
        .or(shared_padding.map(f64::from));
    if let Some(value) = padding
        && value.is_finite()
        && value >= 0.0
    {
        merged.padding = value;
    }
    if let Some(value) = overrides.auto_fit {
        merged.auto_fit = value;
    }
    if let Some(value) = overrides.debug_overlay {
        merged.debug_overlay = value;
    }

    merged
}

fn apply_canvas_theme_preset(
    mut canvas: CanvasRenderConfig,
    preset: ThemePreset,
) -> CanvasRenderConfig {
    let colors = ThemeColors::from_preset(preset);
    canvas.background = Some(colors.background);
    canvas.node_fill = colors.node_fill;
    canvas.node_stroke = colors.node_stroke;
    canvas.edge_stroke = colors.edge;
    canvas.cluster_fill = colors.cluster_fill;
    canvas.cluster_stroke = colors.cluster_stroke;
    canvas.label_color = colors.text;
    canvas.accents = colors.accents;
    canvas.semantic_colors = matches!(preset, ThemePreset::Default | ThemePreset::Dark);
    canvas
}

/// Match SVG's source-theme precedence for raster previews and GPU plans. Keep the resolved
/// palette local to the current diagram; committing it to the runtime would recolor the next
/// unrelated source after removing an init directive.
fn resolve_canvas_source_theme(
    mut canvas: CanvasRenderConfig,
    svg: &SvgRenderConfig,
    ir: &fm_core::MermaidDiagramIr,
) -> CanvasRenderConfig {
    let source_preset = source_theme_preset(ir);
    if let Some(preset) = source_preset {
        canvas = apply_canvas_theme_preset(canvas, preset);
    }
    canvas.semantic_colors = svg.semantic_colors
        && matches!(
            source_preset.unwrap_or(svg.theme),
            ThemePreset::Default | ThemePreset::Dark
        );
    canvas.apply_theme_variables(&ir.meta.theme_overrides.theme_variables);
    canvas
}

/// Apply a retained theme change to both painting and the geometry it implies. Palette-only
/// changes keep the layout cache untouched; changing the effective routing uses the same
/// incremental engine and pressure policy as a full render, without reparsing the source.
#[cfg(any(target_arch = "wasm32", test))]
fn update_canvas_session_theme(
    session: &mut fm_render_canvas::CanvasSession,
    engine: &mut fm_layout::IncrementalLayoutEngine,
    previous_svg: &SvgRenderConfig,
    next_svg: &SvgRenderConfig,
    canvas: &CanvasRenderConfig,
    pressure: MermaidWasmPressureSignals,
) {
    let Some(ir) = session.diagram_ir() else {
        return;
    };
    let canvas = resolve_canvas_source_theme(canvas.clone(), next_svg, ir);
    let previous_layout_config = render_layout_config(ir, previous_svg);
    let next_layout_config = render_layout_config(ir, next_svg);
    if previous_layout_config == next_layout_config {
        session.set_render_config(canvas);
        return;
    }

    let ir = ir.clone();
    let broker = MermaidBudgetLedger::new(&pressure.into_report());
    let traced = engine.layout_diagram_traced_with_config_and_guardrails(
        &ir,
        fm_layout::LayoutAlgorithm::Auto,
        next_layout_config,
        LayoutGuardrails::from(&broker),
    );
    session.set_diagram(ir, traced.layout, canvas);
}

fn align_canvas_typography_with_svg(
    mut canvas: CanvasRenderConfig,
    svg: &SvgRenderConfig,
) -> CanvasRenderConfig {
    canvas.font_family.clone_from(&svg.font_family);
    canvas.font_size = f64::from(svg.font_size);
    canvas.line_height = f64::from(svg.line_height);
    canvas.rounded_corners = f64::from(svg.rounded_corners);
    canvas.link_mode = svg.link_mode;
    canvas.semantic_colors =
        svg.semantic_colors && matches!(svg.theme, ThemePreset::Default | ThemePreset::Dark);
    // The gantt today date rides along with the typography rather than being plumbed separately,
    // because the requirement is the same one: the two backends must not disagree. A canvas preview
    // that drew a today line on a different day from the SVG export -- or drew none while the export
    // did -- would be a divergence between two views of the same diagram (bd-t1jj). Neither renderer
    // ever reads the clock; the date is supplied, and `None` here means no marker in either.
    canvas.gantt_today.clone_from(&svg.gantt_today);
    if svg.debug_overlay {
        canvas.debug_overlay = true;
    }
    canvas
}

fn merge_pressure_config(
    base: &MermaidWasmPressureSignals,
    overrides: &PressureConfigOverrides,
) -> MermaidWasmPressureSignals {
    let mut merged = *base;
    if let Some(value) = overrides.frame_budget_ms {
        merged.frame_budget_ms = Some(value);
    }
    if let Some(value) = overrides.frame_time_ms {
        merged.frame_time_ms = Some(value);
    }
    if let Some(value) = overrides.event_loop_lag_ms {
        merged.event_loop_lag_ms = Some(value);
    }
    if let Some(value) = overrides.worker_saturation_permille {
        merged.worker_saturation_permille = Some(value.min(1_000));
    }
    merged
}

/// Resolve the requested theme preset. `String` error for the same reason as [`merge_svg_config`].
fn requested_theme_preset(overrides: &RuntimeInitConfig) -> Result<Option<ThemePreset>, String> {
    let effective_svg = overrides.effective_svg_overrides();
    let theme_name = effective_svg
        .theme
        .as_deref()
        .or(overrides.theme.as_deref());
    theme_name.map(parse_theme_preset).transpose()
}

fn parse_theme_preset(theme: &str) -> Result<ThemePreset, String> {
    theme.parse::<ThemePreset>().map_err(|err| {
        format!(
            "invalid theme '{theme}': {err}; expected one of default,mermaid,dark,forest,neutral,corporate,neon,pastel,high-contrast,monochrome,blueprint"
        )
    })
}

fn merge_renderer_kind(
    base: WebRendererKind,
    override_renderer: Option<WebRendererKind>,
) -> WebRendererKind {
    override_renderer.unwrap_or(base)
}

#[cfg(any(target_arch = "wasm32", test))]
#[must_use]
fn resolve_renderer(
    requested: WebRendererKind,
    webgpu_supported: bool,
    webgpu_implemented: bool,
) -> ResolvedRenderer {
    match requested {
        WebRendererKind::Canvas2d => ResolvedRenderer {
            requested,
            actual: WebRendererKind::Canvas2d,
            fallback_reason: None,
        },
        WebRendererKind::WebGpu if !webgpu_supported => ResolvedRenderer {
            requested,
            actual: WebRendererKind::Canvas2d,
            fallback_reason: Some("webgpu_unavailable"),
        },
        WebRendererKind::WebGpu if !webgpu_implemented => ResolvedRenderer {
            requested,
            actual: WebRendererKind::Canvas2d,
            fallback_reason: Some("webgpu_not_implemented"),
        },
        WebRendererKind::WebGpu => ResolvedRenderer {
            requested,
            actual: WebRendererKind::WebGpu,
            fallback_reason: None,
        },
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn canvas_font_size_px(font: &str) -> f64 {
    font.split_whitespace()
        // Font style and weight precede the size in CSS shorthand. Stop at the first
        // other token so a number inside a quoted family name cannot become the size.
        .find(|token| {
            !matches!(
                *token,
                "normal" | "italic" | "oblique" | "small-caps" | "bold" | "bolder" | "lighter"
            ) && !token
                .parse::<f64>()
                .is_ok_and(|weight| weight.is_finite() && (1.0..=1000.0).contains(&weight))
        })
        .and_then(|token| token.split('/').next())
        .and_then(|token| token.strip_suffix("px"))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(14.0)
}

fn apply_budget_svg_simplifications(
    config: &mut SvgRenderConfig,
    budget_broker: &MermaidBudgetLedger,
) {
    if budget_broker.should_simplify_render() {
        config.shadows = false;
    }
}

fn apply_degradation_to_svg(
    config: &mut SvgRenderConfig,
    degradation: &fm_core::MermaidDegradationPlan,
) {
    config.apply_degradation(degradation);
}

fn compute_wasm_degradation_plan(
    ir: &fm_core::MermaidDiagramIr,
    traced_layout: &TracedLayout,
    pressure: &fm_core::MermaidPressureReport,
) -> fm_core::MermaidDegradationPlan {
    let limits = fm_core::MermaidConfig::default();
    fm_core::compute_degradation_plan(&fm_core::DegradationContext {
        pressure_tier: pressure.tier,
        route_budget_exceeded: traced_layout.trace.guard.route_budget_exceeded,
        layout_budget_exceeded: traced_layout.trace.guard.iteration_budget_exceeded,
        time_budget_exceeded: traced_layout.trace.guard.time_budget_exceeded,
        node_limit_exceeded: ir.nodes.len() > limits.max_nodes,
        edge_limit_exceeded: ir.edges.len() > limits.max_edges,
    })
}

#[cfg(test)]
fn hit_test_layout_node(layout: &fm_layout::DiagramLayout, x: f64, y: f64) -> Option<&str> {
    if !(x.is_finite() && y.is_finite()) {
        return None;
    }

    let point = CgaPoint::new(x, y);
    layout.nodes.iter().find_map(|node| {
        let bounds = node.bounds;
        CgaRect::new(
            f64::from(bounds.x),
            f64::from(bounds.y),
            f64::from(bounds.width),
            f64::from(bounds.height),
        )
        .contains(&point)
        .then_some(node.node_id.as_str())
    })
}

#[cfg(test)]
fn hit_test_layout_edge(
    layout: &fm_layout::DiagramLayout,
    x: f64,
    y: f64,
    max_distance: f64,
) -> Option<usize> {
    if !(x.is_finite() && y.is_finite() && max_distance.is_finite() && max_distance >= 0.0) {
        return None;
    }

    let point = CgaPoint::new(x, y);
    let mut closest = None;
    for edge in &layout.edges {
        if edge.bundled {
            continue;
        }
        for points in edge.points.windows(2) {
            let [start, end] = points else {
                continue;
            };
            let segment = CgaLineSegment::new(
                CgaPoint::new(f64::from(start.x), f64::from(start.y)),
                CgaPoint::new(f64::from(end.x), f64::from(end.y)),
            );
            let distance = segment.distance_to_point(&point);
            let is_closer = match closest {
                None => true,
                Some((best_edge_index, best_distance)) => {
                    distance < best_distance
                        || (distance == best_distance && edge.edge_index < best_edge_index)
                }
            };
            if distance.is_finite() && distance <= max_distance && is_closer {
                closest = Some((edge.edge_index, distance));
            }
        }
    }
    closest.map(|(edge_index, _)| edge_index)
}

#[must_use]
#[cfg(any(not(target_arch = "wasm32"), test))]
pub fn render(input: &str) -> WasmRenderOutput {
    let runtime = read_runtime_config();
    let pressure = runtime.pressure.into_report();
    let mut budget_broker = MermaidBudgetLedger::new(&pressure);
    let parse_start = Instant::now();
    let parsed = parse_for_render(input, &runtime.mermaid);
    budget_broker.record_parse(
        parse_start
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX),
    );
    let layout_guardrails = LayoutGuardrails::from(&budget_broker);
    let layout_start = Instant::now();
    let layout_config = render_layout_config(&parsed.ir, &runtime.svg);
    let traced_layout = layout_diagram_traced_with_config_and_guardrails(
        &parsed.ir,
        fm_layout::LayoutAlgorithm::Auto,
        layout_config.clone(),
        layout_guardrails,
    );
    budget_broker.record_layout(
        layout_start
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX),
    );
    let mut guard = build_layout_guard_report_with_pressure(&parsed.ir, &traced_layout, pressure);
    #[cfg(any(not(target_arch = "wasm32"), test))]
    {
        let (_cx, observability) = mermaid_layout_guard_observability(
            "wasm.render",
            input,
            traced_layout.trace.dispatch.selected.as_str(),
            traced_layout.trace.guard.estimated_layout_time_ms.max(1) as u64,
        );
        guard.observability = observability;
    }
    let source_spans = collect_source_spans(&parsed.ir, &traced_layout.layout);
    let mut svg_config = runtime.svg;
    apply_budget_svg_simplifications(&mut svg_config, &budget_broker);
    apply_degradation_to_svg(&mut svg_config, &guard.degradation);
    let render_start = Instant::now();
    let svg = render_svg_with_layout(&parsed.ir, &traced_layout.layout, &svg_config);
    budget_broker.record_render(
        render_start
            .elapsed()
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX),
    );
    guard.budget_broker = budget_broker;
    let layout_decision_explanation = build_layout_decision_explanation(
        &parsed.ir,
        &traced_layout,
        guard.pressure.clone(),
        guard.budget_broker.total_budget_ms,
        guard.budget_broker.exhausted,
    );

    WasmRenderOutput {
        svg,
        detected_type: parsed.ir.diagram_type.as_str().to_string(),
        accessibility_summary: describe_diagram_with_layout(
            &parsed.ir,
            Some(&traced_layout.layout),
        ),
        trace_id: guard.observability.trace_id.to_string(),
        decision_id: guard.observability.decision_id.to_string(),
        policy_id: guard.observability.policy_id.to_string(),
        schema_version: guard.observability.schema_version.to_string(),
        guard,
        layout_decision_explanation,
        layout: LayoutRuntimeSummary::new(&traced_layout, &layout_config),
        source_spans,
        fnx_witness: build_wasm_fnx_witness(),
    }
}

/// Build FNX witness for WASM output.
#[cfg(any(not(target_arch = "wasm32"), test))]
fn build_wasm_fnx_witness() -> Option<WasmFnxWitness> {
    // FNX is not available in WASM builds (no fnx-integration feature)
    // This placeholder returns None; when FNX is available, it will be populated
    None
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen)]
pub fn init(config: Option<JsValue>) -> Result<(), JsValue> {
    let overrides: RuntimeInitConfig = parse_js_value_or_default(config);
    apply_runtime_init_config(&overrides).map_err(js_error)
}

fn apply_runtime_init_config(overrides: &RuntimeInitConfig) -> Result<(), String> {
    let current = read_runtime_config();
    let requested_theme = requested_theme_preset(overrides)?;
    let effective_svg = overrides.effective_svg_overrides();
    let theme_name = overrides
        .theme
        .as_deref()
        .or(effective_svg.theme.as_deref());
    let svg = merge_svg_config(&current.svg, &effective_svg, theme_name)?;
    let canvas_base = requested_theme.map_or_else(
        || current.canvas.clone(),
        |preset| apply_canvas_theme_preset(current.canvas.clone(), preset),
    );

    let next = RuntimeConfig {
        renderer: merge_renderer_kind(current.renderer, overrides.renderer),
        canvas: align_canvas_typography_with_svg(
            merge_canvas_config(&canvas_base, &overrides.canvas, effective_svg.padding),
            &svg,
        ),
        svg,
        pressure: merge_pressure_config(&current.pressure, &overrides.pressure),
        mermaid: overrides.mermaid_defaults(&current.mermaid),
    };

    write_runtime_config(next);
    Ok(())
}

/// Return the canonical, versioned Mermaid initialization-config schema.
///
/// Keeping this export alongside the native CLI endpoint means browser tooling can validate
/// configuration before it asks the renderer to initialize.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = configSchema))]
#[must_use]
pub fn config_schema_json() -> String {
    fm_core::mermaid_config_schema_json_pretty()
}

/// Strictly validate Mermaid initialization configuration JSON and return a serializable report.
///
/// Unlike the renderer's compatibility adapter, this rejects unknown nested keys so a typo cannot
/// silently become a default at a browser boundary.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = validateConfig))]
pub fn validate_config_json(config_json: &str) -> Result<String, JsValue> {
    let value: serde_json::Value = serde_json::from_str(config_json)
        .map_err(|error| js_error(format!("configuration input must be valid JSON: {error}")))?;
    serde_json::to_string(&fm_core::validate_mermaid_config_value(&value))
        .map_err(|error| js_error(format!("failed to serialize config validation: {error}")))
}

/// Strictly validate Mermaid initialization directives in source and return a serializable report.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = validateInitDirectives))]
pub fn validate_init_directives_js(source: &str) -> Result<String, JsValue> {
    serde_json::to_string(&fm_parser::validate_mermaid_init_directives(source)).map_err(|error| {
        js_error(format!(
            "failed to serialize init-directive validation: {error}"
        ))
    })
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(typescript_custom_section)]
const MERMAID_CONFIG_VALIDATION_TS: &str = r#"
/** Strict initialization-config validation result (schema 1.0.0). */
export interface MermaidConfigValidation {
  schemaVersion: "1.0.0";
  errors: Array<{ field: string; value: string; message: string }>;
}

/** Return the JSON Schema used by validateConfig. */
export function configSchema(): string;
/** Validate config JSON and return MermaidConfigValidation encoded as JSON. */
export function validateConfig(configJson: string): string;
/** Validate Mermaid init/constraints directives and return MermaidConfigValidation encoded as JSON. */
export function validateInitDirectives(source: string): string;
"#;

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = renderSvg))]
pub fn render_svg_js(input: &str, config: Option<JsValue>) -> Result<String, JsValue> {
    let prepared = prepare_svg_render(input, config)?;
    Ok(render_svg_with_layout(
        &prepared.parsed.ir,
        &prepared.traced_layout.layout,
        &prepared.svg_config,
    ))
}

/// The shared parse → configure → layout pipeline behind [`render_svg_js`] and
/// [`render_deck_js`] (bd-cb9oi). One extraction instead of two copies: the
/// budget broker and degradation plumbing must stay identical between the two
/// exports or their SVG outputs drift — the deck/renderSvg byte-parity test pins that.
struct PreparedSvgRender {
    parsed: fm_parser::ParseResult,
    svg_config: SvgRenderConfig,
    traced_layout: fm_layout::TracedLayout,
}

fn prepare_svg_render(input: &str, config: Option<JsValue>) -> Result<PreparedSvgRender, JsValue> {
    prepare_svg_render_with_overrides(input, &parse_js_value_or_default(config)).map_err(js_error)
}

fn prepare_svg_render_with_overrides(
    input: &str,
    overrides: &RuntimeInitConfig,
) -> Result<PreparedSvgRender, String> {
    prepare_svg_render_for_deck(input, overrides, None)
}

fn prepare_svg_render_for_deck(
    input: &str,
    overrides: &RuntimeInitConfig,
    host_deck: Option<&Value>,
) -> Result<PreparedSvgRender, String> {
    let (mut svg_config, pressure_report, mermaid) = with_runtime_config(|runtime| {
        let effective_svg = overrides.effective_svg_overrides();
        let theme_name = overrides
            .theme
            .as_deref()
            .or(effective_svg.theme.as_deref());
        let svg = merge_svg_config(&runtime.svg, &effective_svg, theme_name)?;
        let pressure = merge_pressure_config(&runtime.pressure, &overrides.pressure).into_report();
        Ok::<_, String>((svg, pressure, overrides.mermaid_defaults(&runtime.mermaid)))
    })?;

    let parsed = match host_deck {
        Some(deck) => fm_parser::parse_with_deck(input, &mermaid, deck),
        None => parse_for_render(input, &mermaid),
    };
    let budget_broker = MermaidBudgetLedger::new(&pressure_report);
    let traced_layout = layout_diagram_traced_with_config_and_guardrails(
        &parsed.ir,
        fm_layout::LayoutAlgorithm::Auto,
        render_layout_config(&parsed.ir, &svg_config),
        LayoutGuardrails::from(&budget_broker),
    );
    let degradation = compute_wasm_degradation_plan(&parsed.ir, &traced_layout, &pressure_report);
    apply_budget_svg_simplifications(&mut svg_config, &budget_broker);
    apply_degradation_to_svg(&mut svg_config, &degradation);

    Ok(PreparedSvgRender {
        parsed,
        svg_config,
        traced_layout,
    })
}

/// `renderDeck`'s structured result: the SVG, the deck manifest (or `null`), and every
/// deck-related diagnostic in the same serialized `Diagnostic` shape the `parse` export
/// emits — never bare strings, so hosts can underline a bad selector like any other finding.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmDeckOutput {
    pub svg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest: Option<fm_core::DeckManifest>,
    /// Acknowledges per-call deck input so adapters can detect engines that ignore it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_deck_applied: Option<bool>,
    pub warnings: Vec<fm_core::Diagnostic>,
}

/// Native-callable core of the `renderDeck` export — the same pattern as [`render`], so the
/// full behavior is unit-testable without a browser.
fn render_deck(input: &str, config: Option<JsValue>) -> Result<WasmDeckOutput, JsValue> {
    render_deck_with_overrides(input, &parse_js_value_or_default(config)).map_err(js_error)
}

fn render_deck_with_overrides(
    input: &str,
    overrides: &RuntimeInitConfig,
) -> Result<WasmDeckOutput, String> {
    if overrides
        .deck
        .as_ref()
        .is_some_and(|deck| !deck.is_object())
    {
        return Err("renderDeck config.deck must be an object".to_string());
    }
    let prepared = prepare_svg_render_for_deck(input, overrides, overrides.deck.as_ref())?;
    let (svg, manifest) = fm_render_svg::render_svg_with_deck(
        &prepared.parsed.ir,
        &prepared.traced_layout.layout,
        &prepared.svg_config,
    );
    let mut warnings: Vec<fm_core::Diagnostic> = prepared
        .parsed
        .ir
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.message.starts_with("deck:"))
        .cloned()
        .collect();
    // Host-side structural warnings (including clamping and truncated slides) have no
    // source position, but must still reach the caller alongside semantic diagnostics.
    warnings.extend(
        prepared
            .parsed
            .warnings
            .iter()
            .filter(|warning| warning.starts_with("Host deck:"))
            .map(|warning| {
                fm_core::Diagnostic::warning(warning.clone())
                    .with_category(fm_core::DiagnosticCategory::Parser)
            }),
    );
    for error in &prepared.parsed.ir.meta.init.errors {
        let message = error.to_string();
        if message.contains("deck") {
            warnings.push(
                fm_core::Diagnostic::warning(message)
                    .with_category(fm_core::DiagnosticCategory::Parser),
            );
        }
    }
    if manifest.is_none() && prepared.parsed.ir.deck.is_none() {
        // renderDeck is a strict superset of renderSvg: deckless input still renders, with
        // one structured pointer at why the manifest is null.
        warnings.push(
            fm_core::Diagnostic::warning(
                "deck: no %%{deck: …}%% directive in the input; manifest is null",
            )
            .with_category(fm_core::DiagnosticCategory::Semantic),
        );
    }
    Ok(WasmDeckOutput {
        svg,
        manifest,
        host_deck_applied: overrides.deck.as_ref().map(|_| true),
        warnings,
    })
}

/// Render a diagram AND its deck manifest from one parse + one layout (epic bd-z7g6k).
/// An optional `config.deck` object merges after source directives using the same grammar.
///
/// A strict superset of `renderSvg`: identical SVG bytes for identical input/config and
/// pressure, plus `manifest` (or `null` with a structured warning when the
/// source has no deck, the family is unsupported, or no slide resolves).
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = renderDeck))]
pub fn render_deck_js(input: &str, config: Option<JsValue>) -> Result<JsValue, JsValue> {
    to_js_value(&render_deck(input, config)?)
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(typescript_custom_section)]
const DECK_MANIFEST_TS: &'static str = r#"
/** A rectangle in SVG viewBox space (deck manifest schema 1.0.0). */
export interface DeckRect { x: number; y: number; width: number; height: number; }

export interface DeckManifestOptions {
  fitMargin: number; zoomMax: number; dimOpacity: number; autoAdvanceMs: number;
}

export interface DeckManifestNode {
  index: number; sourceId: string; elementId: string; step: number; tooltip?: string;
}

export interface DeckManifestEdge {
  index: number; elementId: string; step: number; touching: boolean;
}

export interface DeckManifestCluster {
  index: number; elementId: string; step: number; cameraContained: boolean;
}

export interface DeckManifestStep { step: number; elementIds: string[]; }

export interface DeckManifestSlide {
  id: string; title: string; caption?: string; notes?: string; bounds: DeckRect;
  fitMargin: number; zoomMax: number;
  nodes: DeckManifestNode[]; edges?: DeckManifestEdge[]; clusters?: DeckManifestCluster[];
  maxStep: number; steps?: DeckManifestStep[];
}

export interface DeckManifestOverview {
  enabled: boolean; title: string; caption?: string; tour: boolean;
}

/** One edge's endpoint node element ids — the live-edge join for morphing runtimes (1.1.0). */
export interface DeckEdgeEndpoints { fromElementId: string; toElementId: string; }

/** The renderer-agnostic presentation contract; additive-only within 1.x. */
export interface DeckManifest {
  schemaVersion: string; generator: string; diagramType: string; title?: string;
  viewBox: DeckRect; options: DeckManifestOptions; slides: DeckManifestSlide[];
  overview: DeckManifestOverview; nodeSlideIndex?: Record<string, string[]>;
  /** Home rect per laid-out node (viewBox space), whole diagram (1.1.0). */
  nodeGeometry?: Record<string, DeckRect>;
  /** Edge elementId -> endpoint node element ids (1.1.0). */
  edgeEndpoints?: Record<string, DeckEdgeEndpoints>;
}

/** renderDeck() result: svg + manifest (null when no deck) + structured deck diagnostics. */
export interface WasmDeckOutput {
  svg: string; manifest?: DeckManifest; warnings: unknown[]; hostDeckApplied?: true;
}
"#;

/// Prepare the WebGPU primitive plan for a diagram.
///
/// This is the WASM-side half of the WebGPU renderer: it runs the same parse and typography-aware
/// layout path as the SVG backend, then delegates primitive extraction to `fm-render-canvas`.
/// Device creation, buffer uploads and draw submission stay with the WebGPU device pass so this API
/// cannot grow a second renderer in JavaScript.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = planWebGpu))]
pub fn plan_webgpu_js(input: &str, config: Option<JsValue>) -> Result<JsValue, JsValue> {
    let planned = build_webgpu_plan(input, config).map_err(js_error)?;
    to_js_value(&WebGpuPlanSummary::from(&planned.plan))
}

/// One interactive node's clickable area, as a browser host receives it.
///
/// Mirrors `fm_render_canvas::HitRegion` rather than re-exporting it: the wasm boundary needs a
/// `Serialize` shape with camelCase keys, and the renderer type carries a `LayoutRect` that has no
/// business being part of this crate's published JSON contract.
///
/// `bounds` is `[x, y, width, height]` in LAYOUT coordinates — the same space `planWebGpu` reports
/// its bounds in, and the space the renderer draws in. The host applies the SAME viewport transform
/// it already uses for drawing. Baking one in here would assume a viewport this crate cannot see,
/// and the regions would drift from the picture the moment the user panned or zoomed.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WasmHitRegion {
    /// The author's node id — the same string the SVG backend puts in `data-id`.
    node_id: String,
    /// `[x, y, width, height]`, layout coordinates.
    bounds: [f32; 4],
    /// `click <id> href "url"`, when the author wrote one.
    href: Option<String>,
    /// `_self` / `_blank` / …, exactly as written. `null` means the author declared none, NOT that
    /// there is no target: a link defaults to `_blank`, and the host applies that default.
    link_target: Option<String>,
    /// `click <id> call fn()`.
    callback: Option<String>,
    /// The hover text.
    tooltip: Option<String>,
    /// Ordered actor-menu entries from sequence `link` / `links` directives.
    menu_links: Vec<fm_core::IrMenuLink>,
}

impl From<&fm_render_canvas::HitRegion> for WasmHitRegion {
    fn from(region: &fm_render_canvas::HitRegion) -> Self {
        Self {
            node_id: region.node_id.clone(),
            bounds: [
                region.bounds.x,
                region.bounds.y,
                region.bounds.width,
                region.bounds.height,
            ],
            href: region.href.clone(),
            link_target: region.link_target.clone(),
            callback: region.callback.clone(),
            tooltip: region.tooltip.clone(),
            menu_links: region.menu_links.clone(),
        }
    }
}

/// The clickable areas of a diagram, for a host driving a canvas or WebGPU surface.
///
/// SVG carries `click` in the document itself — a `title=` and, in link mode, an `<a href>` — so a
/// browser resolves a pointer against it with no help from us. A raster surface has no element to
/// hang an attribute on, so before this the whole `click` family was unreachable from every
/// non-SVG browser path: `renderWebGpuToRgba` returns pixels, and pixels cannot tell a host that
/// the box at (x, y) carries a URL.
///
/// The host owns the pointer. This returns WHERE each interactive node landed and WHAT the author
/// attached to it, once per render; hit-testing a point against those rectangles is a few lines of
/// JS and does not need to cross the wasm boundary on every `mousemove`.
///
/// Only nodes that actually carry an interaction are returned — a region per node would report the
/// whole diagram as clickable and push the filtering back onto the caller.
/// `enableLinks: false` or `linkMode: "off"` suppresses node URLs and targets, while tooltips,
/// callbacks and safe actor-menu entries follow SVG's policy. Inline and footnote modes return
/// sanitized URL metadata; the host controls activation or reference presentation.
///
/// # Errors
/// Returns a JS error when the runtime config cannot be resolved.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = hitRegions))]
pub fn hit_regions_js(input: &str, config: Option<JsValue>) -> Result<JsValue, JsValue> {
    let geometry = build_diagram_geometry(input, config).map_err(js_error)?;
    let regions = wasm_hit_regions(&geometry);
    to_js_value(&regions)
}

fn wasm_hit_regions(geometry: &DiagramGeometry) -> Vec<WasmHitRegion> {
    fm_render_canvas::hit_regions_with_link_mode(
        &geometry.ir,
        &geometry.layout,
        geometry.canvas.link_mode,
    )
    .iter()
    .map(WasmHitRegion::from)
    .collect()
}

/// Rasterise a diagram through the WebGPU device pass and return the RGBA pixels.
///
/// The half `planWebGpu` deliberately stopped short of. That call ends with primitive buffers and a
/// summary; this one acquires a device, builds every pipeline, draws all four families in ONE
/// submission, and reads the image back. It reuses `build_webgpu_plan`, so the parse, the
/// typography-aware layout and the primitive extraction are the same code the plan call runs —
/// there is no second pipeline here to drift from that one.
///
/// ASYNC, and it has to be: `requestAdapter`, `requestDevice` and `mapAsync` are all resolved by the
/// browser's event loop, so the blocking native helpers would hang a tab rather than fail. The
/// device layer shares one async implementation between this and the native path for exactly that
/// reason.
///
/// Returns raw `Rgba8Unorm` bytes, `width * height * 4`, which a caller hands to `ImageData` or
/// uploads as a texture. Returning pixels rather than drawing onto a passed-in canvas keeps this
/// callable from a worker, where there is no DOM canvas to draw onto.
///
/// # Errors
/// Returns the device or readback failure as a JS error.
#[cfg(all(target_arch = "wasm32", feature = "webgpu"))]
#[wasm_bindgen(js_name = renderWebGpuToRgba)]
pub async fn render_webgpu_to_rgba_js(
    input: String,
    width: u32,
    height: u32,
    config: Option<JsValue>,
) -> Result<js_sys::Uint8Array, JsValue> {
    if width == 0 || height == 0 {
        return Err(js_error("WebGPU render dimensions must be nonzero"));
    }
    let planned = build_webgpu_plan(&input, config).map_err(js_error)?;
    let coverage = if planned.plan.text_quads.is_empty() {
        None
    } else {
        Some(
            browser_glyph_atlas::rasterize(&planned.plan.glyph_atlas)
                .await
                .map_err(js_error)?,
        )
    };
    let pixels = render_webgpu_pixels(&planned.plan, coverage.as_deref(), width, height)
        .await
        .map_err(js_error)?;
    Ok(js_sys::Uint8Array::from(pixels.as_slice()))
}

/// Draw a planned diagram and return its pixels.
///
/// Split from the `wasm_bindgen` wrapper with a PLAIN STRING error for the same reason
/// `choose_canvas_target_result` was: `JsValue` is not constructible off wasm32, so a wrapper that
/// built one would abort the whole `--lib` test binary the moment a native test touched its error
/// path. This half is compiled and exercised on both targets.
///
/// # Errors
/// Returns a missing/invalid text atlas, invalid dimensions, or device/readback failure.
#[cfg(all(feature = "webgpu", any(test, target_arch = "wasm32")))]
pub(crate) async fn render_webgpu_pixels(
    plan: &GpuRenderPlan,
    coverage: Option<&[u8]>,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, String> {
    use fm_render_canvas::gpu_device::{
        DiagramPipelines, GlyphAtlasTexture, GpuDevice, render_diagram_async,
    };

    if width == 0 || height == 0 {
        return Err("WebGPU render dimensions must be nonzero".to_string());
    }
    let coverage = if plan.text_quads.is_empty() {
        None
    } else {
        let expected = browser_glyph_atlas::coverage_len(plan.glyph_atlas.texture_px)?;
        let coverage = coverage.ok_or("WebGPU text requires a rasterized glyph atlas")?;
        if coverage.len() != expected {
            return Err(format!(
                "WebGPU glyph atlas requires {expected} coverage bytes, received {}",
                coverage.len()
            ));
        }
        Some(coverage)
    };
    let gpu = GpuDevice::request().await.map_err(|e| e.to_string())?;
    let pipelines = DiagramPipelines::new(&gpu);
    let atlas = coverage.map(|pixels| GlyphAtlasTexture::new(&gpu, &plan.glyph_atlas, pixels));

    let image = render_diagram_async(&gpu, &pipelines, plan, atlas.as_ref(), width, height)
        .await
        .map_err(|e| e.to_string())?;
    Ok(image.rgba)
}

/// Acquire the browser's `GPUCanvasContext` for a canvas.
///
/// `web-sys` keeps the WebGPU DOM types behind unstable API flags, so this intentionally returns
/// the context as `JsValue`. The owner of the device passes receives the browser-native context
/// without a duplicate, unstable Rust binding layer.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen(js_name = acquireWebGpuCanvasContext)]
pub fn acquire_webgpu_canvas_context(
    canvas: web_sys::HtmlCanvasElement,
) -> Result<JsValue, JsValue> {
    if !browser_supports_webgpu() {
        return Err(js_error("WebGPU is unavailable in this browser"));
    }
    canvas
        .get_context("webgpu")
        .map_err(|error| js_error_with_value("failed to get WebGPU canvas context", error))?
        .map(JsValue::from)
        .ok_or_else(|| js_error("canvas WebGPU context is unavailable"))
}

/// Choose a render target from probed host capabilities (bd-2u0.6 item 3).
///
/// JSON text in and out, exactly like [`worker_handle_message_js`], so the same call works from the
/// main thread, from inside the worker, and from a native test — and so the DECISION HAS ONE
/// IMPLEMENTATION. A host that re-derived the ladder in JavaScript would drift from this one, and
/// the drift would show up only in degraded environments, which are precisely the ones nobody
/// tests in.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = chooseCanvasTarget))]
pub fn choose_canvas_target_js(capabilities_json: &str) -> Result<String, JsValue> {
    choose_canvas_target_result(capabilities_json).map_err(js_error)
}

/// The decision and the rejection, with a PLAIN STRING error so the host can run it.
///
/// ⚠️ SPLIT OUT BECAUSE THE TEST COULD NOT RUN. `JsValue` is not constructible off wasm32 —
/// `JsValue::from_str` panics with "function not implemented on non-wasm32 targets" — so the
/// wrapper's ERROR path aborted the whole `fm-wasm --lib` binary the moment a test fed it junk.
/// An aborted binary emits no `test result:` line and no `FAILED` line either, so the workspace
/// summary read "0 failed" while a target was dying; only the exit status and a lone
/// `error: test failed` line said otherwise.
///
/// The wrapper above is now a single `map_err`, which is a stronger version of what the test was
/// reaching for: pinning it against a re-derived expectation is unnecessary when the JS boundary
/// has nothing left to re-derive.
pub(crate) fn choose_canvas_target_result(capabilities_json: &str) -> Result<String, String> {
    let capabilities: HostCapabilities =
        serde_json::from_str(capabilities_json).map_err(|error| {
            format!(
                "invalid host capabilities: {error}; expected {{\"offscreenCanvas\":bool,\"worker\":bool,\"canvasTransferred\":bool}}"
            )
        })?;

    serde_json::to_string(&choose_canvas_target(capabilities))
        .map_err(|error| format!("failed to encode canvas target: {error}"))
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = detectType))]
pub fn detect_type_js(input: &str) -> Result<JsValue, JsValue> {
    let detected = detect_type_with_confidence(input);
    to_js_value(&detected)
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = parse))]
pub fn parse_js(input: &str) -> Result<JsValue, JsValue> {
    let parsed = parse(input);
    to_js_value(&parsed)
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = diagramLens))]
pub fn diagram_lens_js(input: &str) -> Result<JsValue, JsValue> {
    to_js_value(&build_parse_lens(input).bindings)
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = applyLensEdit))]
pub fn apply_lens_edit_js(
    input: &str,
    element_id: &str,
    replacement: &str,
) -> Result<JsValue, JsValue> {
    let edit = fm_core::MermaidLensEdit {
        element_id: element_id.to_string(),
        replacement: replacement.to_string(),
    };
    let result = apply_parse_lens_edit(input, &edit).map_err(|e| js_error(e.to_string()))?;
    to_js_value(&result.result)
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = parseLens))]
pub fn parse_lens_js(input: &str) -> Result<JsValue, JsValue> {
    to_js_value(&build_parse_lens(input))
}

/// Apply a complete edited IR through the semantic family lens and return fresh source bindings.
///
/// Unlike source-span replacement, this validates graph meaning before returning an edit. The
/// `edited_ir` object has the same shape as `parseLens(input).parsed.ir`.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = applyIrLensEdit))]
pub fn apply_ir_lens_edit_js(input: &str, edited_ir: JsValue) -> Result<JsValue, JsValue> {
    let edited: MermaidDiagramIr = serde_wasm_bindgen::from_value(edited_ir)
        .map_err(|error| js_error(format!("invalid edited diagram IR: {error}")))?;
    let response = apply_ir_lens_edit(input, &edited).map_err(js_error)?;
    to_js_value(&response)
}

/// One live render per worker, so a superseded typing update cannot publish over a newer one.
static WORKER_COORDINATOR: LazyLock<RwLock<WorkerRenderCoordinator>> =
    LazyLock::new(|| RwLock::new(WorkerRenderCoordinator::default()));

/// The worker entry point: hand it a [`WorkerRenderMessage`] as JSON, get a
/// [`WorkerRenderResponse`] as JSON, or `null` when the message needs no reply (a cancel, or an id
/// that is not the live request).
///
/// JSON text on both sides on purpose — a worker script can forward these straight through
/// `postMessage` with no `JsValue` dependency, which is what makes the same payload usable from the
/// main thread, a dedicated worker, and a native test.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = workerHandleMessage))]
pub fn worker_handle_message_js(message_json: &str) -> Result<Option<String>, JsValue> {
    let message: WorkerRenderMessage = serde_json::from_str(message_json).map_err(|error| {
        js_error(format!(
            "invalid worker message: {error}; expected {{\"kind\":\"render\",\"requestId\":N,\"input\":\"…\"}} or {{\"kind\":\"cancel\",\"requestId\":N}}"
        ))
    })?;

    // A poisoned lock must not wedge the worker for the rest of the session: the coordinator holds
    // only the live request id, so recovering the inner value keeps rendering possible.
    let mut coordinator = match WORKER_COORDINATOR.write() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let Some(response) = handle_worker_message(&mut coordinator, message) else {
        return Ok(None);
    };
    drop(coordinator);

    serde_json::to_string(&response)
        .map(Some)
        .map_err(|error| js_error(format!("failed to encode worker response: {error}")))
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = applyParseLensEdit))]
pub fn apply_parse_lens_edit_js(
    input: &str,
    element_id: &str,
    replacement: &str,
) -> Result<JsValue, JsValue> {
    let edit = fm_core::MermaidLensEdit {
        element_id: element_id.to_string(),
        replacement: replacement.to_string(),
    };
    let result = apply_parse_lens_edit(input, &edit).map_err(|e| js_error(e.to_string()))?;
    to_js_value(&result)
}

/// Delete an element addressed by the lens, and return the post-delete snapshot with it.
///
/// The companion to `applyParseLensEdit` for the case a replacement cannot express: an empty
/// replacement leaves the element's indentation and line terminator behind, stranding a blank line
/// per removed node. The returned snapshot is re-derived from the shortened source, because every
/// element id and span after the deletion has moved.
#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = applyParseLensDelete))]
pub fn apply_parse_lens_delete_js(input: &str, element_id: &str) -> Result<JsValue, JsValue> {
    let result = apply_parse_lens_delete(input, element_id).map_err(|e| js_error(e.to_string()))?;
    to_js_value(&result)
}

/// Insert a line after the line holding an element, matching that line's indentation and the
/// document's line ending, and return the post-insert snapshot with it.
#[cfg_attr(
    target_arch = "wasm32",
    wasm_bindgen(js_name = applyParseLensInsertLineAfter)
)]
pub fn apply_parse_lens_insert_line_after_js(
    input: &str,
    element_id: &str,
    text: &str,
) -> Result<JsValue, JsValue> {
    let result = apply_parse_lens_insert_line_after(input, element_id, text)
        .map_err(|e| js_error(e.to_string()))?;
    to_js_value(&result)
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen(js_name = describeDiagram))]
pub fn describe_diagram_js(input: &str) -> Result<String, JsValue> {
    let parsed = parse(input);
    let traced = layout_diagram_traced(&parsed.ir);
    Ok(fm_render_svg::describe_diagram_with_layout(
        &parsed.ir,
        Some(&traced.layout),
    ))
}

#[cfg(any(not(target_arch = "wasm32"), test))]
pub fn source_spans_js(input: &str) -> Result<JsValue, JsValue> {
    let parsed = parse(input);
    to_js_value(&source_map_records(parsed.ir.source_map()))
}

#[cfg(any(not(target_arch = "wasm32"), test))]
pub fn capability_matrix_js() -> Result<JsValue, JsValue> {
    // The MERGED matrix: fm-core claims plus fm-layout's algorithm claims, identical to
    // what the CLI prints and what evidence/capability_matrix.json pins.
    to_js_value(&fm_layout::full_capability_matrix())
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Clone)]
struct WebCanvas2dContext {
    width: u32,
    height: u32,
    context: web_sys::CanvasRenderingContext2d,
    current_font: String,
}

#[cfg(target_arch = "wasm32")]
impl WebCanvas2dContext {
    fn new(width: u32, height: u32, context: web_sys::CanvasRenderingContext2d) -> Self {
        Self {
            width,
            height,
            context,
            current_font: "14px sans-serif".to_string(),
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl Canvas2dContext for WebCanvas2dContext {
    fn width(&self) -> f64 {
        f64::from(self.width)
    }

    fn height(&self) -> f64 {
        f64::from(self.height)
    }

    fn save(&mut self) {
        self.context.save();
    }

    fn restore(&mut self) {
        self.context.restore();
    }

    fn set_fill_style(&mut self, color: &str) {
        self.context.set_fill_style_str(color);
    }

    fn set_stroke_style(&mut self, color: &str) {
        self.context.set_stroke_style_str(color);
    }

    fn set_line_width(&mut self, width: f64) {
        self.context.set_line_width(width);
    }

    fn set_line_cap(&mut self, cap: LineCap) {
        self.context.set_line_cap(cap.as_str());
    }

    fn set_line_join(&mut self, join: LineJoin) {
        self.context.set_line_join(join.as_str());
    }

    fn set_line_dash(&mut self, pattern: &[f64]) {
        let array = js_sys::Array::new();
        for value in pattern {
            array.push(&JsValue::from_f64(*value));
        }
        let _ = self.context.set_line_dash(&array);
    }

    fn set_global_alpha(&mut self, alpha: f64) {
        self.context.set_global_alpha(alpha);
    }

    fn set_font(&mut self, font: &str) {
        self.current_font = font.to_string();
        self.context.set_font(font);
    }

    fn set_text_align(&mut self, align: TextAlign) {
        self.context.set_text_align(align.as_str());
    }

    fn set_text_baseline(&mut self, baseline: TextBaseline) {
        self.context.set_text_baseline(baseline.as_str());
    }

    fn begin_path(&mut self) {
        self.context.begin_path();
    }

    fn close_path(&mut self) {
        self.context.close_path();
    }

    fn move_to(&mut self, x: f64, y: f64) {
        self.context.move_to(x, y);
    }

    fn line_to(&mut self, x: f64, y: f64) {
        self.context.line_to(x, y);
    }

    fn quadratic_curve_to(&mut self, cpx: f64, cpy: f64, x: f64, y: f64) {
        self.context.quadratic_curve_to(cpx, cpy, x, y);
    }

    fn bezier_curve_to(&mut self, cp1x: f64, cp1y: f64, cp2x: f64, cp2y: f64, x: f64, y: f64) {
        self.context.bezier_curve_to(cp1x, cp1y, cp2x, cp2y, x, y);
    }

    fn arc(&mut self, x: f64, y: f64, radius: f64, start_angle: f64, end_angle: f64) {
        let _ = self.context.arc(x, y, radius, start_angle, end_angle);
    }

    fn arc_to(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, radius: f64) {
        let _ = self.context.arc_to(x1, y1, x2, y2, radius);
    }

    fn rect(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.context.rect(x, y, width, height);
    }

    fn fill(&mut self) {
        self.context.fill();
    }

    fn stroke(&mut self) {
        self.context.stroke();
    }

    fn fill_rect(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.context.fill_rect(x, y, width, height);
    }

    fn stroke_rect(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.context.stroke_rect(x, y, width, height);
    }

    fn clear_rect(&mut self, x: f64, y: f64, width: f64, height: f64) {
        self.context.clear_rect(x, y, width, height);
    }

    fn fill_text(&mut self, text: &str, x: f64, y: f64) {
        let _ = self.context.fill_text(text, x, y);
    }

    fn stroke_text(&mut self, text: &str, x: f64, y: f64) {
        let _ = self.context.stroke_text(text, x, y);
    }

    fn measure_text(&self, text: &str) -> TextMetrics {
        if let Ok(metrics) = self.context.measure_text(text) {
            TextMetrics {
                width: metrics.width(),
                height: canvas_font_size_px(&self.current_font),
            }
        } else {
            let font_size = canvas_font_size_px(&self.current_font);
            TextMetrics {
                width: text.chars().count() as f64 * (font_size * 0.57),
                height: font_size,
            }
        }
    }

    fn set_transform(&mut self, a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) {
        let _ = self.context.set_transform(a, b, c, d, e, f);
    }

    fn reset_transform(&mut self) {
        let _ = self.context.reset_transform();
    }

    fn translate(&mut self, x: f64, y: f64) {
        let _ = self.context.translate(x, y);
    }

    fn scale(&mut self, x: f64, y: f64) {
        let _ = self.context.scale(x, y);
    }

    fn rotate(&mut self, angle: f64) {
        let _ = self.context.rotate(angle);
    }

    fn clip(&mut self) {
        self.context.clip();
    }

    fn set_shadow_blur(&mut self, blur: f64) {
        self.context.set_shadow_blur(blur);
    }

    fn set_shadow_color(&mut self, color: &str) {
        self.context.set_shadow_color(color);
    }

    fn set_shadow_offset(&mut self, x: f64, y: f64) {
        self.context.set_shadow_offset_x(x);
        self.context.set_shadow_offset_y(y);
    }
}

#[cfg(target_arch = "wasm32")]
fn browser_supports_webgpu() -> bool {
    let global = js_sys::global();
    let Ok(navigator) = js_sys::Reflect::get(&global, &JsValue::from_str("navigator")) else {
        return false;
    };
    let Ok(gpu) = js_sys::Reflect::get(&navigator, &JsValue::from_str("gpu")) else {
        return false;
    };
    !(gpu.is_null() || gpu.is_undefined())
}

#[cfg(any(target_arch = "wasm32", test))]
fn parse_navigation_direction(
    direction: &str,
) -> Result<fm_render_canvas::NavigationDirection, String> {
    match direction.trim().to_ascii_lowercase().as_str() {
        "up" | "arrowup" => Ok(fm_render_canvas::NavigationDirection::Up),
        "down" | "arrowdown" => Ok(fm_render_canvas::NavigationDirection::Down),
        "left" | "arrowleft" => Ok(fm_render_canvas::NavigationDirection::Left),
        "right" | "arrowright" => Ok(fm_render_canvas::NavigationDirection::Right),
        other => Err(format!(
            "unsupported navigation direction '{other}'; expected 'up', 'down', 'left', or 'right'"
        )),
    }
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
/// A retained Canvas renderer with initialization defaults captured at construction.
/// Successful per-render overrides become this instance's defaults; later global `init` calls
/// affect new renderers, while source directives apply only to the current diagram.
pub struct Diagram {
    canvas: Option<web_sys::HtmlCanvasElement>,
    offscreen_canvas: Option<web_sys::OffscreenCanvas>,
    canvas_width: u32,
    canvas_height: u32,
    context: web_sys::CanvasRenderingContext2d,
    renderer: WebRendererKind,
    svg_config: SvgRenderConfig,
    canvas_config: CanvasRenderConfig,
    pressure_config: MermaidWasmPressureSignals,
    mermaid_config: Value,
    layout_engine: fm_layout::IncrementalLayoutEngine,
    session: fm_render_canvas::CanvasSession,
    destroyed: bool,
}

#[cfg(target_arch = "wasm32")]
impl Diagram {
    fn ensure_alive(&self) -> Result<(), JsValue> {
        if self.destroyed {
            return Err(js_error("diagram has been destroyed"));
        }
        Ok(())
    }

    fn from_canvas_context(
        canvas: Option<web_sys::HtmlCanvasElement>,
        offscreen_canvas: Option<web_sys::OffscreenCanvas>,
        canvas_width: u32,
        canvas_height: u32,
        context: web_sys::CanvasRenderingContext2d,
        config: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        let overrides: RuntimeInitConfig = parse_js_value_or_default(config);
        let runtime = read_runtime_config();
        let requested_theme = requested_theme_preset(&overrides).map_err(js_error)?;
        let effective_svg = overrides.effective_svg_overrides();
        let theme_name = overrides
            .theme
            .as_deref()
            .or(effective_svg.theme.as_deref());
        let svg_config =
            merge_svg_config(&runtime.svg, &effective_svg, theme_name).map_err(js_error)?;
        let canvas_base = requested_theme
            .map(|preset| apply_canvas_theme_preset(runtime.canvas.clone(), preset))
            .unwrap_or_else(|| runtime.canvas.clone());
        let canvas_config = align_canvas_typography_with_svg(
            merge_canvas_config(&canvas_base, &overrides.canvas, effective_svg.padding),
            &svg_config,
        );
        let pressure_config = merge_pressure_config(&runtime.pressure, &overrides.pressure);
        let renderer = merge_renderer_kind(runtime.renderer, overrides.renderer);

        Ok(Self {
            canvas,
            offscreen_canvas,
            canvas_width,
            canvas_height,
            context,
            renderer,
            svg_config,
            canvas_config,
            pressure_config,
            mermaid_config: overrides.mermaid_defaults(&runtime.mermaid),
            layout_engine: fm_layout::IncrementalLayoutEngine::default(),
            session: fm_render_canvas::CanvasSession::default(),
            destroyed: false,
        })
    }
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
impl Diagram {
    #[wasm_bindgen(constructor)]
    pub fn new(
        canvas: web_sys::HtmlCanvasElement,
        config: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        let context_value = canvas
            .get_context("2d")
            .map_err(|err| js_error_with_value("failed to get 2d context", err))?;
        let context = context_value
            .ok_or_else(|| js_error("canvas 2d context is unavailable"))?
            .dyn_into::<web_sys::CanvasRenderingContext2d>()
            .map_err(|_| js_error("failed to cast context to CanvasRenderingContext2d"))?;
        let canvas_width = canvas.width();
        let canvas_height = canvas.height();
        Self::from_canvas_context(
            Some(canvas),
            None,
            canvas_width,
            canvas_height,
            context,
            config,
        )
    }

    /// Creates a renderer for an `OffscreenCanvas` transferred to a worker.
    ///
    /// The offscreen 2D context implements the same CanvasRenderingContext2D
    /// method surface used by `Canvas2dContext`; it is stored structurally so
    /// the renderer can share the normal Canvas2D path without main-thread DOM
    /// access. Event registration remains unavailable because an offscreen
    /// canvas is not an `EventTarget`.
    #[wasm_bindgen(js_name = fromOffscreenCanvas)]
    pub fn from_offscreen_canvas(
        canvas: web_sys::OffscreenCanvas,
        config: Option<JsValue>,
    ) -> Result<Self, JsValue> {
        let canvas_width = canvas.width();
        let canvas_height = canvas.height();
        let context_value = canvas
            .get_context("2d")
            .map_err(|err| js_error_with_value("failed to get offscreen 2d context", err))?;
        let context = context_value
            .ok_or_else(|| js_error("offscreen canvas 2d context is unavailable"))?
            .unchecked_into::<web_sys::CanvasRenderingContext2d>();
        Self::from_canvas_context(
            None,
            Some(canvas),
            canvas_width,
            canvas_height,
            context,
            config,
        )
    }

    pub fn render(&mut self, input: &str, config: Option<JsValue>) -> Result<JsValue, JsValue> {
        self.ensure_alive()?;
        self.sync_canvas_size();
        if self.canvas_width == 0 || self.canvas_height == 0 {
            return Err(js_error(
                "canvas backing store must have nonzero dimensions",
            ));
        }

        let overrides: RuntimeInitConfig = parse_js_value_or_default(config);
        let requested_theme = requested_theme_preset(&overrides).map_err(js_error)?;
        let effective_svg = overrides.effective_svg_overrides();
        let theme_name = overrides
            .theme
            .as_deref()
            .or(effective_svg.theme.as_deref());
        let next_svg =
            merge_svg_config(&self.svg_config, &effective_svg, theme_name).map_err(js_error)?;
        let next_pressure = merge_pressure_config(&self.pressure_config, &overrides.pressure);
        let pressure_report = next_pressure.into_report();
        let mut budget_broker = MermaidBudgetLedger::new(&pressure_report);
        let canvas_base = requested_theme.map_or_else(
            || self.canvas_config.clone(),
            |preset| apply_canvas_theme_preset(self.canvas_config.clone(), preset),
        );
        let next_canvas = align_canvas_typography_with_svg(
            merge_canvas_config(&canvas_base, &overrides.canvas, effective_svg.padding),
            &next_svg,
        );
        let next_renderer = merge_renderer_kind(self.renderer, overrides.renderer);
        let next_mermaid = overrides.mermaid_defaults(&self.mermaid_config);
        let parse_start = Instant::now();
        let parsed = parse_for_render(input, &next_mermaid);
        let effective_canvas =
            resolve_canvas_source_theme(next_canvas.clone(), &next_svg, &parsed.ir);
        budget_broker.record_parse(
            parse_start
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        );
        let layout_guardrails = LayoutGuardrails::from(&budget_broker);
        let layout_start = Instant::now();
        let layout_config = render_layout_config(&parsed.ir, &next_svg);
        let traced_layout = self
            .layout_engine
            .layout_diagram_traced_with_config_and_guardrails(
                &parsed.ir,
                fm_layout::LayoutAlgorithm::Auto,
                layout_config.clone(),
                layout_guardrails,
            );
        budget_broker.record_layout(
            layout_start
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        );
        let renderer = resolve_renderer(
            next_renderer,
            browser_supports_webgpu(),
            WEBGPU_RENDERER_IMPLEMENTED,
        );
        let guard = WasmGuardSummary::from_layout(&traced_layout, &pressure_report);
        let layout_decision_explanation = build_layout_decision_explanation(
            &parsed.ir,
            &traced_layout,
            pressure_report.clone(),
            budget_broker.total_budget_ms,
            budget_broker.exhausted,
        );
        let render_start = Instant::now();
        let canvas_result = match renderer.actual {
            WebRendererKind::Canvas2d => {
                // Drawing and subsequent interaction share the exact same matched pair.
                self.session.set_diagram(
                    parsed.ir,
                    Arc::clone(&traced_layout.layout),
                    effective_canvas,
                );
                self.redraw_canvas()
                    .ok_or_else(|| js_error("canvas backing store must have nonzero dimensions"))?
            }
            WebRendererKind::WebGpu => {
                return Err(js_error(
                    "internal error: WebGPU renderer was selected without an implementation",
                ));
            }
        };
        budget_broker.record_render(
            render_start
                .elapsed()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX),
        );

        self.renderer = next_renderer;
        self.svg_config = next_svg;
        self.canvas_config = next_canvas;
        self.pressure_config = next_pressure;
        self.mermaid_config = next_mermaid;

        let output = DiagramRenderOutput::new(
            &traced_layout,
            &layout_config,
            renderer.summary(),
            guard,
            layout_decision_explanation,
            &canvas_result,
        );
        to_js_value(&output)
    }

    /// Return the topmost node below a backing-store-pixel pointer, if any.
    /// Uses the actual draw viewport, including fit, padding and origin normalization.
    /// Resizing invalidates picking until redraw; this query never parses or lays out source.
    #[wasm_bindgen(js_name = hitTestNode)]
    pub fn hit_test_node(&mut self, x: f64, y: f64) -> Result<Option<String>, JsValue> {
        self.ensure_alive()?;
        let size = self.sync_canvas_size();
        Ok(self.session.hit_test_node(x, y, size).map(str::to_owned))
    }

    /// Return the nearest rendered edge within a backing-store-pixel tolerance.
    /// Shares the draw viewport with node picking and excludes bundled-away paths.
    #[wasm_bindgen(js_name = hitTestEdge)]
    pub fn hit_test_edge(
        &mut self,
        x: f64,
        y: f64,
        max_distance: f64,
    ) -> Result<Option<usize>, JsValue> {
        self.ensure_alive()?;
        let size = self.sync_canvas_size();
        Ok(self.session.hit_test_edge(x, y, max_distance, size))
    }

    /// Return the currently selected node ID from the interactive [`fm_render_canvas::CanvasSession`] (`bd-g7sx9`).
    #[wasm_bindgen(js_name = selectedNodeId)]
    pub fn selected_node_id(&self) -> Result<Option<String>, JsValue> {
        self.ensure_alive()?;
        Ok(self.session.selected_node_id().map(str::to_owned))
    }

    #[wasm_bindgen(js_name = setTheme)]
    /// Change the retained theme. The next redraw uses newly routed edges when the theme
    /// changes their default routing, while preserving selection and source-local overrides.
    pub fn set_theme(&mut self, theme: &str) -> Result<(), JsValue> {
        self.ensure_alive()?;
        let preset = parse_theme_preset(theme).map_err(js_error)?;
        let overrides = SvgConfigOverrides {
            theme: Some(theme.to_string()),
            ..SvgConfigOverrides::default()
        };
        let next_svg = merge_svg_config(&self.svg_config, &overrides, None).map_err(js_error)?;
        let next_canvas = align_canvas_typography_with_svg(
            apply_canvas_theme_preset(self.canvas_config.clone(), preset),
            &next_svg,
        );
        update_canvas_session_theme(
            &mut self.session,
            &mut self.layout_engine,
            &self.svg_config,
            &next_svg,
            &next_canvas,
            self.pressure_config,
        );
        self.svg_config = next_svg;
        self.canvas_config = next_canvas;
        Ok(())
    }

    pub fn on(&self, event: &str, callback: &js_sys::Function) -> Result<(), JsValue> {
        self.ensure_alive()?;
        self.canvas
            .as_ref()
            .ok_or_else(|| js_error("offscreen canvas does not support DOM event listeners"))?
            .add_event_listener_with_callback(event, callback)
            .map_err(|err| js_error_with_value("failed to register canvas event listener", err))
    }

    pub fn destroy(&mut self) {
        if self.destroyed {
            return;
        }
        self.sync_canvas_size();
        self.context.clear_rect(
            0.0,
            0.0,
            f64::from(self.canvas_width),
            f64::from(self.canvas_height),
        );
        self.session.clear();
        self.layout_engine = fm_layout::IncrementalLayoutEngine::default();
        self.destroyed = true;
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
pub struct Diagram;

#[cfg(not(target_arch = "wasm32"))]
impl Diagram {
    pub fn new(_canvas: JsValue, _config: Option<JsValue>) -> Result<Self, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn render(&mut self, _input: &str, _config: Option<JsValue>) -> Result<JsValue, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn hit_test_node(&self, _x: f64, _y: f64) -> Result<Option<String>, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn hit_test_interaction(&self, _x: f64, _y: f64) -> Result<JsValue, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn hit_test_edge(
        &self,
        _x: f64,
        _y: f64,
        _max_distance: f64,
    ) -> Result<Option<usize>, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn selected_node_id(&self) -> Result<Option<String>, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn select_node(&mut self, _node_id: &str) -> Result<bool, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn select_at(&mut self, _x: f64, _y: f64) -> Result<bool, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn navigate_selection(&mut self, _direction: &str) -> Result<bool, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn clear_selection(&mut self) -> Result<bool, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn redraw(&mut self) -> Result<bool, JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn set_theme(&mut self, _theme: &str) -> Result<(), JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn on(&self, _event: &str, _callback: JsValue) -> Result<(), JsValue> {
        Err(js_error("Diagram is only available on wasm32 targets"))
    }

    pub fn destroy(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::{
        CanvasConfigOverrides, DiagramLens, DiagramLensError, LayoutRuntimeSummary,
        PressureConfigOverrides, RuntimeConfig, RuntimeInitConfig, SvgConfigOverrides, ThemePreset,
        WasmHitRegion, WebGpuPlanSummary, WebRendererKind, WorkerRenderAction,
        WorkerRenderCoordinator, WorkerRenderMessage, WorkerRenderRequest, WorkerRenderResponse,
        align_canvas_typography_with_svg, apply_budget_svg_simplifications,
        apply_canvas_theme_preset, apply_ir_lens_edit, apply_runtime_init_config,
        build_diagram_geometry, build_diagram_geometry_with_overrides, build_webgpu_plan,
        canvas_font_size_px, collect_source_spans, config_schema_json, handle_worker_message,
        hit_test_layout_edge, hit_test_layout_node, merge_canvas_config, merge_pressure_config,
        merge_renderer_kind, merge_svg_config, parse_theme_preset,
        prepare_svg_render_with_overrides, read_runtime_config, render, render_deck, render_svg_js,
        render_worker_request, requested_theme_preset, resolve_canvas_source_theme,
        resolve_renderer, validate_config_json, validate_init_directives_js, write_runtime_config,
    };
    use fm_core::{
        MermaidBudgetLedger, MermaidGuardReport, MermaidLensBinding, MermaidLensEdit,
        MermaidLensEditResult, MermaidLensError, MermaidPressureTier, MermaidWasmPressureSignals,
    };
    use fm_layout::{
        IncrementalLayoutEngine, LayoutAlgorithm, LayoutConfig, LayoutGuardrails,
        layout_diagram_traced,
    };
    use fm_parser::{
        apply_parse_lens_delete, apply_parse_lens_edit, apply_parse_lens_insert_line_after,
        build_parse_lens, parse,
    };
    use fm_render_canvas::{CanvasRenderConfig, GpuTextSource};
    use fm_render_svg::{SvgRenderConfig, describe_diagram_with_layout};
    use sha2::{Digest, Sha256};
    use std::{
        fmt::Write as _,
        fs,
        path::{Path, PathBuf},
    };

    #[test]
    fn config_schema_and_validation_exports_reject_a_nested_typo() {
        let schema: serde_json::Value =
            serde_json::from_str(&config_schema_json()).expect("config schema export must be JSON");
        assert_eq!(schema["additionalProperties"], false);

        let report: serde_json::Value = serde_json::from_str(
            &validate_config_json(r#"{"flowchart":{"nodeSpacng":24}}"#)
                .expect("well-formed config JSON must return a validation report"),
        )
        .expect("validation report must be JSON");
        assert_eq!(report["schemaVersion"], "1.0.0");
        assert!(report["errors"].as_array().is_some_and(|errors| {
            errors
                .iter()
                .any(|error| error["field"] == "flowchart.nodeSpacng")
        }));
    }

    #[test]
    fn directive_validation_export_rejects_an_unknown_nested_key() {
        let report: serde_json::Value = serde_json::from_str(
            &validate_init_directives_js(
                "%%{init: { flowchart: { nodeSpacng: 24 } }}%%\nflowchart LR\nA --> B",
            )
            .expect("directive validation must return JSON"),
        )
        .expect("directive validation report must be JSON");

        assert!(report["errors"].as_array().is_some_and(|errors| {
            errors
                .iter()
                .any(|error| error["field"] == "init[1].flowchart.nodeSpacng")
        }));
    }

    #[cfg(feature = "webgpu")]
    use fm_render_canvas::gpu_device::{
        GpuDevice, InstanceDraw, InstancePass, node_instance_bytes, render_instances,
    };
    #[cfg(feature = "webgpu")]
    use fm_render_canvas::gpu_pipeline::node_pipeline;

    fn collect_source_files(directory: &Path, inputs: &mut Vec<PathBuf>) {
        let entries = fs::read_dir(directory)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", directory.display()));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|error| {
                    panic!(
                        "failed to read an entry in {}: {error}",
                        directory.display()
                    )
                })
                .path();
            if path.is_dir() {
                collect_source_files(&path, inputs);
            } else if path.is_file() {
                inputs.push(path);
            }
        }
    }

    fn source_input_sha256() -> String {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("fm-wasm must live under <workspace>/crates/fm-wasm");
        let mut inputs: Vec<PathBuf> = [
            ".cargo/config.toml",
            "Cargo.lock",
            "Cargo.toml",
            "build-wasm.sh",
            "evidence/capability_matrix.json",
            "rust-toolchain.toml",
        ]
        .into_iter()
        .map(|relative| root.join(relative))
        .collect();

        for crate_name in [
            "fm-core",
            "fm-layout",
            "fm-parser",
            "fm-render-canvas",
            "fm-render-svg",
            "fm-wasm",
        ] {
            let crate_dir = root.join("crates").join(crate_name);
            inputs.push(crate_dir.join("Cargo.toml"));
            collect_source_files(&crate_dir.join("src"), &mut inputs);
        }
        inputs.sort();

        let mut hasher = Sha256::new();
        for path in inputs {
            let relative = path
                .strip_prefix(root)
                .expect("source input must be inside the workspace");
            let mut data = fs::read(&path)
                .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()));
            if relative == Path::new("crates/fm-wasm/src/lib.rs") {
                const TEST_MODULE_MARKER: &[u8] = b"\n#[cfg(test)]\nmod tests {";
                let marker_position = data
                    .windows(TEST_MODULE_MARKER.len())
                    .position(|window| window == TEST_MODULE_MARKER)
                    .expect("fm-wasm test-module marker must remain present");
                data.truncate(marker_position);
            }

            let relative = relative.to_string_lossy().replace('\\', "/");
            hasher.update(relative.as_bytes());
            hasher.update([0]);
            hasher.update(
                u64::try_from(data.len())
                    .expect("source input length must fit in u64")
                    .to_le_bytes(),
            );
            hasher.update(&data);
        }

        let digest = hasher.finalize();
        let mut encoded = String::with_capacity(64);
        for byte in digest {
            write!(&mut encoded, "{byte:02x}").expect("writing to a String cannot fail");
        }
        encoded
    }

    fn assert_package_source_matches_current_inputs() {
        let package_metadata: serde_json::Value =
            serde_json::from_str(include_str!("../../../pkg/package.json"))
                .expect("pkg/package.json must contain valid JSON");
        let packaged_source_sha256 = package_metadata
            .get("frankenmermaidSourceSha256")
            .and_then(serde_json::Value::as_str)
            .expect("pkg/package.json must record frankenmermaidSourceSha256");
        let current_source_sha256 = source_input_sha256();
        assert_eq!(
            packaged_source_sha256, current_source_sha256,
            "the committed WASM package was built from different source inputs; run the canonical \
             build-wasm.sh before updating any artifact or render digest"
        );
    }

    #[test]
    fn committed_wasm_package_records_current_source_inputs() {
        assert_package_source_matches_current_inputs();
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct WasmDiagramLens {
        bindings: Vec<MermaidLensBinding>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct WasmLensEditResponse {
        result: MermaidLensEditResult,
        bindings: Vec<MermaidLensBinding>,
    }

    fn build_diagram_lens(input: &str) -> WasmDiagramLens {
        WasmDiagramLens {
            bindings: build_parse_lens(input).bindings,
        }
    }

    fn build_lens_edit_response(
        input: &str,
        element_id: &str,
        replacement: &str,
    ) -> Result<WasmLensEditResponse, MermaidLensError> {
        let result = apply_parse_lens_edit(
            input,
            &MermaidLensEdit {
                element_id: element_id.to_string(),
                replacement: replacement.to_string(),
            },
        )?;
        Ok(WasmLensEditResponse {
            bindings: result.snapshot.bindings,
            result: result.result,
        })
    }

    fn describe_diagram_js(input: &str) -> String {
        let parsed = parse(input);
        let traced = layout_diagram_traced(&parsed.ir);
        describe_diagram_with_layout(&parsed.ir, Some(&traced.layout))
    }

    #[test]
    fn wasm_diagram_lens_and_describe_diagram_helpers_roundtrip() {
        let source = "flowchart LR\nA[Start] --> B[End]";
        let lens = build_diagram_lens(source);
        assert!(!lens.bindings.is_empty());
        let first_id = lens.bindings[0].element_id.clone();
        let edited = build_lens_edit_response(source, &first_id, "Begin")
            .expect("lens edit on first node binding should succeed");
        assert!(edited.result.updated_source.contains("Begin"));
        assert!(!edited.bindings.is_empty());

        let description = describe_diagram_js(source);
        assert!(description.contains("Key relationships"));
    }

    #[test]
    fn render_returns_svg_and_type() {
        let output = render("flowchart LR\nA-->B");
        assert!(output.svg.starts_with("<svg"));
        assert_eq!(output.detected_type, "flowchart");
        assert!(output.accessibility_summary.contains("Key relationships"));
        assert!(!output.trace_id.is_empty());
        assert!(!output.decision_id.is_empty());
        assert_eq!(output.policy_id, "fm.layout.guard@v1");
        assert_eq!(output.schema_version, "1.0.0");
        assert!(output.guard.budget_broker.total_budget_ms > 0);
        assert_eq!(
            output.guard.layout_selected_algorithm.as_deref(),
            Some("sugiyama")
        );
        assert_eq!(output.guard.guard_reason.as_deref(), Some("within_budget"));
        assert_eq!(output.guard.pressure.tier, MermaidPressureTier::Unknown);
        assert_eq!(
            output
                .layout_decision_explanation
                .level_0_traffic_light
                .status,
            fm_core::MermaidDecisionTrafficLight::Green
        );
        assert!(
            output
                .layout_decision_explanation
                .level_1_plain_english
                .summary
                .contains("sugiyama")
        );
        assert_eq!(output.layout.cycle_strategy, "greedy");
        assert_eq!(output.layout.node_count, 2);
        assert_eq!(output.layout.edge_count, 1);
        assert!(output.source_spans.iter().any(|span| span.kind == "node"));
        assert!(output.source_spans.iter().any(|span| span.kind == "edge"));
    }

    #[test]
    fn cga_hit_testing_uses_rendered_node_bounds_and_rejects_invalid_coordinates() {
        let parsed = parse("flowchart LR\nA-->B");
        let traced = layout_diagram_traced(&parsed.ir);
        let hit = traced
            .layout
            .nodes
            .iter()
            .find(|node| node.node_id == "A")
            .and_then(|node| {
                let center = node.bounds.center();
                hit_test_layout_node(&traced.layout, f64::from(center.x), f64::from(center.y))
            });

        assert_eq!(hit, Some("A"));
        assert_eq!(hit_test_layout_node(&traced.layout, f64::NAN, 0.0), None);
        assert_eq!(
            hit_test_layout_node(&traced.layout, -10_000.0, -10_000.0),
            None
        );
    }

    #[test]
    fn cga_edge_hit_testing_selects_rendered_segments_and_rejects_invalid_tolerance() {
        let parsed = parse("flowchart LR\nA-->B");
        let traced = layout_diagram_traced(&parsed.ir);
        let expected_hit = traced.layout.edges.iter().find_map(|edge| {
            (!edge.bundled)
                .then(|| edge.points.first().zip(edge.points.get(1)))
                .flatten()
                .map(|(start, end)| {
                    (
                        edge.edge_index,
                        (
                            (f64::from(start.x) + f64::from(end.x)) / 2.0,
                            (f64::from(start.y) + f64::from(end.y)) / 2.0,
                        ),
                    )
                })
        });

        assert!(expected_hit.is_some());
        assert_eq!(
            expected_hit.and_then(|(edge_index, (x, y))| {
                hit_test_layout_edge(&traced.layout, x, y, 0.01).map(|hit| (edge_index, hit))
            }),
            expected_hit.map(|(edge_index, _)| (edge_index, edge_index))
        );
        assert_eq!(
            hit_test_layout_edge(&traced.layout, f64::NAN, 0.0, 1.0),
            None
        );
        assert_eq!(hit_test_layout_edge(&traced.layout, 0.0, 0.0, -1.0), None);
    }

    #[test]
    fn cga_edge_hit_testing_breaks_equal_distance_ties_by_edge_index() -> Result<(), &'static str> {
        let parsed = parse("flowchart LR\nA-->B");
        let traced = layout_diagram_traced(&parsed.ir);
        // `TracedLayout::layout` is an `Arc<DiagramLayout>`, so take an owned copy to mutate.
        let mut layout = (*traced.layout).clone();
        let first_edge = layout
            .edges
            .first()
            .cloned()
            .ok_or("single-edge flowchart must produce a rendered path")?;
        // Read the segment before `first_edge` is moved into `duplicate`.
        let midpoint = {
            let (start, end) = first_edge
                .points
                .first()
                .zip(first_edge.points.get(1))
                .ok_or("rendered path must contain a segment")?;
            (
                (f64::from(start.x) + f64::from(end.x)) / 2.0,
                (f64::from(start.y) + f64::from(end.y)) / 2.0,
            )
        };
        let expected_edge_index = first_edge.edge_index;

        let mut duplicate = first_edge;
        duplicate.edge_index = expected_edge_index + 1;
        layout.edges.push(duplicate);
        layout.edges.reverse();

        assert_eq!(
            hit_test_layout_edge(&layout, midpoint.0, midpoint.1, 0.01),
            Some(expected_edge_index)
        );
        Ok(())
    }

    #[test]
    #[ignore = "manual short release A/B"]
    fn wasm_dead_budget_ledger_clone_perf_ab() {
        use std::hint::black_box;
        use std::time::Instant;

        const ITERATIONS: usize = 16_384;
        const ROUNDS: usize = 9;

        #[inline(never)]
        fn finish_render_guard(
            mut guard: MermaidGuardReport,
            mut budget_broker: MermaidBudgetLedger,
        ) -> MermaidGuardReport {
            black_box((&guard.degradation, budget_broker.should_simplify_render()));
            budget_broker.record_render(7);
            guard.budget_broker = budget_broker;
            guard
        }

        #[inline(never)]
        fn baseline(
            mut guard: MermaidGuardReport,
            budget_broker: MermaidBudgetLedger,
        ) -> MermaidGuardReport {
            guard.budget_broker = budget_broker.clone();
            finish_render_guard(guard, budget_broker)
        }

        #[inline(never)]
        fn candidate(
            guard: MermaidGuardReport,
            budget_broker: MermaidBudgetLedger,
        ) -> MermaidGuardReport {
            finish_render_guard(guard, budget_broker)
        }

        fn measure(
            guard: &MermaidGuardReport,
            budget_broker: &MermaidBudgetLedger,
            run: fn(MermaidGuardReport, MermaidBudgetLedger) -> MermaidGuardReport,
        ) -> (u128, u64) {
            let mut checksum = 0_u64;
            let started = Instant::now();
            for iteration in 0..ITERATIONS {
                let final_guard = run(guard.clone(), budget_broker.clone());
                checksum = checksum
                    .wrapping_mul(0x100_0000_01b3)
                    .wrapping_add(final_guard.budget_broker.events.len() as u64)
                    .wrapping_add(final_guard.budget_broker.remaining_total_ms)
                    .wrapping_add(iteration as u64);
                black_box(final_guard);
            }
            (started.elapsed().as_nanos(), checksum)
        }

        let pressure = MermaidWasmPressureSignals::default().into_report();
        let mut budget_broker = MermaidBudgetLedger::new(&pressure);
        budget_broker.record_parse(5);
        budget_broker.record_layout(30);
        let mut guard = MermaidGuardReport {
            pressure,
            ..MermaidGuardReport::default()
        };
        guard.degradation.hide_labels = true;

        let baseline_output = baseline(guard.clone(), budget_broker.clone());
        let candidate_output = candidate(guard.clone(), budget_broker.clone());
        assert_eq!(candidate_output, baseline_output);
        assert_eq!(candidate_output.budget_broker.events.len(), 12);

        let mut baseline_ns = Vec::with_capacity(ROUNDS);
        let mut candidate_ns = Vec::with_capacity(ROUNDS);
        for round in 0..ROUNDS {
            let (baseline_result, candidate_result) = if round % 2 == 0 {
                (
                    measure(&guard, &budget_broker, baseline),
                    measure(&guard, &budget_broker, candidate),
                )
            } else {
                let candidate_result = measure(&guard, &budget_broker, candidate);
                let baseline_result = measure(&guard, &budget_broker, baseline);
                (baseline_result, candidate_result)
            };
            assert_eq!(baseline_result.1, candidate_result.1);
            baseline_ns.push(baseline_result.0);
            candidate_ns.push(candidate_result.0);
        }

        baseline_ns.sort_unstable();
        candidate_ns.sort_unstable();
        let baseline_median_ns = baseline_ns[ROUNDS / 2];
        let candidate_median_ns = candidate_ns[ROUNDS / 2];
        let improvement_pct = (baseline_median_ns as f64 - candidate_median_ns as f64) * 100.0
            / baseline_median_ns as f64;

        println!(
            "PERF wasm_dead_budget_ledger_clone baseline_median_ns={baseline_median_ns} candidate_median_ns={candidate_median_ns} improvement_pct={improvement_pct:.3} parity=exact rounds={ROUNDS} iterations={ITERATIONS} checksum={}",
            baseline_output.budget_broker.events.len()
        );
    }

    #[test]
    fn layout_runtime_summary_marks_memoized_reuse_as_incremental() {
        let parsed = parse("flowchart LR\nA-->B");
        let mut engine = IncrementalLayoutEngine::default();
        let config = LayoutConfig::default();
        let guardrails = LayoutGuardrails::default();

        let _warm = engine.layout_diagram_traced_with_config_and_guardrails(
            &parsed.ir,
            LayoutAlgorithm::Auto,
            config.clone(),
            guardrails,
        );
        let traced = engine.layout_diagram_traced_with_config_and_guardrails(
            &parsed.ir,
            LayoutAlgorithm::Auto,
            config.clone(),
            guardrails,
        );

        assert!(traced.trace.incremental.cache_hit);
        assert_eq!(traced.trace.incremental.query_type, "layout_memoized_reuse");

        let summary = LayoutRuntimeSummary::new(&traced, &config);
        assert!(
            summary.incremental,
            "memoized reuse should count as incremental fast path"
        );
    }

    #[test]
    fn build_parse_lens_reports_format_complement_and_bindings() {
        let lens = build_parse_lens("%% comment\nflowchart LR\nA[Alpha] --> B[Beta]\n");

        assert_eq!(lens.parsed.format_complement.comments.len(), 1);
        assert!(!lens.bindings.is_empty());
    }

    #[test]
    fn collect_source_spans_reports_node_edge_and_cluster_records() {
        let parsed = parse("flowchart TD\nsubgraph Cluster\nA-->B\nend\n");
        let traced = layout_diagram_traced(&parsed.ir);
        let spans = collect_source_spans(&parsed.ir, &traced.layout);
        assert!(spans.iter().any(|span| span.kind == "node"));
        assert!(spans.iter().any(|span| span.kind == "edge"));
        assert!(spans.iter().any(|span| span.kind == "cluster"));
    }

    #[test]
    fn merge_svg_config_applies_theme_override() {
        let base = SvgRenderConfig::default();
        let overrides = SvgConfigOverrides {
            theme: Some("dark".to_string()),
            ..SvgConfigOverrides::default()
        };
        let merged = merge_svg_config(&base, &overrides, None).expect("theme should parse");
        assert_eq!(merged.theme, ThemePreset::Dark);
    }

    #[test]
    fn merge_svg_config_rejects_invalid_numeric_overrides_by_ignoring_them() {
        let base = SvgRenderConfig::default();
        for font_size in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let overrides = SvgConfigOverrides {
                font_size: Some(font_size),
                padding: Some(-1.0),
                rounded_corners: Some(f32::INFINITY),
                ..SvgConfigOverrides::default()
            };

            let merged = merge_svg_config(&base, &overrides, None).expect("merge should succeed");

            assert_eq!(merged, base, "invalid font size {font_size}");
        }
    }

    #[test]
    fn merge_svg_config_preserves_font_calibration_across_resizes() {
        let mut base = SvgRenderConfig::default();
        for (font_size, expected_width) in [(30.0, 15.0), (11.0, 5.5), (22.0, 11.0), (15.0, 7.5)] {
            let overrides = SvgConfigOverrides {
                font_size: Some(font_size),
                ..Default::default()
            };
            let merged = merge_svg_config(&base, &overrides, None).expect("valid font size");
            assert_eq!(merged.font_size, font_size);
            assert_eq!(merged.avg_char_width, expected_width);
            base = merged;
        }
        assert_eq!(
            merge_svg_config(&base, &SvgConfigOverrides::default(), None).unwrap(),
            base,
            "omitting a font override must preserve the existing calibration"
        );
    }

    #[test]
    fn merge_svg_config_preserves_custom_font_calibration() {
        let mut base = SvgRenderConfig {
            font_size: 28.0,
            avg_char_width: 18.0,
            ..Default::default()
        };
        for (font_size, expected_width) in [(28.0, 18.0), (14.0, 9.0), (42.0, 27.0), (28.0, 18.0)] {
            let overrides = SvgConfigOverrides {
                font_size: Some(font_size),
                ..Default::default()
            };
            let merged = merge_svg_config(&base, &overrides, None).expect("valid font size");
            assert_eq!(merged.font_size, font_size);
            assert_eq!(merged.avg_char_width, expected_width);
            base = merged;
        }
    }

    #[test]
    fn merge_svg_config_ignores_font_sizes_with_unrepresentable_metrics() {
        for (base, font_size) in [
            (
                SvgRenderConfig {
                    font_size: 1.0,
                    avg_char_width: 2.0,
                    ..Default::default()
                },
                f32::MAX,
            ),
            (SvgRenderConfig::default(), f32::from_bits(1)),
        ] {
            let overrides = SvgConfigOverrides {
                font_size: Some(font_size),
                ..Default::default()
            };
            let merged = merge_svg_config(&base, &overrides, None).expect("merge should succeed");
            assert_eq!(merged, base, "font metrics must remain finite and positive");
        }
    }

    #[test]
    fn browser_detail_overrides_preserve_labels_unless_explicitly_disabled() {
        let base = RuntimeConfig::default().svg;
        assert!(base.preserve_labels);
        for (name, expected) in [
            ("auto", fm_core::MermaidTier::Auto),
            ("compact", fm_core::MermaidTier::Compact),
            ("normal", fm_core::MermaidTier::Normal),
            ("RICH", fm_core::MermaidTier::Rich),
        ] {
            let overrides = SvgConfigOverrides {
                detail_tier: Some(name.to_string()),
                ..Default::default()
            };
            let merged = merge_svg_config(&base, &overrides, None).expect("valid detail tier");
            assert_eq!(merged.detail_tier, expected);
            assert!(merged.preserve_labels);
        }
        let abbreviated = SvgConfigOverrides {
            detail_tier: Some("compact".to_string()),
            preserve_labels: Some(false),
            ..Default::default()
        };
        let merged = merge_svg_config(&base, &abbreviated, None).expect("explicit overview");
        assert_eq!(merged.detail_tier, fm_core::MermaidTier::Compact);
        assert!(!merged.preserve_labels);
        let invalid = SvgConfigOverrides {
            detail_tier: Some("missing".to_string()),
            ..Default::default()
        };
        assert_eq!(
            merge_svg_config(&base, &invalid, None).expect_err("invalid tier must fail"),
            "invalid detail tier 'missing': expected auto, compact, normal, or rich"
        );
    }

    #[test]
    fn apply_canvas_theme_preset_updates_canvas_colors() {
        let base = CanvasRenderConfig::default();
        let themed = apply_canvas_theme_preset(base, ThemePreset::Dark);

        assert_eq!(themed.node_fill, "#1e293b");
        assert_eq!(themed.node_stroke, "#64748b");
        assert_eq!(themed.edge_stroke, "#94a3b8");
        assert_eq!(themed.label_color, "#f8fafc");
        assert_eq!(themed.background.as_deref(), Some("#0f172a"));
        assert_eq!(
            themed.accents,
            fm_render_svg::ThemeColors::from_preset(ThemePreset::Dark).accents
        );
    }

    #[test]
    fn source_theme_reaches_raster_palette_with_the_same_precedence_as_svg() {
        let svg = SvgRenderConfig {
            theme: ThemePreset::Forest,
            ..Default::default()
        };
        let base = align_canvas_typography_with_svg(
            apply_canvas_theme_preset(CanvasRenderConfig::default(), svg.theme),
            &svg,
        );
        for preset in [
            ThemePreset::Default,
            ThemePreset::Mermaid,
            ThemePreset::Dark,
            ThemePreset::Forest,
            ThemePreset::Neutral,
            ThemePreset::Corporate,
            ThemePreset::Neon,
            ThemePreset::Pastel,
            ThemePreset::HighContrast,
            ThemePreset::Monochrome,
            ThemePreset::Blueprint,
        ] {
            let parsed = parse(&format!(
                "%%{{init: {{'theme':'{}'}}}}%%\nflowchart LR\n A[Start] --> B[Finish]",
                preset.as_str()
            ));
            assert_eq!(
                parsed.ir.meta.theme_overrides.theme.as_deref(),
                Some(preset.as_str())
            );
            let resolved = resolve_canvas_source_theme(base.clone(), &svg, &parsed.ir);
            let expected = fm_render_svg::ThemeColors::from_preset(preset);
            assert_eq!(
                resolved.background.as_deref(),
                Some(expected.background.as_str())
            );
            assert_eq!(resolved.node_fill, expected.node_fill);
            assert_eq!(resolved.node_stroke, expected.node_stroke);
            assert_eq!(resolved.edge_stroke, expected.edge);
            assert_eq!(resolved.cluster_fill, expected.cluster_fill);
            assert_eq!(resolved.cluster_stroke, expected.cluster_stroke);
            assert_eq!(resolved.label_color, expected.text);
            assert_eq!(resolved.accents, expected.accents);
            assert_eq!(
                resolved.semantic_colors,
                matches!(preset, ThemePreset::Default | ThemePreset::Dark)
            );
        }
        assert_eq!(
            base.node_fill,
            fm_render_svg::ThemeColors::from_preset(ThemePreset::Forest).node_fill
        );
    }

    #[test]
    fn source_palette_variables_override_the_named_theme_without_enabling_disabled_roles() {
        let parsed = parse(
            "%%{init: {'theme':'dark','themeVariables': {'background':'transparent',\
             'primaryColor':'#224466','primaryTextColor':'#ffffff',\
             'lineColor':'url(https://example.com/image.svg)'}}}%%\nflowchart LR\n A{Choice} --> B[Result]",
        );
        let svg = SvgRenderConfig {
            semantic_colors: false,
            ..Default::default()
        };
        let base = apply_canvas_theme_preset(CanvasRenderConfig::default(), svg.theme);
        let resolved = resolve_canvas_source_theme(base, &svg, &parsed.ir);
        assert_eq!(resolved.background.as_deref(), Some("transparent"));
        assert_eq!(resolved.node_fill, "#224466");
        assert_eq!(resolved.label_color, "#ffffff");
        assert_eq!(
            resolved.edge_stroke,
            fm_render_svg::ThemeColors::from_preset(ThemePreset::Dark).edge
        );
        assert!(!resolved.semantic_colors);
    }

    #[test]
    fn raster_geometry_applies_source_theme_without_changing_the_next_diagram() {
        let _serial = config_guard();
        let baseline = build_diagram_geometry("flowchart LR\n A[Plain] --> B[Next]", None).unwrap();
        let themed = build_diagram_geometry(
            "%%{init: {'theme':'dark','themeVariables': {'primaryColor':'#123456'}}}%%\n\
             flowchart LR\n A[Source theme] --> B[Preview]",
            None,
        )
        .unwrap();
        assert_eq!(themed.canvas.background.as_deref(), Some("#0f172a"));
        assert_eq!(themed.canvas.node_fill, "#123456");
        assert_eq!(themed.canvas.label_color, "#f8fafc");
        let mut context = fm_render_canvas::MockCanvas2dContext::new(800.0, 600.0);
        fm_render_canvas::render_to_canvas_with_layout(
            &themed.ir,
            &themed.layout,
            &mut context,
            &themed.canvas,
        );
        assert!(context.operations().windows(2).any(|pair| matches!(pair,
            [fm_render_canvas::DrawOperation::SetFillStyle(color), fm_render_canvas::DrawOperation::FillRect(0.0, 0.0, 800.0, 600.0)]
            if color == "#0f172a"
        )));
        let next = build_diagram_geometry("flowchart LR\n A[Plain] --> B[Next]", None).unwrap();
        assert_eq!(next.canvas.background, baseline.canvas.background);
        assert_eq!(next.canvas.node_fill, baseline.canvas.node_fill);
        assert_eq!(next.canvas.label_color, baseline.canvas.label_color);
    }

    #[test]
    fn mermaid_runtime_options_change_svg_worker_and_canvas_geometry_and_paint() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let source = "flowchart\n A[Alpha] --> B[Beta]\n A --> C[Gamma]";
        let baseline = build_diagram_geometry(source, None).unwrap();
        let config = serde_json::json!({
            "flowchart": {"direction": "LR", "nodeSpacing": 160, "rankSpacing": 220},
            "themeVariables": {"primaryColor": "#f08080", "background": "#102030"},
            "fontSize": 24,
            "semanticColors": false
        });
        let overrides: RuntimeInitConfig = serde_json::from_value(config.clone()).unwrap();
        let prepared = prepare_svg_render_with_overrides(source, &overrides).unwrap();
        let geometry = build_diagram_geometry_with_overrides(source, &overrides).unwrap();
        let bounds = |id| {
            geometry
                .layout
                .nodes
                .iter()
                .find(|node| node.node_id == id)
                .unwrap()
                .bounds
        };
        let (a, b, c) = (bounds("A"), bounds("B"), bounds("C"));
        assert!(b.x - (a.x + a.width) >= 219.9);
        assert!(c.x - (a.x + a.width) >= 219.9);
        let (upper, lower) = if b.y < c.y { (b, c) } else { (c, b) };
        assert!(lower.y - (upper.y + upper.height) >= 159.9);
        assert!(a.width > baseline.layout.nodes[0].bounds.width);
        assert_eq!(geometry.layout.nodes, prepared.traced_layout.layout.nodes);
        assert_eq!(geometry.ir.source_map(), baseline.ir.source_map());

        let svg = fm_render_svg::render_svg_with_layout(
            &prepared.parsed.ir,
            &prepared.traced_layout.layout,
            &prepared.svg_config,
        );
        assert!(svg.contains("#f08080"));
        assert!(svg.contains("#102030"));
        assert!(svg.contains("font-size=\"24\""));
        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 80,
            input: source.into(),
            config_json: Some(config.to_string()),
        });
        let WorkerRenderResponse::Completed {
            svg: worker_svg, ..
        } = response
        else {
            panic!("configured worker render failed: {response:?}");
        };
        assert_eq!(worker_svg, svg);

        let mut canvas = fm_render_canvas::MockCanvas2dContext::new(1000.0, 800.0);
        fm_render_canvas::render_to_canvas_with_layout(
            &geometry.ir,
            &geometry.layout,
            &mut canvas,
            &geometry.canvas,
        );
        assert!(canvas.operations().iter().any(|op| matches!(op,
            fm_render_canvas::DrawOperation::SetFillStyle(color) if color == "#f08080"
        )));
        assert!(canvas.operations().iter().any(|op| matches!(op,
            fm_render_canvas::DrawOperation::SetFont(font) if font.contains("24px")
        )));
        assert_eq!(geometry.canvas.background.as_deref(), Some("#102030"));
        let next = build_diagram_geometry(source, None).unwrap();
        assert_eq!(next.layout.nodes, baseline.layout.nodes);
        assert_eq!(next.canvas.node_fill, baseline.canvas.node_fill);
    }

    /// Exercise the public pipelines with per-call options and with the same options retained
    /// by init. Comparing output and routed points catches defaults that a config-only test misses.
    fn assert_browser_surface_parity(
        source: &str,
        config: &serde_json::Value,
    ) -> Vec<Vec<(f32, f32)>> {
        write_runtime_config(RuntimeConfig::default());
        let overrides: RuntimeInitConfig = serde_json::from_value(config.clone()).unwrap();
        let prepared = prepare_svg_render_with_overrides(source, &overrides).unwrap();
        let geometry = build_diagram_geometry_with_overrides(source, &overrides).unwrap();
        assert_eq!(geometry.layout.nodes, prepared.traced_layout.layout.nodes);
        assert_eq!(geometry.layout.edges, prepared.traced_layout.layout.edges);
        assert_eq!(
            geometry.layout.clusters,
            prepared.traced_layout.layout.clusters
        );
        let expected = fm_render_svg::render_svg_with_layout(
            &prepared.parsed.ir,
            &prepared.traced_layout.layout,
            &prepared.svg_config,
        );
        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 81,
            input: source.to_string(),
            config_json: Some(config.to_string()),
        });
        let WorkerRenderResponse::Completed { svg, .. } = response else {
            panic!("configured worker render failed: {response:?}");
        };
        assert_eq!(svg, expected);
        assert_eq!(
            super::render_deck_with_overrides(source, &overrides)
                .unwrap()
                .svg,
            expected
        );

        apply_runtime_init_config(&overrides).unwrap();
        assert_eq!(render(source).svg, expected);
        assert_eq!(render_svg_js(source, None).unwrap(), expected);
        assert_eq!(render_deck(source, None).unwrap().svg, expected);
        let retained_geometry = build_diagram_geometry(source, None).unwrap();
        assert_eq!(retained_geometry.layout.nodes, geometry.layout.nodes);
        assert_eq!(retained_geometry.layout.edges, geometry.layout.edges);

        let scene =
            fm_layout::build_render_scene(&prepared.parsed.ir, &prepared.traced_layout.layout);
        let expected_plan = fm_render_canvas::GpuRenderPlan::from_layout_and_scene_with_config(
            &prepared.parsed.ir,
            &prepared.traced_layout.layout,
            &scene,
            &geometry.canvas,
        );
        let planned = build_webgpu_plan(source, None).unwrap();
        let segments = |plan: &fm_render_canvas::GpuRenderPlan| {
            plan.edge_segments
                .iter()
                .map(|segment| (segment.edge_index, segment.from, segment.to, segment.color))
                .collect::<Vec<_>>()
        };
        assert_eq!(segments(&planned.plan), segments(&expected_plan));
        let regions = |layout: &fm_layout::DiagramLayout| {
            fm_render_canvas::hit_regions_with_link_mode(
                &prepared.parsed.ir,
                layout,
                geometry.canvas.link_mode,
            )
            .iter()
            .map(WasmHitRegion::from)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            regions(&geometry.layout),
            regions(&prepared.traced_layout.layout)
        );

        // Diagram::render keeps this engine across edits. Its default resolution must match
        // the exported geometry both on a fresh layout and on a cache hit.
        let runtime = read_runtime_config();
        let layout_config = super::render_layout_config(&prepared.parsed.ir, &runtime.svg);
        let broker = MermaidBudgetLedger::new(&runtime.pressure.into_report());
        let mut engine = IncrementalLayoutEngine::default();
        for cached in [false, true] {
            let retained = engine.layout_diagram_traced_with_config_and_guardrails(
                &prepared.parsed.ir,
                LayoutAlgorithm::Auto,
                layout_config.clone(),
                LayoutGuardrails::from(&broker),
            );
            assert_eq!(retained.trace.incremental.cache_hit, cached);
            assert_eq!(retained.trace.guard, prepared.traced_layout.trace.guard);
            assert_eq!(retained.layout.nodes, geometry.layout.nodes);
            assert_eq!(retained.layout.edges, geometry.layout.edges);
        }
        geometry
            .layout
            .edges
            .iter()
            .map(|edge| edge.points.iter().map(|point| (point.x, point.y)).collect())
            .collect()
    }

    #[test]
    fn browser_surfaces_share_theme_routing_and_source_precedence() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let graph = "flowchart TB\n A[Start] --> B[Left]\n A --> C[Right]\n\
                     B --> D[Finish]\n C --> D\n click C \"https://example.com\" \"Details\"\n";
        let mut routes = Vec::new();
        for (host_theme, directive) in [
            ("default", ""),
            ("mermaid", ""),
            ("default", "%%{init: {theme: 'mermaid'}}%%\n"),
            ("mermaid", "%%{init: {theme: 'dark'}}%%\n"),
            ("default", "---\nconfig:\n  theme: mermaid\n---\n"),
        ] {
            let config = serde_json::json!({
                "theme": host_theme,
                "fontSize": 24,
                "pressure": {"frameBudgetMs": 200, "frameTimeMs": 0}
            });
            routes.push(assert_browser_surface_parity(
                &format!("{directive}{graph}"),
                &config,
            ));
        }
        assert_ne!(
            routes[0], routes[1],
            "fixture must distinguish orthogonal and curved routing"
        );
        assert_eq!(
            routes[1], routes[2],
            "source Mermaid theme must select curved routes"
        );
        assert_eq!(
            routes[0], routes[3],
            "source non-Mermaid theme must replace curved defaults"
        );
        assert_eq!(
            routes[1], routes[4],
            "front matter must use the same theme precedence"
        );
    }

    #[test]
    fn retained_theme_updates_match_fresh_geometry_and_preserve_selection() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let graph = "flowchart TB\n A[Start] --> B[Left]\n A --> C[Right]\n\
                     B --> D[Finish]\n C --> D\n";
        for (directive, next_theme, reroutes) in [
            ("", "mermaid", true),
            ("", "dark", false),
            ("%%{init: {theme: 'mermaid'}}%%\n", "dark", false),
            ("%%{init: {theme: 'dark'}}%%\n", "mermaid", false),
        ] {
            let source = format!("{directive}{graph}");
            let runtime = RuntimeConfig::default();
            write_runtime_config(runtime.clone());
            let parsed = parse(&source);
            let broker = MermaidBudgetLedger::new(&runtime.pressure.into_report());
            let mut engine = IncrementalLayoutEngine::default();
            let initial = engine.layout_diagram_traced_with_config_and_guardrails(
                &parsed.ir,
                LayoutAlgorithm::Auto,
                super::render_layout_config(&parsed.ir, &runtime.svg),
                LayoutGuardrails::from(&broker),
            );
            let original_engine = engine.clone();
            let mut session = fm_render_canvas::CanvasSession::default();
            session.set_diagram(
                parsed.ir.clone(),
                std::sync::Arc::clone(&initial.layout),
                resolve_canvas_source_theme(runtime.canvas.clone(), &runtime.svg, &parsed.ir),
            );
            assert!(session.select_node("C"));
            session
                .redraw(&mut fm_render_canvas::MockCanvas2dContext::new(
                    800.0, 600.0,
                ))
                .unwrap();
            assert!(session.last_result([800.0, 600.0]).is_some());

            let next_svg = merge_svg_config(
                &runtime.svg,
                &SvgConfigOverrides {
                    theme: Some(next_theme.to_string()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
            let next_canvas = align_canvas_typography_with_svg(
                apply_canvas_theme_preset(runtime.canvas.clone(), next_svg.theme),
                &next_svg,
            );
            super::update_canvas_session_theme(
                &mut session,
                &mut engine,
                &runtime.svg,
                &next_svg,
                &next_canvas,
                runtime.pressure,
            );
            assert_eq!(session.selected_node_id(), Some("C"));
            assert!(session.last_result([800.0, 600.0]).is_none());
            if !reroutes {
                assert_eq!(engine, original_engine, "palette changes must not relayout");
            }

            let overrides: RuntimeInitConfig =
                serde_json::from_value(serde_json::json!({"theme": next_theme})).unwrap();
            let expected = build_diagram_geometry_with_overrides(&source, &overrides).unwrap();
            if reroutes {
                assert_ne!(initial.layout.edges, expected.layout.edges);
            } else {
                assert_eq!(initial.layout.edges, expected.layout.edges);
            }
            let selected = expected
                .layout
                .nodes
                .iter()
                .find(|node| node.node_id == "C")
                .unwrap()
                .bounds;
            let mut reference = fm_render_canvas::CanvasSession::default();
            reference.set_diagram(
                expected.ir,
                std::sync::Arc::new(expected.layout),
                expected.canvas,
            );
            assert!(reference.select_node("C"));
            let mut expected_context = fm_render_canvas::MockCanvas2dContext::new(800.0, 600.0);
            reference.redraw(&mut expected_context).unwrap();
            let mut actual_context = fm_render_canvas::MockCanvas2dContext::new(800.0, 600.0);
            let viewport = session.redraw(&mut actual_context).unwrap().viewport;
            assert_eq!(actual_context.operations(), expected_context.operations());
            let (x, y) = viewport.diagram_to_canvas(
                f64::from(selected.x + selected.width * 0.5),
                f64::from(selected.y + selected.height * 0.5),
            );
            assert_eq!(session.hit_test_node(x, y, [800.0, 600.0]), Some("C"));
        }
    }

    #[test]
    fn browser_surfaces_preserve_authored_curves_over_theme_defaults() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let graph = "flowchart TB\n A --> B\n A --> C\n B --> D\n C --> D\n";
        for curve in ["linear", "basis", "step"] {
            let source = format!("%%{{init: {{flowchart: {{curve: '{curve}'}}}}}}%%\n{graph}");
            assert!(parse(&source).ir.meta.edge_routing.is_some());
            let defaults =
                assert_browser_surface_parity(&source, &serde_json::json!({"theme": "default"}));
            let mermaid =
                assert_browser_surface_parity(&source, &serde_json::json!({"theme": "mermaid"}));
            assert_eq!(
                defaults, mermaid,
                "authored {curve} must override both theme defaults"
            );
        }
    }

    #[test]
    fn browser_surfaces_share_pressure_layout_and_svg_degradation() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        for pressure in [
            serde_json::json!({}),
            serde_json::json!({"frameBudgetMs": 200, "frameTimeMs": 0}),
            serde_json::json!({"frameBudgetMs": 16, "frameTimeMs": 64, "workerSaturationPermille": 1000}),
        ] {
            let config = serde_json::json!({"theme": "mermaid", "pressure": pressure});
            assert_browser_surface_parity(ISSUE14_SOURCE, &config);
            let output = render(ISSUE14_SOURCE);
            if output.guard.pressure.tier == MermaidPressureTier::Critical {
                assert!(output.svg.contains("data-detail-tier=\"compact\""));
                assert!(!output.svg.contains("<filter id=\"drop-shadow\""));
            }
        }
    }

    #[test]
    fn mermaid_runtime_options_deep_merge_and_keep_source_precedence() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let initial: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
            "flowchart": {"direction": "LR", "nodeSpacing": 110, "rankSpacing": 170},
            "themeVariables": {"primaryColor": "#112233", "lineColor": "#334455"},
            "svg": {"fontSize": 21, "shadows": false},
            "canvas": {"autoFit": false},
            "pressure": {"frameBudgetMs": 200}
        }))
        .unwrap();
        apply_runtime_init_config(&initial).unwrap();
        let overrides: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
            "flowchart": {"rankSpacing": 230},
            "themeVariables": {"lineColor": "#667788"}
        }))
        .unwrap();
        let source = "flowchart\n A[Alpha] --> B[Beta]\n A --> C[Gamma]";
        let inherited = prepare_svg_render_with_overrides(source, &overrides).unwrap();
        assert_eq!(
            inherited.parsed.ir.meta.direction,
            fm_core::GraphDirection::LR
        );
        assert_eq!(inherited.parsed.ir.meta.node_spacing, Some(110));
        assert_eq!(inherited.parsed.ir.meta.rank_spacing, Some(230));
        assert_eq!(
            inherited.parsed.ir.meta.theme_overrides.theme_variables["primaryColor"],
            "#112233"
        );
        assert_eq!(
            inherited.parsed.ir.meta.theme_overrides.theme_variables["lineColor"],
            "#667788"
        );
        assert_eq!(inherited.svg_config.font_size, 21.0);
        assert!(!inherited.svg_config.shadows);

        let authored = concat!(
            "%%{init: {flowchart: {rankSpacing: 95, direction: 'BT'},",
            " themeVariables: {primaryColor: '#abcdef'}}}%%\n",
            "flowchart TB\n A[Alpha] --> B[Beta]\n A --> C[Gamma]",
        );
        let geometry = build_diagram_geometry_with_overrides(authored, &overrides).unwrap();
        assert_eq!(geometry.ir.meta.direction, fm_core::GraphDirection::TB);
        assert_eq!(geometry.ir.meta.node_spacing, Some(110));
        assert_eq!(geometry.ir.meta.rank_spacing, Some(95));
        let a = &geometry.layout.nodes[0].bounds;
        let b = &geometry.layout.nodes[1].bounds;
        assert!(b.y - (a.y + a.height) >= 94.9);
        assert_eq!(geometry.canvas.node_fill, "#abcdef");
        assert_eq!(geometry.canvas.edge_stroke, "#667788");
        assert!(!geometry.canvas.auto_fit);
        assert_eq!(geometry.ir.source_map(), parse(authored).ir.source_map());

        let global = render(source);
        assert_eq!(global.svg, render_svg_js(source, None).unwrap());
        assert_eq!(global.svg, render_deck(source, None).unwrap().svg);
        let next = build_diagram_geometry(source, None).unwrap();
        assert_eq!(next.ir.meta.rank_spacing, Some(170));
        assert_eq!(next.canvas.node_fill, "#112233");
        assert_eq!(next.canvas.edge_stroke, "#334455");
        assert_eq!(read_runtime_config().pressure.frame_budget_ms, Some(200));
    }

    #[test]
    fn mermaid_runtime_class_namespace_options_reach_layout_and_worker_rendering() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let initial: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
            "class": {"hierarchicalNamespaces": false}
        }))
        .unwrap();
        apply_runtime_init_config(&initial).unwrap();
        let source = "classDiagram\nnamespace Product.Domain {\nclass Entity\n}\n\
                      namespace Product.Tests {\nclass Spec\n}\nSpec --> Entity\n";
        let flat = build_diagram_geometry(source, None).unwrap();
        assert_eq!(flat.ir.graph.subgraphs.len(), 2);
        assert_eq!(flat.layout.clusters.len(), 2);
        assert!(
            flat.ir
                .graph
                .subgraphs
                .iter()
                .all(|namespace| namespace.parent.is_none())
        );
        let flat_svg = render_svg_js(source, None).unwrap();
        assert!(flat_svg.contains("Product.Domain"));
        assert!(flat_svg.contains("Product.Tests"));

        let override_value = serde_json::json!({"class": {"hierarchicalNamespaces": true}});
        let overrides: RuntimeInitConfig = serde_json::from_value(override_value.clone()).unwrap();
        let nested = build_diagram_geometry_with_overrides(source, &overrides).unwrap();
        assert_eq!(nested.ir.graph.subgraphs.len(), 3);
        assert_eq!(nested.layout.clusters.len(), 3);
        assert!(nested.ir.graph.subgraphs[1].parent.is_some());
        let prepared = prepare_svg_render_with_overrides(source, &overrides).unwrap();
        let expected_svg = fm_render_svg::render_svg_with_layout(
            &prepared.parsed.ir,
            &prepared.traced_layout.layout,
            &prepared.svg_config,
        );
        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 82,
            input: source.into(),
            config_json: Some(override_value.to_string()),
        });
        let WorkerRenderResponse::Completed { svg, .. } = response else {
            panic!("class worker render failed: {response:?}");
        };
        assert_eq!(svg, expected_svg);

        let authored =
            format!("%%{{init: {{class: {{hierarchicalNamespaces: false}}}}}}%%\n{source}");
        let explicit = build_diagram_geometry_with_overrides(&authored, &overrides).unwrap();
        assert_eq!(explicit.ir.graph.subgraphs.len(), 2);
        assert_eq!(explicit.ir.source_map(), parse(&authored).ir.source_map());
        assert_eq!(render_svg_js(source, None).unwrap(), flat_svg);
    }

    #[test]
    fn xy_bar_labels_merge_host_options_and_honor_source_overrides_in_workers() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let initial: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
            "xyChart": {"showDataLabel": true}
        }))
        .unwrap();
        apply_runtime_init_config(&initial).unwrap();
        let source = "xychart-beta\nx-axis [A, B]\ny-axis 0 --> 100\nbar [0, 73]";
        let inside = render_svg_js(source, None).unwrap();
        assert!(inside.contains("class=\"fm-xychart-bar-value\">73</text>"));
        assert!(!inside.contains("class=\"fm-xychart-bar-value\">0</text>"));

        let options = serde_json::json!({"xyChart": {"showDataLabelOutsideBar": true}});
        let overrides: RuntimeInitConfig = serde_json::from_value(options.clone()).unwrap();
        let prepared = prepare_svg_render_with_overrides(source, &overrides).unwrap();
        let flags = &prepared.parsed.ir.meta.init.config;
        assert_eq!(flags.xy_show_data_label, Some(true));
        assert_eq!(flags.xy_show_data_label_outside_bar, Some(true));
        let expected = fm_render_svg::render_svg_with_layout(
            &prepared.parsed.ir,
            &prepared.traced_layout.layout,
            &prepared.svg_config,
        );
        let worker_svg = |input: &str| {
            let response = render_worker_request(&WorkerRenderRequest {
                request_id: 83,
                input: input.to_owned(),
                config_json: Some(options.to_string()),
            });
            let WorkerRenderResponse::Completed { svg, .. } = response else {
                panic!("XY worker render failed: {response:?}");
            };
            svg
        };
        let outside = worker_svg(source);
        assert_eq!(outside, expected);
        assert!(outside.contains("class=\"fm-xychart-bar-value\">0</text>"));
        assert!(outside.contains("class=\"fm-xychart-bar-value\">73</text>"));

        let authored = format!("---\nconfig:\n  xyChart:\n    showDataLabel: false\n---\n{source}");
        assert!(!worker_svg(&authored).contains("fm-xychart-bar-value"));
        assert_eq!(render_svg_js(source, None).unwrap(), inside);
    }

    #[test]
    fn mermaid_runtime_sequence_defaults_change_numbering_before_rendering() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let initial: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
            "sequence": {"showSequenceNumbers": true}
        }))
        .unwrap();
        apply_runtime_init_config(&initial).unwrap();
        let source = "sequenceDiagram\n Alice->>Bob: Hello\n Bob->>Alice: Welcome";
        let svg = render_svg_js(source, None).unwrap();
        assert!(svg.contains("class=\"fm-sequence-number\">1</text>"));
        assert!(svg.contains("class=\"fm-sequence-number\">2</text>"));

        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 81,
            input: source.into(),
            config_json: Some(r#"{"sequence":{"showSequenceNumbers":false}}"#.into()),
        });
        let WorkerRenderResponse::Completed { svg, .. } = response else {
            panic!("sequence worker render failed: {response:?}");
        };
        assert!(!svg.contains("fm-sequence-number"));
        let source_false =
            format!("%%{{init: {{sequence: {{showSequenceNumbers: false}}}}}}%%\n{source}");
        assert!(
            !render_svg_js(&source_false, None)
                .unwrap()
                .contains("fm-sequence-number")
        );
        assert!(
            render_svg_js(source, None)
                .unwrap()
                .contains("class=\"fm-sequence-number\">1</text>")
        );
    }

    #[test]
    fn mermaid_runtime_direction_aliases_respect_the_latest_layer() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        let source = "flowchart\n A[First] --> B[Second]";
        for (initial_key, override_key) in [("rankDir", "direction"), ("direction", "rankDir")] {
            let initial: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
                "flowchart": {initial_key: "LR", "rankSpacing": 120}
            }))
            .unwrap();
            apply_runtime_init_config(&initial).unwrap();
            let overrides: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
                "flowchart": {override_key: "BT"}
            }))
            .unwrap();
            let geometry = build_diagram_geometry_with_overrides(source, &overrides).unwrap();
            assert_eq!(geometry.ir.meta.direction, fm_core::GraphDirection::BT);
            let a = geometry.layout.nodes[0].bounds;
            let b = geometry.layout.nodes[1].bounds;
            assert!(a.y - (b.y + b.height) >= 119.9);

            let both: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
                "flowchart": {"direction": "TB", "rankDir": "RL"}
            }))
            .unwrap();
            let geometry = build_diagram_geometry_with_overrides(source, &both).unwrap();
            assert_eq!(geometry.ir.meta.direction, fm_core::GraphDirection::RL);
        }
    }

    #[test]
    fn semantic_colors_follow_public_options_across_theme_changes() {
        let overrides: RuntimeInitConfig =
            serde_json::from_str(r#"{"semanticColors":false,"svg":{"semanticColors":true}}"#)
                .expect("public options");
        assert_eq!(
            overrides.effective_svg_overrides().semantic_colors,
            Some(true)
        );

        let disabled: RuntimeInitConfig =
            serde_json::from_str(r#"{"semanticColors":false}"#).expect("top-level option");
        let svg = merge_svg_config(
            &SvgRenderConfig::default(),
            &disabled.effective_svg_overrides(),
            None,
        )
        .expect("disable role colors");
        assert!(!svg.semantic_colors);
        for preset in [ThemePreset::Default, ThemePreset::Dark, ThemePreset::Forest] {
            let mut themed_svg = svg.clone();
            themed_svg.theme = preset;
            let canvas = align_canvas_typography_with_svg(
                apply_canvas_theme_preset(CanvasRenderConfig::default(), preset),
                &themed_svg,
            );
            assert!(!canvas.semantic_colors, "opt-out must survive {preset:?}");
            themed_svg.semantic_colors = true;
            let canvas = align_canvas_typography_with_svg(canvas, &themed_svg);
            assert_eq!(
                canvas.semantic_colors,
                matches!(preset, ThemePreset::Default | ThemePreset::Dark)
            );
        }
    }

    #[test]
    fn requested_theme_preset_prefers_svg_theme_override() {
        let overrides = RuntimeInitConfig {
            theme: Some("forest".to_string()),
            svg: SvgConfigOverrides {
                theme: Some("dark".to_string()),
                ..SvgConfigOverrides::default()
            },
            ..RuntimeInitConfig::default()
        };

        let preset = requested_theme_preset(&overrides).expect("theme should parse");
        assert_eq!(preset, Some(ThemePreset::Dark));
    }

    #[test]
    fn shared_theme_parser_preserves_the_public_invalid_theme_error() {
        let error = parse_theme_preset("not-a-theme").expect_err("invalid theme must fail");

        assert_eq!(
            error,
            "invalid theme 'not-a-theme': unknown theme preset: not-a-theme; expected one of default,mermaid,dark,forest,neutral,corporate,neon,pastel,high-contrast,monochrome,blueprint"
        );
    }

    #[test]
    fn runtime_init_accepts_top_level_svg_options_and_nested_options_win() {
        let overrides: RuntimeInitConfig = serde_json::from_str(
            r#"{
                "theme": "dark",
                "responsive": false,
                "fontSize": 18.0,
                "shadows": true,
                "detailTier": "rich",
                "preserveLabels": false,
                "svg": {
                    "theme": "forest",
                    "fontSize": 21.0,
                    "shadows": false,
                    "detailTier": "compact",
                    "preserveLabels": true
                }
            }"#,
        )
        .expect("runtime options should deserialize from the JavaScript wire shape");

        let effective = overrides.effective_svg_overrides();
        assert_eq!(effective.theme.as_deref(), Some("forest"));
        assert_eq!(effective.responsive, Some(false));
        assert_eq!(effective.font_size, Some(21.0));
        assert_eq!(effective.shadows, Some(false));
        assert_eq!(effective.detail_tier.as_deref(), Some("compact"));
        assert_eq!(effective.preserve_labels, Some(true));
        let merged = merge_svg_config(&SvgRenderConfig::default(), &effective, None)
            .expect("nested SVG options should merge");
        assert_eq!(merged.font_size, 21.0);
        assert_eq!(merged.avg_char_width, 10.5);
    }

    #[test]
    fn merge_renderer_kind_prefers_explicit_override() {
        assert_eq!(
            merge_renderer_kind(WebRendererKind::Canvas2d, Some(WebRendererKind::WebGpu)),
            WebRendererKind::WebGpu
        );
        assert_eq!(
            merge_renderer_kind(WebRendererKind::WebGpu, None),
            WebRendererKind::WebGpu
        );
    }

    #[test]
    fn worker_protocol_supersedes_stale_typing_render_and_rejects_its_completion() {
        let mut coordinator = WorkerRenderCoordinator::default();
        let first = WorkerRenderRequest {
            request_id: 41,
            input: "flowchart LR\nA-->B".to_string(),
            config_json: None,
        };
        let second = WorkerRenderRequest {
            request_id: 42,
            input: "flowchart LR\nA-->C".to_string(),
            config_json: Some("{\"theme\":\"dark\"}".to_string()),
        };

        assert_eq!(
            coordinator.handle(WorkerRenderMessage::Render(first.clone())),
            WorkerRenderAction::Start(first),
        );
        assert_eq!(
            coordinator.handle(WorkerRenderMessage::Render(second.clone())),
            WorkerRenderAction::Supersede {
                cancelled_request_id: 41,
                next: second,
            },
        );
        assert!(!coordinator.complete(41));
        assert!(coordinator.complete(42));
    }

    #[test]
    fn worker_protocol_cancels_only_the_active_request() {
        let mut coordinator = WorkerRenderCoordinator::default();
        let request = WorkerRenderRequest {
            request_id: 7,
            input: "flowchart LR\nA-->B".to_string(),
            config_json: None,
        };
        let _ = coordinator.handle(WorkerRenderMessage::Render(request));

        assert_eq!(
            coordinator.handle(WorkerRenderMessage::Cancel { request_id: 6 }),
            WorkerRenderAction::Ignored { request_id: 6 },
        );
        assert_eq!(
            coordinator.handle(WorkerRenderMessage::Cancel { request_id: 7 }),
            WorkerRenderAction::Cancelled { request_id: 7 },
        );
        assert!(!coordinator.complete(7));
    }

    /// The element id of the first lens binding whose span covers `needle`.
    fn binding_covering(input: &str, needle: &str) -> String {
        let snapshot = build_parse_lens(input);
        snapshot
            .source_map
            .entries
            .iter()
            .find(|entry| {
                fm_core::resolve_span_text_range(input, entry.span)
                    .and_then(|range| input.get(range.start_byte..range.end_byte))
                    .is_some_and(|text| text.contains(needle))
            })
            .map(|entry| entry.element_id.clone())
            .unwrap_or_else(|| panic!("no binding covers {needle:?} in {input:?}"))
    }

    #[test]
    fn lens_delete_removes_the_line_and_re_snapshots_the_shortened_source() {
        // Exercises exactly what `applyParseLensDelete` calls. The re-snapshot is the part a caller
        // cannot skip: every id and span after the deletion has moved.
        let input = "flowchart LR\n  A-->B\n  C-->D\n";
        let element_id = binding_covering(input, "C-->D");

        let response = apply_parse_lens_delete(input, &element_id).expect("delete applies");

        assert_eq!(response.result.updated_source, "flowchart LR\n  A-->B\n");
        assert_eq!(response.result.replacement, "");
        assert_eq!(
            response.snapshot.original_source(),
            response.result.updated_source,
            "the returned snapshot must describe the source AFTER the delete"
        );
        // Restoring the reported snippet at the reported offset must rebuild the original exactly.
        let mut restored = response.result.updated_source.clone();
        restored.insert_str(
            response.result.replaced_range.start_byte,
            &response.result.previous_snippet,
        );
        assert_eq!(restored, input);
    }

    #[test]
    fn lens_insert_places_a_line_after_the_target_with_its_indentation() {
        let input = "flowchart LR\n    A-->B\n    C-->D\n";
        let element_id = binding_covering(input, "A-->B");

        let response = apply_parse_lens_insert_line_after(input, &element_id, "E-->F")
            .expect("insert applies");

        assert_eq!(
            response.result.updated_source,
            "flowchart LR\n    A-->B\n    E-->F\n    C-->D\n"
        );
        assert!(response.result.previous_snippet.is_empty());
        assert_eq!(
            response.snapshot.original_source(),
            response.result.updated_source
        );
        // The inserted line must be real syntax the parser sees, not just text.
        assert!(
            response
                .snapshot
                .parsed
                .ir
                .nodes
                .iter()
                .any(|node| node.id == "E"),
            "the inserted edge must parse into nodes: {:?}",
            response
                .snapshot
                .parsed
                .ir
                .nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn lens_delete_and_insert_refuse_an_unknown_element_by_name() {
        let input = "flowchart LR\n  A-->B\n";
        let delete_error = apply_parse_lens_delete(input, "fm-node-nope-9")
            .expect_err("an unknown id must not resolve");
        assert!(delete_error.to_string().contains("fm-node-nope-9"));

        let insert_error = apply_parse_lens_insert_line_after(input, "fm-node-nope-9", "C-->D")
            .expect_err("an unknown id must not resolve");
        assert!(insert_error.to_string().contains("fm-node-nope-9"));
    }

    const IR_LENS_SOURCES: [&str; 5] = [
        "flowchart LR\r\n  %% keep this comment\r\n  A[\"Original node\"] -->|Original relation| B[Target]\r\n",
        "sequenceDiagram\r\n  %% keep this comment\r\n  participant A as \"Original node\"\r\n  participant B as Target\r\n  A->>B: Original relation\r\n",
        "classDiagram\r\n  %% keep this comment\r\n  A[\"Original node\"]\r\n  B[Target]\r\n  A *-- B : Original relation\r\n",
        "stateDiagram-v2\r\n  %% keep this comment\r\n  state \"Original node\" as A\r\n  state \"Target\" as B\r\n  A --> B: Original relation\r\n",
        "erDiagram\r\n  %% keep this comment\r\n  A[\"Original node\"]\r\n  B[Target]\r\n  A ||--o{ B : Original relation\r\n",
    ];

    #[test]
    fn ir_lens_noop_preserves_source_and_snapshot_for_every_supported_family() {
        for source in IR_LENS_SOURCES {
            let original = build_parse_lens(source);
            let result = apply_ir_lens_edit(source, &original.parsed.ir).unwrap();
            assert_eq!(result.updated_source, source);
            assert_eq!(result.snapshot, original);
            assert_eq!(result.snapshot.original_source(), source);
        }
    }

    #[test]
    fn ir_lens_edits_node_and_relationship_labels_through_every_family() {
        for source in IR_LENS_SOURCES {
            let mut edited = parse(source).ir;
            let node_label = edited
                .nodes
                .iter()
                .find(|node| node.id == "A")
                .and_then(|node| node.label)
                .expect("fixture has an explicit node label");
            let edge_label = edited.edges[0].label.expect("fixture has a relationship");
            edited.labels[node_label.0].text = "Renamed naïve 🦀 node".to_string();
            edited.labels[edge_label.0].text = "Updated relationship text".to_string();

            let result = apply_ir_lens_edit(source, &edited)
                .unwrap_or_else(|error| panic!("{}: {error}", edited.diagram_type.as_str()));
            assert_eq!(
                result.updated_source,
                source
                    .replace("Original node", "Renamed naïve 🦀 node")
                    .replace("Original relation", "Updated relationship text")
            );
            assert_eq!(
                result.snapshot,
                build_parse_lens(&result.updated_source),
                "bindings must be rebuilt from the accepted source"
            );
            let reparsed = &result.snapshot.parsed.ir;
            assert_eq!(reparsed.nodes.len(), edited.nodes.len());
            assert_eq!(reparsed.edges.len(), edited.edges.len());
            assert_eq!(reparsed.edges[0].arrow, edited.edges[0].arrow);
            assert_eq!(reparsed.edges[0].extras, edited.edges[0].extras);
            assert_eq!(
                reparsed.labels[reparsed.edges[0].label.unwrap().0].text,
                "Updated relationship text"
            );
        }
    }

    #[test]
    fn ir_lens_response_supports_the_next_semantic_and_source_span_edits() {
        let source = IR_LENS_SOURCES[1];
        let mut edited = parse(source).ir;
        let label = edited.edges[0].label.unwrap();
        edited.labels[label.0].text = "A longer request message".to_string();
        let first = apply_ir_lens_edit(source, &edited).unwrap();

        let mut next_ir = first.snapshot.parsed.ir.clone();
        let label = next_ir.edges[0].label.unwrap();
        next_ir.labels[label.0].text = "Acknowledged".to_string();
        let second = apply_ir_lens_edit(first.snapshot.original_source(), &next_ir).unwrap();
        assert_eq!(
            second.updated_source,
            source.replace("Original relation", "Acknowledged")
        );
        let edge_binding = second
            .snapshot
            .bindings
            .iter()
            .find(|binding| binding.kind == fm_core::MermaidSourceMapKind::Edge)
            .unwrap();
        assert!(
            edge_binding
                .snippet
                .as_ref()
                .unwrap()
                .contains("Acknowledged")
        );
        let unchanged = second
            .snapshot
            .apply_edit(&MermaidLensEdit {
                element_id: edge_binding.element_id.clone(),
                replacement: edge_binding.snippet.clone().unwrap(),
            })
            .unwrap();
        assert_eq!(unchanged.updated_source, second.updated_source);

        let serialized = serde_json::to_value(&second).unwrap();
        assert_eq!(serialized["updatedSource"], second.updated_source);
        assert!(serialized["snapshot"]["bindings"].is_array());
    }

    #[test]
    fn ir_lens_rejects_topology_mutations_for_every_supported_family() {
        for source in IR_LENS_SOURCES {
            let mut edited = parse(source).ir;
            let original_edge = edited.edges[0].clone();
            edited.edges[0].to = edited.edges[0].from;
            assert_ne!(edited.edges[0], original_edge);
            assert!(
                apply_ir_lens_edit(source, &edited).is_err(),
                "{} must not silently discard a topology edit",
                edited.diagram_type.as_str()
            );
            assert_eq!(parse(source).ir.edges[0], original_edge);
        }
    }

    #[test]
    fn ir_lens_rejects_syntax_injection_and_stale_or_unsupported_inputs() {
        let source = IR_LENS_SOURCES[1];
        let mut edited = parse(source).ir;
        let label = edited.edges[0].label.unwrap();
        edited.labels[label.0].text = "request\n  B->>A: injected".to_string();
        assert!(apply_ir_lens_edit(source, &edited).is_err());

        let stale_ir = parse(source).ir;
        let changed_source = source.replace("A->>B", "B->>A");
        assert!(apply_ir_lens_edit(&changed_source, &stale_ir).is_err());
        assert!(apply_ir_lens_edit(IR_LENS_SOURCES[0], &stale_ir).is_err());

        let pie_source = "pie\n  \"Share\": 10\n";
        let error = apply_ir_lens_edit(pie_source, &parse(pie_source).ir).unwrap_err();
        assert!(error.contains("unsupported for pie"), "{error}");
        assert!(error.contains("supported families"), "{error}");
    }

    #[test]
    fn worker_render_reports_timings_diagnostics_and_counts() {
        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 9,
            input: "flowchart LR\n  A-->B\n  B-->C".to_string(),
            config_json: None,
        });

        let WorkerRenderResponse::Completed {
            request_id,
            svg,
            detected_type,
            accessibility_summary,
            node_count,
            edge_count,
            svg_bytes,
            timings,
            diagnostics,
        } = response
        else {
            panic!("a valid flowchart must render: {response:?}");
        };

        assert_eq!(request_id, 9);
        assert_eq!(detected_type, "flowchart");
        assert_eq!(node_count, 3);
        assert_eq!(edge_count, 2);
        assert!(svg.contains("</svg>"));
        assert_eq!(svg_bytes, svg.len());
        assert!(!accessibility_summary.is_empty());
        // Timings are wall clock and may each round to zero on a fast host; what must hold is that
        // the total is the sum, so a UI cannot be handed inconsistent attribution.
        assert_eq!(
            timings.total_ms,
            timings.parse_ms + timings.layout_ms + timings.render_ms
        );
        assert!(
            diagnostics.iter().all(|diagnostic| !diagnostic.is_error()),
            "a valid flowchart must not report errors: {diagnostics:?}"
        );
    }

    #[test]
    fn worker_render_applies_per_request_config_json() {
        // The regression this pins: `configJson` was carried across the protocol and never read, so
        // a themed worker render came back with default styling.
        let request = |config: Option<&str>| WorkerRenderRequest {
            request_id: 1,
            input: "flowchart LR\n  A-->B".to_string(),
            config_json: config.map(str::to_string),
        };

        let default_svg = match render_worker_request(&request(None)) {
            WorkerRenderResponse::Completed { svg, .. } => svg,
            other => panic!("default render failed: {other:?}"),
        };
        let dark_svg = match render_worker_request(&request(Some("{\"theme\":\"dark\"}"))) {
            WorkerRenderResponse::Completed { svg, .. } => svg,
            other => panic!("themed render failed: {other:?}"),
        };

        assert_ne!(
            default_svg, dark_svg,
            "the dark theme must change the output, else configJson is still being dropped"
        );
    }

    #[test]
    fn worker_render_rejects_malformed_config_with_an_actionable_error() {
        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 3,
            input: "flowchart LR\n  A-->B".to_string(),
            config_json: Some("{\"theme\":".to_string()),
        });

        let WorkerRenderResponse::Failed {
            request_id, error, ..
        } = response
        else {
            panic!("malformed configJson must fail: {response:?}");
        };
        assert_eq!(request_id, 3);
        assert!(
            error.contains("configJson"),
            "the error must name the offending field: {error}"
        );
    }

    #[test]
    fn worker_render_rejects_an_unknown_theme_by_name() {
        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 4,
            input: "flowchart LR\n  A-->B".to_string(),
            config_json: Some("{\"theme\":\"chartreuse\"}".to_string()),
        });

        let WorkerRenderResponse::Failed { error, .. } = response else {
            panic!("an unknown theme must fail: {response:?}");
        };
        assert!(
            error.contains("chartreuse") && error.contains("expected one of"),
            "the error must name the bad theme and the valid set: {error}"
        );
    }

    #[test]
    fn worker_publish_substitutes_superseded_for_stale_output() {
        let mut coordinator = WorkerRenderCoordinator::default();
        let stale = WorkerRenderRequest {
            request_id: 10,
            input: "flowchart LR\n  A-->B".to_string(),
            config_json: None,
        };
        let fresh = WorkerRenderRequest {
            request_id: 11,
            input: "flowchart LR\n  A-->C".to_string(),
            config_json: None,
        };
        let _ = coordinator.handle(WorkerRenderMessage::Render(stale.clone()));
        let _ = coordinator.handle(WorkerRenderMessage::Render(fresh.clone()));

        // The stale render finishes late. Publishing must NOT hand back its SVG.
        let stale_published = coordinator.publish(render_worker_request(&stale));
        assert_eq!(
            stale_published,
            WorkerRenderResponse::Superseded { request_id: 10 }
        );

        let fresh_published = coordinator.publish(render_worker_request(&fresh));
        assert!(
            matches!(
                fresh_published,
                WorkerRenderResponse::Completed { request_id: 11, .. }
            ),
            "the live request must publish normally: {fresh_published:?}"
        );
    }

    #[test]
    fn worker_message_loop_renders_a_render_and_answers_nothing_for_a_cancel() {
        let mut coordinator = WorkerRenderCoordinator::default();
        let request = WorkerRenderRequest {
            request_id: 20,
            input: "flowchart LR\n  A-->B".to_string(),
            config_json: None,
        };

        let response = handle_worker_message(
            &mut coordinator,
            WorkerRenderMessage::Render(request.clone()),
        );
        assert!(
            matches!(
                response,
                Some(WorkerRenderResponse::Completed { request_id: 20, .. })
            ),
            "a render message must produce a completed response: {response:?}"
        );

        // The render already completed, so this cancel refers to nothing live and needs no reply.
        assert_eq!(
            handle_worker_message(
                &mut coordinator,
                WorkerRenderMessage::Cancel { request_id: 20 }
            ),
            None
        );
    }

    #[test]
    fn worker_response_round_trips_through_json() {
        // The response crosses `postMessage` as text, so a field that does not survive serde is a
        // field the UI never sees.
        let original = render_worker_request(&WorkerRenderRequest {
            request_id: 77,
            input: "flowchart LR\n  A-->B".to_string(),
            config_json: None,
        });
        let json = serde_json::to_string(&original).expect("serialize response");
        let restored: WorkerRenderResponse =
            serde_json::from_str(&json).expect("deserialize response");
        assert_eq!(original, restored);
        assert!(
            json.contains("\"timings\"") && json.contains("\"totalMs\""),
            "timings must be on the wire in camelCase: {json}"
        );
    }

    #[test]
    fn resolve_renderer_keeps_canvas2d_when_requested() {
        let resolved = resolve_renderer(WebRendererKind::Canvas2d, false, false);
        assert_eq!(resolved.requested, WebRendererKind::Canvas2d);
        assert_eq!(resolved.actual, WebRendererKind::Canvas2d);
        assert_eq!(resolved.fallback_reason, None);
    }

    #[test]
    fn resolve_renderer_falls_back_when_webgpu_is_unavailable() {
        let resolved = resolve_renderer(WebRendererKind::WebGpu, false, true);
        assert_eq!(resolved.actual, WebRendererKind::Canvas2d);
        assert_eq!(resolved.fallback_reason, Some("webgpu_unavailable"));
    }

    #[test]
    fn resolve_renderer_falls_back_when_webgpu_is_not_implemented() {
        let resolved = resolve_renderer(WebRendererKind::WebGpu, true, false);
        assert_eq!(resolved.actual, WebRendererKind::Canvas2d);
        assert_eq!(resolved.fallback_reason, Some("webgpu_not_implemented"));
    }

    #[test]
    fn theme_override_rethemes_canvas_before_explicit_canvas_overrides() {
        let base_canvas = CanvasRenderConfig::default();
        let overrides = RuntimeInitConfig {
            theme: Some("dark".to_string()),
            canvas: CanvasConfigOverrides {
                font_size: Some(21.0),
                ..CanvasConfigOverrides::default()
            },
            ..RuntimeInitConfig::default()
        };

        let preset = requested_theme_preset(&overrides).expect("theme should parse");
        let themed_base = preset
            .map(|value| apply_canvas_theme_preset(base_canvas, value))
            .expect("theme override should be present");
        let merged = merge_canvas_config(&themed_base, &overrides.canvas, None);

        assert_eq!(merged.node_fill, "#1e293b");
        assert_eq!(merged.label_color, "#f8fafc");
        assert_eq!(merged.font_size, 21.0);
    }

    #[test]
    fn canvas_font_size_px_parses_css_font_prefix() {
        assert_eq!(canvas_font_size_px("18px Inter, sans-serif"), 18.0);
        assert_eq!(canvas_font_size_px("12.5px serif"), 12.5);
        assert_eq!(canvas_font_size_px("italic 64px Inter, sans-serif"), 64.0);
        assert_eq!(canvas_font_size_px("italic 600 32px/1.5 serif"), 32.0);
        assert_eq!(
            canvas_font_size_px("normal small-caps bold 24px serif"),
            24.0
        );
        assert_eq!(canvas_font_size_px("bad-font-value"), 14.0);
        assert_eq!(canvas_font_size_px("italic 2em \"Family 96px Name\""), 14.0);
        assert_eq!(canvas_font_size_px("italic 0px sans-serif"), 14.0);
        assert_eq!(canvas_font_size_px("italic NaNpx sans-serif"), 14.0);
    }

    #[test]
    fn merge_pressure_config_applies_runtime_overrides() {
        let base = MermaidWasmPressureSignals {
            frame_budget_ms: Some(16),
            ..MermaidWasmPressureSignals::default()
        };
        let overrides = PressureConfigOverrides {
            frame_time_ms: Some(24),
            worker_saturation_permille: Some(910),
            ..PressureConfigOverrides::default()
        };
        let merged = merge_pressure_config(&base, &overrides);
        assert_eq!(merged.frame_budget_ms, Some(16));
        assert_eq!(merged.frame_time_ms, Some(24));
        assert_eq!(merged.worker_saturation_permille, Some(910));
        let report = merged.into_report();
        assert_eq!(report.tier, MermaidPressureTier::Critical);
    }

    #[test]
    fn runtime_default_keeps_canvas_typography_aligned_with_svg_layout() {
        let runtime = RuntimeConfig::default();
        assert_eq!(runtime.canvas.font_family, runtime.svg.font_family);
        assert_eq!(runtime.canvas.font_size, f64::from(runtime.svg.font_size));
        assert_eq!(runtime.canvas.padding, f64::from(runtime.svg.padding));
        assert_eq!(
            runtime.canvas.rounded_corners,
            f64::from(runtime.svg.rounded_corners)
        );
        assert_eq!(
            runtime.canvas.line_height,
            f64::from(runtime.svg.line_height)
        );
        assert_eq!(
            runtime
                .canvas
                .font_metrics()
                .estimate_dimensions("First\nSecond"),
            runtime
                .svg
                .font_metrics()
                .estimate_dimensions("First\nSecond")
        );
    }

    #[test]
    fn runtime_default_canvas_colors_match_an_explicit_default_theme() {
        let runtime = RuntimeConfig::default();
        let explicit = apply_canvas_theme_preset(runtime.canvas.clone(), ThemePreset::Default);
        assert_eq!(runtime.canvas.node_fill, explicit.node_fill);
        assert_eq!(runtime.canvas.node_stroke, explicit.node_stroke);
        assert_eq!(runtime.canvas.edge_stroke, explicit.edge_stroke);
        assert_eq!(runtime.canvas.cluster_fill, explicit.cluster_fill);
        assert_eq!(runtime.canvas.cluster_stroke, explicit.cluster_stroke);
        assert_eq!(runtime.canvas.label_color, explicit.label_color);
    }

    #[test]
    fn canvas_alignment_shares_typography_and_corners_but_keeps_raster_settings() {
        let canvas = CanvasRenderConfig {
            padding: 12.0,
            node_fill: "#123456".to_string(),
            edge_stroke_width: 3.0,
            line_height: 1.0,
            ..CanvasRenderConfig::default()
        };
        let svg = SvgRenderConfig {
            font_family: "Test Font".to_string(),
            font_size: 22.0,
            line_height: 2.0,
            rounded_corners: 17.5,
            link_mode: fm_core::MermaidLinkMode::Footnote,
            ..SvgRenderConfig::default()
        };

        let aligned = align_canvas_typography_with_svg(canvas, &svg);

        assert_eq!(aligned.font_family, "Test Font");
        assert_eq!(aligned.font_size, 22.0);
        assert_eq!(aligned.line_height, 2.0);
        assert_eq!(aligned.rounded_corners, 17.5);
        assert_eq!(aligned.link_mode, fm_core::MermaidLinkMode::Footnote);
        assert_eq!(aligned.padding, 12.0);
        assert_eq!(aligned.node_fill, "#123456");
        assert_eq!(aligned.edge_stroke_width, 3.0);
    }

    #[test]
    fn raster_padding_uses_shared_overrides_and_keeps_explicit_canvas_precedence() {
        let base = CanvasRenderConfig::default();
        for shared in [0.0, 12.0, 48.0] {
            let defaults = CanvasConfigOverrides::default();
            let aligned = merge_canvas_config(&base, &defaults, Some(shared));
            assert_eq!(aligned.padding, f64::from(shared));
            let later = merge_canvas_config(&aligned, &defaults, None);
            assert_eq!(
                later.padding, aligned.padding,
                "unrelated updates preserve the viewport"
            );
            let explicit = CanvasConfigOverrides {
                padding: Some(7.0),
                ..Default::default()
            };
            assert_eq!(
                merge_canvas_config(&base, &explicit, Some(shared)).padding,
                7.0
            );
        }
        for invalid in [f64::NAN, f64::INFINITY, -1.0] {
            let overrides = CanvasConfigOverrides {
                padding: Some(invalid),
                ..Default::default()
            };
            assert_eq!(
                merge_canvas_config(&base, &overrides, Some(18.0)).padding,
                18.0
            );
        }
        for invalid in [f32::NAN, f32::INFINITY, -1.0] {
            assert_eq!(
                merge_canvas_config(&base, &CanvasConfigOverrides::default(), Some(invalid))
                    .padding,
                base.padding,
            );
        }
    }

    #[test]
    fn budget_simplification_respects_explicit_shadow_disable() {
        let mut config = SvgRenderConfig {
            shadows: false,
            ..SvgRenderConfig::default()
        };
        let budget_broker =
            fm_core::MermaidBudgetLedger::new(&MermaidWasmPressureSignals::default().into_report());
        apply_budget_svg_simplifications(&mut config, &budget_broker);
        assert!(!config.shadows);
    }

    #[test]
    fn budget_simplification_disables_shadows_under_pressure() {
        let mut config = SvgRenderConfig {
            shadows: true,
            ..SvgRenderConfig::default()
        };
        let pressure = MermaidWasmPressureSignals {
            frame_budget_ms: Some(16),
            frame_time_ms: Some(24),
            worker_saturation_permille: Some(900),
            ..MermaidWasmPressureSignals::default()
        };
        let budget_broker = fm_core::MermaidBudgetLedger::new(&pressure.into_report());
        apply_budget_svg_simplifications(&mut config, &budget_broker);
        assert!(!config.shadows);
    }

    const ISSUE14_SOURCE: &str =
        include_str!("../../fm-render-svg/tests/fixtures/issue14_omnichannel.mmd");

    fn assert_issue14_visible_labels(svg: &str) {
        use std::collections::BTreeMap;

        let parsed = parse(ISSUE14_SOURCE);
        assert_eq!(parsed.ir.nodes.len(), 24);
        assert_eq!(parsed.ir.edges.len(), 43);
        assert_eq!(parsed.ir.clusters.len(), 2);
        let mut expected = BTreeMap::<String, usize>::new();
        for id in parsed
            .ir
            .nodes
            .iter()
            .filter_map(|node| node.label)
            .chain(parsed.ir.edges.iter().filter_map(|edge| edge.label))
            .chain(
                parsed
                    .ir
                    .clusters
                    .iter()
                    .filter_map(|cluster| cluster.title),
            )
        {
            let text = fm_render_svg::escape_xml_text(&parsed.ir.labels[id.0].text);
            let label = text.split_whitespace().collect::<Vec<_>>().join(" ");
            *expected.entry(label).or_default() += 1;
        }
        assert_eq!(expected.values().sum::<usize>(), 50);

        let mut drawn = BTreeMap::<String, usize>::new();
        // Only visible text counts: the reported broken artifact already contains complete
        // labels in accessibility metadata, which must not satisfy a rendering regression test.
        for element in svg.split("<text ").skip(1) {
            let body = element.split_once('>').expect("text opening tag").1;
            let body = body.split_once("</text>").expect("text closing tag").0;
            let text = if body.contains("<tspan ") {
                body.split("<tspan ")
                    .skip(1)
                    .map(|span| {
                        span.split_once('>')
                            .expect("tspan opening tag")
                            .1
                            .split_once("</tspan>")
                            .expect("tspan closing tag")
                            .0
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                body.to_string()
            };
            let label = text.split_whitespace().collect::<Vec<_>>().join(" ");
            *drawn.entry(label).or_default() += 1;
        }
        assert_eq!(drawn, expected);
        assert!(svg.contains("data-label-detail=\"full\""));
        assert_eq!(svg.matches("class=\"edge-label\"").count(), 24);
        assert_eq!(svg.matches("class=\"fm-cluster-label\"").count(), 2);
    }

    #[test]
    fn issue14_browser_render_paths_keep_all_text_under_resource_pressure() {
        let _serial = config_guard();
        struct RestoreRuntime(RuntimeConfig);
        impl Drop for RestoreRuntime {
            fn drop(&mut self) {
                write_runtime_config(self.0.clone());
            }
        }
        let _restore = RestoreRuntime(read_runtime_config());
        for pressured in [false, true] {
            let mut runtime = RuntimeConfig::default();
            if pressured {
                runtime.svg.detail_tier = fm_core::MermaidTier::Compact;
                runtime.pressure = MermaidWasmPressureSignals {
                    frame_budget_ms: Some(16),
                    frame_time_ms: Some(64),
                    worker_saturation_permille: Some(1000),
                    ..Default::default()
                };
            }
            write_runtime_config(runtime);

            let direct = render_svg_js(ISSUE14_SOURCE, None).expect("browser renderSvg");
            assert_issue14_visible_labels(&direct);
            let output = render(ISSUE14_SOURCE);
            assert_issue14_visible_labels(&output.svg);
            let deck = render_deck(ISSUE14_SOURCE, None).expect("browser renderDeck");
            assert_issue14_visible_labels(&deck.svg);
            match render_worker_request(&WorkerRenderRequest {
                request_id: 14,
                input: ISSUE14_SOURCE.to_string(),
                config_json: None,
            }) {
                WorkerRenderResponse::Completed {
                    svg,
                    node_count,
                    edge_count,
                    ..
                } => {
                    assert_eq!(node_count, 24);
                    assert_eq!(edge_count, 43);
                    assert_issue14_visible_labels(&svg);
                }
                response => panic!("worker failed: {response:?}"),
            }
            if pressured {
                assert!(direct.contains("data-detail-tier=\"compact\""));
                assert_eq!(output.guard.pressure.tier, MermaidPressureTier::Critical);
                assert!(!direct.contains("<filter id=\"drop-shadow\""));
            }
        }
    }

    #[test]
    fn issue14_worker_font_overrides_keep_all_drawn_text() {
        let _serial = config_guard();
        struct RestoreRuntime(RuntimeConfig);
        impl Drop for RestoreRuntime {
            fn drop(&mut self) {
                write_runtime_config(self.0.clone());
            }
        }
        let _restore = RestoreRuntime(read_runtime_config());
        write_runtime_config(RuntimeConfig::default());
        for config in [
            r#"{"fontSize":11,"detailTier":"compact"}"#,
            r#"{"fontSize":22,"detailTier":"compact"}"#,
            r#"{"fontSize":30,"detailTier":"compact"}"#,
            r#"{"fontSize":11,"svg":{"fontSize":22},"detailTier":"compact"}"#,
        ] {
            let response = render_worker_request(&WorkerRenderRequest {
                request_id: 14,
                input: ISSUE14_SOURCE.to_string(),
                config_json: Some(config.to_string()),
            });
            let WorkerRenderResponse::Completed { svg, .. } = response else {
                panic!("font override failed: {config}: {response:?}");
            };
            assert_issue14_visible_labels(&svg);
        }
    }

    #[test]
    fn issue14_abbreviated_browser_overview_requires_explicit_opt_out() {
        let _serial = config_guard();
        let response = render_worker_request(&WorkerRenderRequest {
            request_id: 14,
            input: ISSUE14_SOURCE.to_string(),
            config_json: Some(r#"{"detailTier":"compact","preserveLabels":false}"#.to_string()),
        });
        let WorkerRenderResponse::Completed { svg, .. } = response else {
            panic!("explicit overview failed: {response:?}");
        };
        assert!(svg.contains("data-detail-tier=\"compact\""));
        assert!(!svg.contains("data-label-detail=\"full\""));
        assert_eq!(svg.matches("<text ").count(), 24);
        assert_eq!(svg.matches("class=\"edge-label\"").count(), 0);
        assert_eq!(svg.matches("class=\"fm-cluster-label\"").count(), 0);
    }

    /// Serialises every test that reads or writes `RUNTIME_CONFIG` (bd-vca5l).
    ///
    /// The config is a process-wide `RwLock` and cargo runs tests in PARALLEL, so a test that
    /// installs a non-default config is visible to every concurrent test that reads one. The
    /// mutator below already restores the original through an RAII guard, which is careful and
    /// still insufficient: the exposure is the INTERVAL it holds the lock for, not what it leaves
    /// behind afterwards.
    ///
    /// Poison-tolerant on purpose. A `Mutex` poisoned by one failing test would otherwise make
    /// every other test in this set report a poisoned lock instead of its own result, turning one
    /// real failure into a screenful of noise that hides it.
    static CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn config_guard() -> std::sync::MutexGuard<'static, ()> {
        CONFIG_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct DefaultRuntimeGuard(RuntimeConfig);

    impl DefaultRuntimeGuard {
        fn new() -> Self {
            let guard = Self(read_runtime_config());
            write_runtime_config(RuntimeConfig::default());
            guard
        }
    }

    impl Drop for DefaultRuntimeGuard {
        fn drop(&mut self) {
            write_runtime_config(self.0.clone());
        }
    }

    // ── renderDeck battery (bd-cb9oi) ─────────────────────────────

    const DECKED_INPUT: &str = "flowchart LR\n%%{deck: {tips: {a: 'start here'}, slides: [{id: 's1', nodes: ['a', 'b'], reveal: [['b']]}, {id: 's2', nodes: ['c']}]}}%%\n  a --> b\n  b --> c\n";

    #[test]
    fn render_deck_returns_svg_and_manifest_for_decked_input() {
        let _serial = config_guard();
        let output = render_deck(DECKED_INPUT, None).expect("render_deck");
        assert!(output.svg.starts_with("<svg"));
        let manifest = output.manifest.expect("manifest present");
        assert_eq!(manifest.schema_version, "1.1.0");
        assert_eq!(manifest.slides.len(), 2);
        assert_eq!(manifest.slides[0].id, "s1");
        assert_eq!(manifest.slides[0].max_step, 1);
        assert_eq!(
            manifest.slides[0].nodes[0].tooltip.as_deref(),
            Some("start here")
        );
        // Every manifest element id must exist verbatim in the paired SVG (the join-key
        // contract, checked at the export boundary too).
        for slide in &manifest.slides {
            for node in &slide.nodes {
                assert!(
                    output.svg.contains(&format!("id=\"{}\"", node.element_id)),
                    "missing {} in svg",
                    node.element_id
                );
            }
        }
        assert!(
            output.warnings.is_empty(),
            "clean deck must produce no warnings: {:?}",
            output.warnings
        );
    }

    #[test]
    fn render_deck_is_a_strict_superset_of_render_svg() {
        let _serial = config_guard();
        // Byte-parity at nominal pressure tier: the shared prepare_svg_render pipeline is
        // what makes this hold — a second copy of the config/pressure plumbing would drift.
        let deck_output = render_deck(DECKED_INPUT, None).expect("render_deck");
        let svg_only = render_svg_js(DECKED_INPUT, None).expect("render_svg_js");
        assert_eq!(deck_output.svg, svg_only);
    }

    #[test]
    fn render_deck_on_deckless_input_yields_null_manifest_and_one_warning() {
        let _serial = config_guard();
        let output = render_deck("flowchart LR\n  a --> b\n", None).expect("render_deck");
        assert!(output.svg.starts_with("<svg"));
        assert!(output.manifest.is_none());
        assert_eq!(output.warnings.len(), 1);
        assert!(output.warnings[0].message.contains("manifest is null"));
    }

    #[test]
    fn programmatic_deck_merges_after_source_and_uses_native_geometry() {
        let _serial = config_guard();
        let source = "flowchart LR\n a-->b\n %%{deck: {title:'Original', slides:[{id:'first',nodes:['a']}]}}%%\n";
        let config: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
            "theme": "dark",
            "deck": {
                "title": "Generated",
                "slides": [{"id":"second","nodes":["b","missing"],"notes":"Ask }%% about 雪"}],
                "options": {"autoAdvanceMs": 3000}
            }
        }))
        .unwrap();
        let result = super::render_deck_with_overrides(source, &config).unwrap();
        assert_eq!(result.host_deck_applied, Some(true));
        let manifest = result.manifest.unwrap();
        assert_eq!(manifest.title.as_deref(), Some("Generated"));
        assert_eq!(
            manifest
                .slides
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(manifest.slides[1].notes, "Ask }%% about 雪");
        assert_eq!(manifest.slides[1].nodes[0].source_id, "b");
        assert!(result.svg.contains(&manifest.slides[1].nodes[0].element_id));
        assert_eq!(manifest.options.auto_advance_ms, 3000);
        assert!(
            result
                .warnings
                .iter()
                .any(|d| { d.message.contains("unknown selector 'missing'") && d.span.is_none() })
        );

        // DOT hosts get the same selectors without adding Mermaid text to DOT.
        let dot = super::render_deck_with_overrides("digraph G { a -> b }", &config).unwrap();
        assert_eq!(dot.manifest.unwrap().slides[0].nodes[0].source_id, "b");
        let source_only = render_deck(source, None).unwrap();
        assert_eq!(source_only.host_deck_applied, None);
        assert_eq!(source_only.manifest.unwrap().slides.len(), 1);
    }

    #[test]
    fn render_deck_surfaces_structured_deck_diagnostics() {
        let _serial = config_guard();
        // Unknown selector: the parser's semantic warning must flow through, structured.
        let output = render_deck(
            "flowchart LR\n%%{deck: {slides: [{id: 's', nodes: ['a', 'ghost']}]}}%%\n  a --> b\n",
            None,
        )
        .expect("render_deck");
        assert!(output.manifest.is_some(), "slide still resolves via 'a'");
        assert!(
            output
                .warnings
                .iter()
                .any(|warning| warning.message.contains("unknown selector 'ghost'")),
            "{:?}",
            output.warnings
        );

        // Unsupported family: SVG renders, manifest null, family warning present.
        let output = render_deck(
            "pie\n%%{deck: {slides: [{id: 's', nodes: ['*']}]}}%%\n  \"A\": 10\n",
            None,
        )
        .expect("render_deck");
        assert!(output.svg.starts_with("<svg"));
        assert!(output.manifest.is_none());
        assert!(
            output
                .warnings
                .iter()
                .any(|warning| warning.message.contains("no addressable elements")),
            "{:?}",
            output.warnings
        );
    }

    #[test]
    fn render_svg_js_uses_same_font_metrics_layout_path_as_render() {
        let _serial = config_guard();
        struct RuntimeConfigGuard(RuntimeConfig);

        impl Drop for RuntimeConfigGuard {
            fn drop(&mut self) {
                write_runtime_config(self.0.clone());
            }
        }

        let original = read_runtime_config();
        let _guard = RuntimeConfigGuard(original.clone());
        let mut updated = original;
        updated.svg = SvgRenderConfig {
            font_size: 28.0,
            avg_char_width: 18.0,
            line_height: 1.4,
            ..updated.svg
        };
        write_runtime_config(updated);

        let input = "flowchart LR\nA[This is a long label that should widen layout]-->B";
        let render_output = render(input);
        let svg_only = render_svg_js(input, None).expect("renderSvg should succeed");

        assert_eq!(svg_only, render_output.svg);
    }

    #[cfg(target_arch = "wasm32")]
    #[test]
    fn capability_matrix_js_returns_matrix_payload() {
        let value = super::capability_matrix_js().expect("capability matrix should serialize");
        let json = value
            .as_string()
            .expect("wasm tests should receive stringifiable payload");
        let payload: serde_json::Value =
            serde_json::from_str(&json).expect("payload should parse as JSON");
        assert_eq!(payload["project"], "frankenmermaid");
        assert_eq!(payload["schema_version"], "1.0.0");
        assert!(
            payload["claims"]
                .as_array()
                .is_some_and(|claims| !claims.is_empty())
        );
    }

    /// Every capability combination must route somewhere sensible (bd-2u0.6 item 3).
    ///
    /// Table-driven because the interesting content is the FALLBACK ladder, and a ladder is only
    /// correct as a whole: asserting the happy path alone would let every degraded environment
    /// collapse to the same answer without a test noticing.
    #[test]
    fn canvas_routing_degrades_one_step_at_a_time() {
        use super::{CanvasTarget, HostCapabilities, choose_canvas_target};

        let cases = [
            (
                HostCapabilities {
                    offscreen_canvas: true,
                    worker: true,
                    canvas_transferred: true,
                },
                CanvasTarget::OffscreenInWorker,
                "everything available",
            ),
            (
                HostCapabilities {
                    offscreen_canvas: true,
                    worker: true,
                    canvas_transferred: false,
                },
                CanvasTarget::SvgInWorker,
                "OffscreenCanvas exists but the transfer did not happen",
            ),
            (
                HostCapabilities {
                    offscreen_canvas: false,
                    worker: true,
                    canvas_transferred: false,
                },
                CanvasTarget::SvgInWorker,
                "no OffscreenCanvas, but parse and layout can still leave the main thread",
            ),
            (
                HostCapabilities {
                    offscreen_canvas: true,
                    worker: false,
                    canvas_transferred: true,
                },
                CanvasTarget::MainThreadCanvas,
                "no worker: an offscreen canvas on the main thread blocks the same event loop",
            ),
            (
                HostCapabilities::default(),
                CanvasTarget::MainThreadCanvas,
                "nothing available",
            ),
        ];

        for (capabilities, expected, why) in cases {
            assert_eq!(
                choose_canvas_target(capabilities),
                expected,
                "{why}: {capabilities:?}"
            );
        }
    }

    /// CONTROL: a missing worker beats a present OffscreenCanvas.
    ///
    /// Stated separately because it is the one ordering a reasonable implementation gets wrong —
    /// `offscreen_canvas` is the more specific-sounding capability, so checking it first is the
    /// natural mistake, and it would route work to an offscreen canvas that still blocks the UI.
    #[test]
    fn a_missing_worker_outranks_a_present_offscreen_canvas() {
        use super::{CanvasTarget, HostCapabilities, choose_canvas_target};

        assert_eq!(
            choose_canvas_target(HostCapabilities {
                offscreen_canvas: true,
                worker: false,
                canvas_transferred: true,
            }),
            CanvasTarget::MainThreadCanvas
        );
    }

    /// The routing decision must survive the wire, like every other worker type.
    #[test]
    fn capabilities_and_target_round_trip_as_json() {
        use super::{CanvasTarget, HostCapabilities, choose_canvas_target};

        let capabilities = HostCapabilities {
            offscreen_canvas: true,
            worker: true,
            canvas_transferred: false,
        };
        let encoded = serde_json::to_string(&capabilities).expect("capabilities serialize");
        assert!(
            encoded.contains("offscreenCanvas") && encoded.contains("canvasTransferred"),
            "capabilities are not camelCase on the wire: {encoded}"
        );
        let decoded: HostCapabilities =
            serde_json::from_str(&encoded).expect("capabilities deserialize");
        assert_eq!(decoded, capabilities);

        let target = choose_canvas_target(capabilities);
        let encoded = serde_json::to_string(&target).expect("target serialize");
        assert!(
            encoded.contains("svgInWorker"),
            "target is not camelCase on the wire: {encoded}"
        );
        assert_eq!(
            serde_json::from_str::<CanvasTarget>(&encoded).expect("target deserialize"),
            target
        );
    }

    /// The JS-facing wrapper must agree with the Rust decision and reject junk.
    ///
    /// The wrapper is where a second implementation would creep in, so it is pinned to the same
    /// function rather than to a restated expectation.
    #[test]
    fn the_exported_target_chooser_matches_the_rust_decision() {
        use super::{HostCapabilities, choose_canvas_target, choose_canvas_target_result};

        for capabilities in [
            HostCapabilities {
                offscreen_canvas: true,
                worker: true,
                canvas_transferred: true,
            },
            HostCapabilities {
                offscreen_canvas: true,
                worker: true,
                canvas_transferred: false,
            },
            HostCapabilities {
                offscreen_canvas: false,
                worker: true,
                canvas_transferred: false,
            },
            HostCapabilities::default(),
        ] {
            let json = serde_json::to_string(&capabilities).expect("serialize");
            let exported =
                choose_canvas_target_result(&json).expect("the wrapper should accept it");
            let expected =
                serde_json::to_string(&choose_canvas_target(capabilities)).expect("expected");
            assert_eq!(exported, expected, "wrapper disagreed for {capabilities:?}");
        }

        assert!(
            choose_canvas_target_result("not json").is_err(),
            "the wrapper accepted malformed capabilities instead of reporting them"
        );
    }

    /// The WASM WebGPU plan must keep the corpus node identity that SVG emits.
    #[test]
    fn webgpu_plan_for_corpus_flowchart_matches_svg_node_identity() {
        let _serial = config_guard();
        const FLOWCHART: &str =
            include_str!("../../fm-cli/tests/fixtures/frankentui_conformance/flowchart_basic.mmd");
        let planned = build_webgpu_plan(FLOWCHART, None).expect("plan corpus flowchart");
        let summary = WebGpuPlanSummary::from(&planned.plan);

        assert!(
            summary.node_instances > 0 && summary.edge_segments > 0 && summary.text_quads > 0,
            "CONTROL FAILED: the corpus flowchart yielded an incomplete WebGPU plan"
        );
        let svg = fm_render_svg::render_svg(&planned.ir);
        for node in &planned.ir.nodes {
            assert!(
                svg.contains(node.id.as_str()),
                "SVG omitted node {:?}; it cannot serve as the reference arm",
                node.id
            );
        }
        assert_eq!(
            summary.node_instances,
            planned.ir.nodes.len(),
            "WebGPU plan and SVG source disagree about the corpus node set"
        );
    }

    #[test]
    fn webgpu_summary_preserves_polygon_only_diagrams() {
        let _serial = config_guard();
        let planned =
            build_webgpu_plan("flowchart LR\nA@{ shape: tri, label: \"Extract\" }\n", None)
                .expect("plan an authored triangle");
        assert_eq!(planned.ir.nodes[0].shape, fm_core::NodeShape::Triangle);
        let summary = WebGpuPlanSummary::from(&planned.plan);
        assert_eq!(summary.node_instances, 0, "no substitute SDF node");
        assert!(summary.node_fill_triangles > 0);
        assert!(summary.text_quads > 0);
        let json = serde_json::to_value(summary).unwrap();
        assert!(json["nodeFillTriangles"].as_u64().unwrap() > 0);
        assert!(json.get("node_fill_triangles").is_none());
    }

    #[test]
    fn browser_link_policy_follows_runtime_and_call_overrides_across_surfaces() {
        use fm_core::MermaidLinkMode;

        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        // Source themes and unrecognized link-looking init keys cannot replace host policy.
        const SOURCE: &str = "%%{init: {\"theme\":\"mermaid\",\"enableLinks\":true,\"linkMode\":\"inline\"}}%%\n\
            flowchart LR\nA[URL only]-->B[Hover]\nB-->C[Callback]\n\
            click A \"https://example.com/a\"\n\
            click B \"https://example.com/b\" \"Hover details\" _self\n\
            click C call inspect() \"Inspect details\"\n";
        for (base, call, mode) in [
            (
                serde_json::json!({}),
                serde_json::json!({}),
                MermaidLinkMode::Off,
            ),
            (
                serde_json::json!({"enableLinks": true}),
                serde_json::json!({}),
                MermaidLinkMode::Inline,
            ),
            (
                serde_json::json!({"enableLinks": true}),
                serde_json::json!({"enableLinks": false}),
                MermaidLinkMode::Off,
            ),
            (
                serde_json::json!({"linkMode": "footnote"}),
                serde_json::json!({}),
                MermaidLinkMode::Footnote,
            ),
            (
                serde_json::json!({"linkMode": "off"}),
                serde_json::json!({"enableLinks": true}),
                MermaidLinkMode::Inline,
            ),
            (
                serde_json::json!({"enableLinks": true}),
                serde_json::json!({"linkMode": "inline", "enableLinks": false}),
                MermaidLinkMode::Off,
            ),
            (
                serde_json::json!({}),
                serde_json::json!({"linkMode": "off", "svg": {"linkMode": "footnote"}}),
                MermaidLinkMode::Footnote,
            ),
            (
                serde_json::json!({"enableLinks": true}),
                serde_json::json!({"svg": {"enableLinks": false}}),
                MermaidLinkMode::Off,
            ),
        ] {
            write_runtime_config(RuntimeConfig::default());
            apply_runtime_init_config(&serde_json::from_value(base).unwrap()).unwrap();
            let runtime_mode = read_runtime_config().svg.link_mode;
            let overrides: RuntimeInitConfig = serde_json::from_value(call.clone()).unwrap();
            let geometry = build_diagram_geometry_with_overrides(SOURCE, &overrides).unwrap();
            assert_eq!(geometry.canvas.link_mode, mode);
            let exported = super::wasm_hit_regions(&geometry);
            assert_eq!(
                exported.len(),
                if mode == MermaidLinkMode::Off { 2 } else { 3 }
            );
            assert_eq!(
                exported.iter().any(|region| region.node_id == "A"),
                mode != MermaidLinkMode::Off
            );
            let hover = exported
                .iter()
                .find(|region| region.node_id == "B")
                .unwrap();
            assert_eq!(
                hover.href.as_deref(),
                (mode != MermaidLinkMode::Off).then_some("https://example.com/b")
            );
            assert_eq!(
                hover.link_target.as_deref(),
                (mode != MermaidLinkMode::Off).then_some("_self")
            );
            assert_eq!(hover.tooltip.as_deref(), Some("Hover details"));
            assert_eq!(
                exported
                    .iter()
                    .find(|region| region.node_id == "C")
                    .unwrap()
                    .callback
                    .as_deref(),
                Some("inspect")
            );

            let mut context = fm_render_canvas::MockCanvas2dContext::new(800.0, 600.0);
            let canvas = fm_render_canvas::render_to_canvas_with_layout(
                &geometry.ir,
                &geometry.layout,
                &mut context,
                &geometry.canvas,
            );
            assert_eq!(
                canvas
                    .hit_regions
                    .iter()
                    .map(WasmHitRegion::from)
                    .collect::<Vec<_>>(),
                exported
            );
            let scene = fm_layout::build_render_scene(&geometry.ir, &geometry.layout);
            let gpu = fm_render_canvas::GpuRenderPlan::from_layout_and_scene_with_config(
                &geometry.ir,
                &geometry.layout,
                &scene,
                &geometry.canvas,
            );
            assert_eq!(gpu.link_mode, mode);

            let prepared = prepare_svg_render_with_overrides(SOURCE, &overrides).unwrap();
            assert_eq!(prepared.svg_config.link_mode, mode);
            let svg = fm_render_svg::render_svg_with_layout(
                &prepared.parsed.ir,
                &prepared.traced_layout.layout,
                &prepared.svg_config,
            );
            assert_eq!(
                svg.contains("href=\"https://example.com/a\""),
                mode == MermaidLinkMode::Inline
            );
            assert_eq!(
                svg.contains("data-link=\"https://example.com/a\""),
                mode == MermaidLinkMode::Footnote
            );
            assert_eq!(svg.contains("https://example.com/b"), hover.href.is_some());
            let response = render_worker_request(&WorkerRenderRequest {
                request_id: 82,
                input: SOURCE.into(),
                config_json: Some(call.to_string()),
            });
            let WorkerRenderResponse::Completed {
                svg: worker_svg, ..
            } = response
            else {
                panic!("configured worker render failed: {response:?}");
            };
            assert_eq!(worker_svg, svg);
            assert_eq!(
                read_runtime_config().svg.link_mode,
                runtime_mode,
                "call overrides must not change the next render"
            );
            let next = build_diagram_geometry(SOURCE, None).unwrap();
            assert_eq!(next.canvas.link_mode, runtime_mode);
            assert_eq!(
                super::wasm_hit_regions(&next)
                    .iter()
                    .any(|region| region.node_id == "A"),
                runtime_mode != MermaidLinkMode::Off,
            );
        }
    }

    #[test]
    fn browser_link_policy_keeps_source_security_precedence() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        const SOURCE: &str = "flowchart LR\nA[Inspect]\n\
            click A \"javascript:alert(1)\" \"Retain hover\"\n";
        for (source_security, call_security, enabled, expected_href) in [
            (None, None, true, true),
            (None, Some("strict"), true, false),
            (Some("strict"), Some("loose"), true, false),
            (Some("loose"), Some("strict"), true, true),
            (Some("loose"), Some("strict"), false, false),
        ] {
            write_runtime_config(RuntimeConfig::default());
            apply_runtime_init_config(
                &serde_json::from_value(serde_json::json!({
                    "securityLevel": "loose", "enableLinks": true,
                }))
                .unwrap(),
            )
            .unwrap();
            let source = source_security.map_or_else(
                || SOURCE.to_string(),
                |level| format!("%%{{init: {{\"securityLevel\":\"{level}\"}}}}%%\n{SOURCE}"),
            );
            let overrides: RuntimeInitConfig = serde_json::from_value(serde_json::json!({
                "securityLevel": call_security,
                "enableLinks": enabled,
            }))
            .unwrap();
            let geometry = build_diagram_geometry_with_overrides(&source, &overrides).unwrap();
            let regions = super::wasm_hit_regions(&geometry);
            assert_eq!(
                regions.iter().any(|region| region.href.is_some()),
                expected_href
            );
            let prepared = prepare_svg_render_with_overrides(&source, &overrides).unwrap();
            let svg = fm_render_svg::render_svg_with_layout(
                &prepared.parsed.ir,
                &prepared.traced_layout.layout,
                &prepared.svg_config,
            );
            assert_eq!(svg.contains("href=\"javascript:alert(1)\""), expected_href);
            if !enabled {
                assert_eq!(
                    regions.len(),
                    1,
                    "disabling a permitted URL keeps its tooltip"
                );
                assert_eq!(regions[0].tooltip.as_deref(), Some("Retain hover"));
            }
        }
    }

    /// SAME-IR COMPARISON: the regions the wasm surface publishes must describe the same
    /// interactive nodes the SVG backend decorates, joined on the id both arms use.
    ///
    /// Before this export, `href`, `callback` and `tooltip` appeared NOWHERE in this crate: a
    /// browser host on the canvas or WebGPU path could not reach `click` at all, while the SVG path
    /// got it for free from the document. That is the same parsed-stored-reachable-by-nobody shape
    /// bd-bk7h found one layer down, and it is invisible unless the two arms are compared.
    #[test]
    fn the_wasm_hit_regions_describe_the_same_interactive_nodes_as_the_svg() {
        let _serial = config_guard();
        let _restore = DefaultRuntimeGuard::new();
        const SOURCE: &str = "flowchart LR\n  A[Alpha] --> B[Beta]\n  B --> C[Gamma]\n  \
                              click A \"https://example.com\" \"Alpha tip\"\n  \
                              click B call doThing() \"Beta tip\"\n";

        // Through the same path `hitRegions` takes, stopping just short of the `JsValue` wrapper:
        // wasm-bindgen's `JsValue` traps outside wasm, so — as with every other export in this
        // crate — a native test drives the inner call. The `Serialize` impl asserted here is
        // literally the one `to_js_value` hands to serde-wasm-bindgen in the browser, so the JSON
        // contract below is the contract a JS host sees.
        let overrides = serde_json::from_value(serde_json::json!({ "enableLinks": true })).unwrap();
        let geometry =
            build_diagram_geometry_with_overrides(SOURCE, &overrides).expect("lay the diagram out");
        let exported = super::wasm_hit_regions(&geometry);
        let json = serde_json::to_value(&exported).expect("regions serialize");
        let regions = json.as_array().expect("an array of regions").clone();

        let svg = fm_render_svg::render_svg_with_layout(
            &geometry.ir,
            &geometry.layout,
            &SvgRenderConfig {
                link_mode: fm_core::MermaidLinkMode::Inline,
                ..Default::default()
            },
        );

        // CONTROL ON THE REFERENCE ARM: if the SVG emitted no tooltips then `click` never reached
        // the IR, and every assertion below would hold vacuously for the wrong reason.
        for tip in ["Alpha tip", "Beta tip"] {
            assert!(
                svg.contains(&format!("title=\"{tip}\"")),
                "CONTROL FAILED: SVG emitted no title={tip:?}, so this fixture cannot compare arms"
            );
        }

        assert_eq!(
            regions.len(),
            2,
            "expected exactly the two interactive nodes, got {regions:?}"
        );

        let alpha = regions
            .iter()
            .find(|r| r["nodeId"] == "A")
            .expect("A is interactive in both arms");
        assert_eq!(alpha["href"], "https://example.com");
        assert_eq!(alpha["tooltip"], "Alpha tip");
        assert!(
            alpha["callback"].is_null(),
            "A declared an href, not a callback"
        );
        // camelCase, not snake_case: this is the published JSON contract a browser host reads.
        assert!(
            alpha.get("linkTarget").is_some() && alpha.get("link_target").is_none(),
            "the JSON contract must be camelCase for a JS host, got {alpha:?}"
        );

        let beta = regions
            .iter()
            .find(|r| r["nodeId"] == "B")
            .expect("B is interactive in both arms");
        assert_eq!(beta["tooltip"], "Beta tip");
        assert!(
            !beta["callback"].is_null(),
            "B declared `call doThing()` and the callback was dropped crossing the boundary"
        );

        // C has no `click`, so it must not be reported — otherwise a host sees the whole diagram as
        // clickable and the filtering this export exists to do lands back on the caller.
        assert!(
            !regions.iter().any(|r| r["nodeId"] == "C"),
            "a node with no `click` was given a region"
        );
        assert!(
            !svg.contains("title=\"Gamma"),
            "CONTROL FAILED: the SVG gave C a tooltip, so C is not the negative case assumed here"
        );

        // The bounds must be the LAYOUT's, not a re-derivation: a region in the wrong place is a
        // defect with no visible symptom until somebody clicks.
        let placed = geometry
            .layout
            .nodes
            .iter()
            .find(|n| geometry.ir.nodes[n.node_index].id.as_str() == "A")
            .expect("A was placed");
        let bounds = alpha["bounds"].as_array().expect("bounds is an array");
        assert_eq!(bounds.len(), 4, "bounds is [x, y, width, height]");
        for (index, expected) in [
            placed.bounds.x,
            placed.bounds.y,
            placed.bounds.width,
            placed.bounds.height,
        ]
        .into_iter()
        .enumerate()
        {
            let actual = bounds[index].as_f64().expect("a number") as f32;
            assert!(
                (actual - expected).abs() < f32::EPSILON,
                "bounds[{index}] was {actual}, the layout placed A at {expected}"
            );
        }
        assert!(
            placed.bounds.width > 0.0 && placed.bounds.height > 0.0,
            "CONTROL FAILED: A has a degenerate box, so matching it proves nothing"
        );
    }

    #[test]
    fn wasm_hit_regions_serialize_sequence_actor_menus() {
        let _serial = config_guard();
        let geometry = build_diagram_geometry(
            "sequenceDiagram\nparticipant A\nparticipant B\nA->>B: request\n\
             link A: Documentation @ https://example.com/docs\n\
             links A: {\"Status\": \"https://example.com/status\"}\n",
            None,
        )
        .expect("sequence geometry");
        let regions = super::wasm_hit_regions(&geometry);
        assert_eq!(regions.len(), 1);
        let json = serde_json::to_value(&regions[0]).expect("browser metadata serializes");
        assert_eq!(json["nodeId"], "A");
        assert_eq!(
            json["menuLinks"],
            serde_json::json!([
                {"label": "Documentation", "url": "https://example.com/docs"},
                {"label": "Status", "url": "https://example.com/status"}
            ])
        );
        assert!(json.get("menu_links").is_none());
        assert!(json["href"].is_null() && json["callback"].is_null());
        // The public metadata is sufficient to choose a menu entry without reparsing source.
        assert!(fm_render_svg::render_svg(&geometry.ir).contains("data-menu-links="));
    }

    /// The WASM WebGPU entrypoint must prepare primitives from the same corpus source that SVG
    /// renders, then a real headless device must paint those node primitives.
    ///
    /// This is intentionally a geometry comparison rather than a pixel diff: SVG text shaping and
    /// raster antialiasing are backend-specific, but a node missing from either plan is an outright
    /// cross-backend correctness failure. The feature gate keeps default WASM consumers from
    /// pulling in the optional device stack.
    #[cfg(feature = "webgpu")]
    #[test]
    fn webgpu_plan_rasterises_the_corpus_flowchart_and_agrees_with_svg_nodes() {
        const FLOWCHART: &str =
            include_str!("../../fm-cli/tests/fixtures/frankentui_conformance/flowchart_basic.mmd");
        let planned = build_webgpu_plan(FLOWCHART, None).expect("plan corpus flowchart");

        assert!(
            !planned.plan.node_instances.is_empty(),
            "CONTROL FAILED: corpus flowchart produced no WebGPU node instances"
        );
        assert!(
            !planned.plan.text_quads.is_empty(),
            "CONTROL FAILED: corpus flowchart produced no WebGPU text primitives"
        );

        let svg = fm_render_svg::render_svg(&planned.ir);
        for node in &planned.ir.nodes {
            assert!(
                svg.contains(node.id.as_str()),
                "SVG omitted node {:?}; it cannot serve as the reference arm",
                node.id
            );
        }
        assert_eq!(
            planned.plan.node_instances.len(),
            planned.ir.nodes.len(),
            "WebGPU plan and SVG source disagree about the corpus node set"
        );

        let gpu = GpuDevice::headless()
            .unwrap_or_else(|error| panic!("headless WebGPU test requires an adapter: {error}"));
        eprintln!(
            "[gpu] adapter={:?} backend={:?}",
            gpu.adapter_name(),
            gpu.backend()
        );

        let pass = InstancePass::new(&gpu, &node_pipeline());
        let bytes = node_instance_bytes(&planned.plan.node_instances);
        let draw = InstanceDraw {
            bounds: &planned.plan.bounds,
            instance_bytes: &bytes,
            instance_count: u32::try_from(planned.plan.node_instances.len())
                .expect("corpus node count fits u32"),
            atlas: None,
        };
        let image = render_instances(&gpu, &pass, &draw, 512, 512).expect("rasterise nodes");
        assert!(
            image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .any(|pixel| pixel[3] > 0),
            "WebGPU rendered a fully transparent image"
        );
        for instance in &planned.plan.node_instances {
            let [node_x, node_y] = instance.center;
            let (x, y) = image.pixel_for(&planned.plan.bounds, node_x, node_y);
            let pixel = image.pixel(x, y).expect("node centre maps into the target");
            assert!(
                pixel[3] > 0,
                "WebGPU omitted node {} at pixel ({x}, {y})",
                instance.node_index
            );
        }
    }

    #[test]
    fn webgpu_labels_retain_resolved_and_authored_font_faces() {
        let _serial = config_guard();
        struct RestoreRuntime(RuntimeConfig);
        impl Drop for RestoreRuntime {
            fn drop(&mut self) {
                write_runtime_config(self.0.clone());
            }
        }
        let _restore = RestoreRuntime(read_runtime_config());
        let mut runtime = RuntimeConfig::default();
        runtime.svg.font_family = "Atlas Test Font, sans-serif".to_string();
        // SVG typography is the resolved source of truth for layout and all raster surfaces.
        runtime.canvas.font_family = "stale canvas font".to_string();
        write_runtime_config(runtime);
        let planned = build_webgpu_plan(
            "flowchart LR\nA[Same] --> B[Same]\nstyle A font-family:monospace,font-weight:700,font-style:italic",
            None,
        )
        .unwrap();
        let node_runs: Vec<_> = planned
            .plan
            .text_runs
            .iter()
            .filter(|run| run.source == GpuTextSource::Node)
            .collect();
        assert_eq!(node_runs.len(), 2);
        let mut first_cells = Vec::new();
        for run in node_runs {
            let node = &planned.ir.nodes[run.node_index as usize];
            let face = &planned.plan.glyph_atlas.faces[run.face_index as usize];
            if node.id == "A" {
                assert_eq!(face.family, "monospace");
                assert_eq!(face.weight, "700");
                assert_eq!(face.style, "italic");
            } else {
                assert_eq!(node.id, "B");
                assert_eq!(face.family, "Atlas Test Font, sans-serif");
                assert_eq!(face.weight, "normal");
                assert_eq!(face.style, "normal");
            }
            let first = &planned.plan.text_quads[run.first_quad as usize];
            let cell = planned
                .plan
                .glyph_atlas
                .cell_for_face(run.face_index, 'S')
                .expect("the resolved face must supply the run's actual glyph");
            assert_eq!(first.uv_min, cell.uv_min);
            first_cells.push(first.uv_min);
        }
        assert_ne!(first_cells[0], first_cells[1]);
    }

    #[test]
    fn webgpu_plan_uses_resolved_size_family_and_multiline_spacing() {
        let _serial = config_guard();
        struct RestoreRuntime(RuntimeConfig);
        impl Drop for RestoreRuntime {
            fn drop(&mut self) {
                write_runtime_config(self.0.clone());
            }
        }
        let _restore = RestoreRuntime(read_runtime_config());
        let mut runtime = RuntimeConfig::default();
        runtime.svg.font_family = "monospace".to_string();
        runtime.svg.font_size = 24.0;
        runtime.svg.line_height = 1.75;
        runtime.canvas.font_size = 9.0;
        runtime.canvas.font_family = "serif".to_string();
        write_runtime_config(runtime);
        let planned = build_webgpu_plan("flowchart LR\n A[\"iiWW<br/><br/>Wi\"]", None).unwrap();
        let runs: Vec<_> = planned
            .plan
            .text_runs
            .iter()
            .filter(|run| run.source == GpuTextSource::Node)
            .collect();
        assert_eq!(
            runs.len(),
            2,
            "authored blank rows must separate the two visible rows"
        );
        let first =
            &planned.plan.text_quads[runs[0].first_quad as usize..][..runs[0].quad_count as usize];
        let second = &planned.plan.text_quads[runs[1].first_quad as usize];
        assert_eq!(first.len(), 4);
        assert!(first.iter().all(|quad| quad.half_extent == [12.0, 12.0]));
        for pair in first.windows(2) {
            assert!((pair[1].center[0] - pair[0].center[0] - 14.4).abs() < 0.001);
        }
        assert!((second.center[1] - first[0].center[1] - 84.0).abs() < 0.001);
        assert!(planned.plan.glyph_atlas.cell_px > 32);
    }

    #[cfg(feature = "webgpu")]
    #[test]
    fn webgpu_text_rejects_missing_or_incomplete_coverage_before_requesting_a_device() {
        let _serial = config_guard();
        let planned = build_webgpu_plan("flowchart LR\nA[Readable labels] --> B", None).unwrap();
        let missing =
            pollster::block_on(super::render_webgpu_pixels(&planned.plan, None, 512, 512));
        assert!(
            missing
                .unwrap_err()
                .contains("requires a rasterized glyph atlas")
        );
        let incomplete = pollster::block_on(super::render_webgpu_pixels(
            &planned.plan,
            Some(&[255]),
            512,
            512,
        ));
        assert!(incomplete.unwrap_err().contains("coverage bytes"));
        let empty = pollster::block_on(super::render_webgpu_pixels(&planned.plan, None, 0, 512));
        assert!(empty.unwrap_err().contains("dimensions must be nonzero"));
    }

    /// THE BROWSER ENTRY POINT'S OWN PATH, exercised natively (bd-2u0.2).
    ///
    /// `renderWebGpuToRgba` is `async` and wasm-only, but the half that does the work —
    /// `render_webgpu_pixels` — is compiled on both targets precisely so it can be tested here. What
    /// this proves is that the browser export is not a separate renderer: it plans through
    /// `build_webgpu_plan`, the same call `planWebGpu` uses, and draws every family in one
    /// submission through the shared device pass.
    ///
    /// The test above renders NODES ONLY, through the per-family path. This renders the WHOLE
    /// diagram, which is what a browser caller receives, and asserts the difference is real: the
    /// composed image must contain strictly more ink than the node pass alone, or the families are
    /// not composing and the browser would get a picture missing its edges and labels.
    #[cfg(feature = "webgpu")]
    #[test]
    fn the_browser_render_path_composes_every_family_for_the_corpus_flowchart() {
        const FLOWCHART: &str =
            include_str!("../../fm-cli/tests/fixtures/frankentui_conformance/flowchart_basic.mmd");
        let planned = build_webgpu_plan(FLOWCHART, None).expect("plan corpus flowchart");

        // CONTROLS: a "whole diagram" claim is empty unless the fixture has more than one family.
        assert!(
            !planned.plan.node_instances.is_empty(),
            "CONTROL FAILED: no nodes"
        );
        assert!(
            !planned.plan.edge_segments.is_empty(),
            "CONTROL FAILED: no edges"
        );
        assert!(
            !planned.plan.text_quads.is_empty(),
            "CONTROL FAILED: no text"
        );

        // This native test verifies GPU composition. Browser letterforms come from Canvas2D;
        // supplying synthetic coverage here explicitly keeps it out of the production path.
        let coverage = fm_render_canvas::gpu_device::solid_coverage(&planned.plan.glyph_atlas);
        let rgba = pollster::block_on(super::render_webgpu_pixels(
            &planned.plan,
            Some(&coverage),
            512,
            512,
        ))
        .unwrap_or_else(|error| panic!("browser render path failed: {error}"));
        assert_eq!(
            rgba.len(),
            512 * 512 * 4,
            "the browser path must return width*height*4 RGBA bytes"
        );

        let composed_ink = rgba.as_chunks::<4>().0.iter().filter(|p| p[3] > 0).count();
        assert!(composed_ink > 0, "the browser path returned a blank image");

        // The node family alone, for comparison, through the per-family path in the same run.
        let gpu = GpuDevice::headless().expect("adapter");
        let pass = InstancePass::new(&gpu, &node_pipeline());
        let bytes = node_instance_bytes(&planned.plan.node_instances);
        let draw = InstanceDraw {
            bounds: &planned.plan.bounds,
            instance_bytes: &bytes,
            instance_count: u32::try_from(planned.plan.node_instances.len()).expect("fits u32"),
            atlas: None,
        };
        let nodes_only = render_instances(&gpu, &pass, &draw, 512, 512).expect("rasterise nodes");
        let nodes_ink = nodes_only
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[3] > 0)
            .count();

        eprintln!("[wasm-gpu] composed={composed_ink}px nodes_only={nodes_ink}px");
        assert!(
            composed_ink > nodes_ink,
            "the browser path painted {composed_ink} pixels and the node pass alone painted \
             {nodes_ink}; a browser caller would be getting nodes without their edges or labels"
        );
    }

    /// CROSS-TARGET DETERMINISM: x86_64 must render byte-identically to wasm32 (bd-1s1g.6).
    ///
    /// The bead asks for layout output compared ACROSS targets. Every determinism test in this
    /// project until now ran on ONE machine and said so, because there was no runner for a second
    /// target. There is one: `pkg/` is a real wasm32-unknown-unknown build of THIS crate, and node
    /// can drive it.
    ///
    /// ⚠️ BOTH SIDES MUST CALL `render_svg_js`, AND THAT IS NOT INTERCHANGEABLE WITH `render`.
    /// `render` reads the runtime config directly; `render_svg_js` merges an optional override and
    /// a theme. Digesting one against the other would compare two FUNCTIONS and report the
    /// difference as a cross-target divergence — a false positive of exactly the kind this bead
    /// must not manufacture. The JS side calls `renderSvg(source)` with no config argument, which
    /// reaches the same default path as `None` here.
    ///
    /// The constants come from `scripts/wasm_cross_target_digest.mjs` run against the wasm bundle.
    /// FNV-1a over the UTF-8 bytes, not `DefaultHasher`: std's hasher is not stable across versions
    /// or targets, so a cross-target golden built on it would differ for reasons unrelated to
    /// floating point.
    ///
    /// WHAT A FAILURE MEANS, in order of likelihood: the wasm bundle in `pkg/` is stale relative to
    /// HEAD (rebuild it with `build-wasm.sh`), a config default diverged between the two entry
    /// points, or — the case this bead is actually about — the two targets genuinely disagree about
    /// floating point. Check them in that order; only the third is a determinism defect.
    /// ⚠️ TAKES `config_guard()`, AND WITHOUT IT THIS TEST IS A FALSE-POSITIVE GENERATOR.
    ///
    /// `render_svg_js` reads `RUNTIME_CONFIG`. While the font-metrics test holds a non-default
    /// config, this one renders under it: run alone it passes, run in the suite it produced
    /// `0xf9c38140c62e9ffa` against the bundle's `0x8835c1df81b8f371`. A global-state leak wearing
    /// the costume of a cross-target divergence — the exact false positive this bead must not
    /// manufacture. Resetting the config from here instead was tried and broke the other test, which
    /// renders twice and compares; the lock is what fixes both directions (bd-vca5l).
    ///
    /// THE BUNDLE IS THE OTHER HALF OF THIS TEST AND IT IS NOT REBUILT AUTOMATICALLY. `pkg/` is a
    /// committed artifact; if it drifts from source these digests describe an older revision:
    ///
    /// ```text
    /// env -u CARGO_TARGET_DIR bash build-wasm.sh
    /// node scripts/wasm_cross_target_digest.mjs
    /// ```
    #[test]
    fn diagram_lens_reemits_a_label_edit_and_refreshes_its_positioned_graph() {
        let lens = DiagramLens::from_source(
            "flowchart TB\n  A[Alpha] --> B[Bravo]\n  A --> C[Charlie]\n",
            LayoutConfig::default(),
        )
        .expect("flowchart lens");
        let mut edited = lens.ir().clone();
        let label = edited
            .nodes
            .iter()
            .find(|node| node.id == "B")
            .and_then(|node| node.label)
            .expect("B has an explicit label");
        edited.labels[label.0].text = "Bravo renamed".to_string();

        let updated = lens.put_ir(&edited).expect("label edit is re-emittable");
        assert!(updated.source().contains("B[Bravo renamed]"));
        assert_eq!(
            updated
                .ir()
                .labels
                .iter()
                .map(|label| label.text.as_str())
                .collect::<Vec<_>>(),
            edited
                .labels
                .iter()
                .map(|label| label.text.as_str())
                .collect::<Vec<_>>(),
            "put must reparse the edited label text"
        );
        assert_eq!(
            updated
                .ir()
                .edges
                .iter()
                .map(|edge| (&edge.from, &edge.to, &edge.arrow, &edge.label))
                .collect::<Vec<_>>(),
            edited
                .edges
                .iter()
                .map(|edge| (&edge.from, &edge.to, &edge.arrow, &edge.label))
                .collect::<Vec<_>>(),
            "put must preserve topology"
        );
        assert_eq!(
            updated.positioned_graph().nodes.len(),
            edited.nodes.len(),
            "the replacement source must be laid out again, not paired with the stale geometry"
        );
    }

    fn reorderable_flowchart(direction: &str, first: &str, second: &str) -> String {
        format!(
            concat!(
                "%%{{init: {{'theme':'forest'}}}}%%\r\n",
                "flowchart {direction}\r\n",
                "  A[Root]\r\n",
                "  %% keep this comment at its source position\r\n",
                "  {first}\r\n",
                "\t{second}  \t\r\n",
                "  A -->|accept| B\r\n",
                "  A -->|reject| C\r\n",
                "  classDef hot fill:#ff8800\r\n",
                "  class B hot\r\n",
                "  style C stroke:#224466\r\n"
            ),
            direction = direction,
            first = first,
            second = second,
        )
    }

    fn lens_sibling_declaration(node_id: &str) -> &'static str {
        match node_id {
            "B" => "B[\"Branch B\"]",
            "C" => "C[Branch C]",
            _ => panic!("unexpected sibling {node_id}"),
        }
    }

    fn lens_sibling_order(lens: &DiagramLens) -> [&'static str; 2] {
        let nodes = &lens.positioned_graph().nodes;
        let b = nodes.iter().find(|node| node.node_id == "B").unwrap();
        let c = nodes.iter().find(|node| node.node_id == "C").unwrap();
        assert_eq!(b.rank, c.rank, "fixture nodes must share a rank");
        let (b_position, c_position) = if matches!(
            lens.ir().direction,
            fm_core::GraphDirection::LR | fm_core::GraphDirection::RL
        ) {
            (b.center.y, c.center.y)
        } else {
            (b.center.x, c.center.x)
        };
        assert_ne!(b_position, c_position, "fixture siblings must not overlap");
        if b_position < c_position {
            ["B", "C"]
        } else {
            ["C", "B"]
        }
    }

    fn reorderable_diagram_lens(direction: &str) -> (DiagramLens, [&'static str; 2]) {
        let initial = DiagramLens::from_source(
            &reorderable_flowchart(direction, "B[\"Branch B\"]", "C[Branch C]"),
            LayoutConfig::default(),
        )
        .unwrap();
        // Auto layout may choose either visual order, independently of declaration order. Start
        // with declarations matching that order so the explicit reverse is always a real edit.
        let original_order = lens_sibling_order(&initial);
        let source = reorderable_flowchart(
            direction,
            lens_sibling_declaration(original_order[0]),
            lens_sibling_declaration(original_order[1]),
        );
        let lens = DiagramLens::from_source(&source, LayoutConfig::default()).unwrap();
        assert_eq!(
            lens_sibling_order(&lens),
            original_order,
            "the fixture must have a stable starting visual order"
        );
        (lens, [original_order[1], original_order[0]])
    }

    fn order_lens_siblings(
        lens: &DiagramLens,
        requested_order: [&str; 2],
    ) -> fm_layout::layout_lens::LayoutLensSnapshot {
        assert_ne!(lens_sibling_order(lens), requested_order);
        let mut edited = lens.positioned_graph().clone();
        for (index, node_id) in requested_order.iter().enumerate() {
            let node = edited
                .nodes
                .iter_mut()
                .find(|node| node.node_id == *node_id)
                .unwrap();
            let position = (index as f32) * 100.0;
            if matches!(
                lens.ir().direction,
                fm_core::GraphDirection::LR | fm_core::GraphDirection::RL
            ) {
                node.center.y = position;
            } else {
                node.center.x = position;
            }
        }
        edited
    }

    fn lens_edge_meanings(ir: &fm_core::MermaidDiagramIr) -> Vec<(String, String, String)> {
        ir.edges
            .iter()
            .map(|edge| {
                let from = ir.resolve_endpoint_node(edge.from).unwrap();
                let to = ir.resolve_endpoint_node(edge.to).unwrap();
                let label = edge
                    .label
                    .map_or("", |label| ir.labels[label.0].text.as_str());
                (
                    ir.nodes[from.0].id.clone(),
                    ir.nodes[to.0].id.clone(),
                    label.to_string(),
                )
            })
            .collect()
    }

    #[test]
    fn diagram_lens_reemits_standalone_sibling_declarations_in_every_direction() {
        for direction in ["TB", "TD", "BT", "LR", "RL"] {
            let (lens, requested_order) = reorderable_diagram_lens(direction);
            let source = lens.source().to_string();
            assert_eq!(
                lens.put_layout(lens.positioned_graph()).unwrap().source(),
                source
            );
            let dragged = order_lens_siblings(&lens, requested_order);

            let updated = lens
                .put_layout(&dragged)
                .expect("standalone declarations can move");
            assert_ne!(
                updated.source(),
                source,
                "the requested permutation must change the source"
            );
            assert_eq!(
                updated.source(),
                reorderable_flowchart(
                    direction,
                    lens_sibling_declaration(requested_order[0]),
                    lens_sibling_declaration(requested_order[1]),
                ),
                "only the declaration tokens should move ({direction})"
            );
            assert_eq!(
                updated
                    .ir()
                    .nodes
                    .iter()
                    .map(|node| node.id.as_str())
                    .collect::<Vec<_>>(),
                ["A", requested_order[0], requested_order[1]]
            );
            assert_eq!(
                lens_edge_meanings(lens.ir()),
                lens_edge_meanings(updated.ir())
            );
            for original in &lens.ir().nodes {
                let current = updated
                    .ir()
                    .nodes
                    .iter()
                    .find(|node| node.id == original.id)
                    .unwrap();
                assert_eq!(current.shape, original.shape);
                assert_eq!(current.classes, original.classes);
                assert_eq!(current.inline_style, original.inline_style);
                assert_eq!(
                    current.label.map(|id| &updated.ir().labels[id.0].text),
                    original.label.map(|id| &lens.ir().labels[id.0].text)
                );
            }
            let fresh =
                DiagramLens::from_source(updated.source(), LayoutConfig::default()).unwrap();
            assert_eq!(updated.positioned_graph(), fresh.positioned_graph());
            assert_eq!(
                updated
                    .put_layout(updated.positioned_graph())
                    .unwrap()
                    .source(),
                updated.source()
            );
            assert_eq!(
                lens.source(),
                source,
                "putback must leave the original snapshot immutable"
            );
        }
    }

    #[test]
    fn diagram_lens_label_edit_after_reordering_uses_the_new_source_spans() {
        let (lens, requested_order) = reorderable_diagram_lens("TB");
        let reordered = lens
            .put_layout(&order_lens_siblings(&lens, requested_order))
            .unwrap();
        assert_ne!(reordered.source(), lens.source());
        let mut edited = reordered.ir().clone();
        let label = edited
            .nodes
            .iter()
            .find(|node| node.id == "B")
            .unwrap()
            .label
            .unwrap();
        edited.labels[label.0].text = "A much longer renamed branch".to_string();

        let updated = reordered.put_ir(&edited).unwrap();
        let declarations = requested_order.map(|node_id| match node_id {
            "B" => "B[\"A much longer renamed branch\"]",
            _ => lens_sibling_declaration(node_id),
        });
        assert_eq!(
            updated.source(),
            reorderable_flowchart("TB", declarations[0], declarations[1])
        );
        assert_eq!(
            lens_edge_meanings(lens.ir()),
            lens_edge_meanings(updated.ir())
        );
        assert_eq!(
            updated.put_ir(updated.ir()).unwrap().source(),
            updated.source()
        );
    }

    #[test]
    fn diagram_lens_rejects_cross_rank_drags_without_mutating_source() {
        let source = reorderable_flowchart("LR", "B[\"Branch B\"]", "C[Branch C]");
        let lens = DiagramLens::from_source(&source, LayoutConfig::default()).unwrap();
        let mut dragged = lens.positioned_graph().clone();
        dragged.nodes[0].center.x += 100.0;
        assert!(matches!(
            lens.put_layout(&dragged),
            Err(DiagramLensError::Layout(
                fm_layout::layout_lens::LayoutLensError::RankAxisMoved(_)
            ))
        ));
        assert_eq!(lens.source(), source);
    }

    #[test]
    fn diagram_lens_refuses_a_drag_that_the_parse_lens_cannot_reemit() {
        let lens = DiagramLens::from_source(
            "flowchart TB\n  A[Alpha] --> B[Bravo]\n  A --> C[Charlie]\n",
            LayoutConfig::default(),
        )
        .expect("flowchart lens");
        let original_source = lens.source().to_string();
        let mut dragged = lens.positioned_graph().clone();
        let sibling_rank = dragged
            .nodes
            .iter()
            .map(|node| node.rank)
            .find(|rank| {
                dragged
                    .nodes
                    .iter()
                    .filter(|node| node.rank == *rank)
                    .count()
                    >= 2
            })
            .expect("fixture has a sibling rank");
        let mut sibling_ids: Vec<String> = dragged
            .nodes
            .iter()
            .filter(|node| node.rank == sibling_rank)
            .map(|node| node.node_id.clone())
            .collect();
        sibling_ids.reverse();
        for (index, node_id) in sibling_ids.iter().enumerate() {
            dragged
                .nodes
                .iter_mut()
                .find(|node| &node.node_id == node_id)
                .expect("sibling exists")
                .center
                .x = (index as f32) * 100.0;
        }

        assert!(
            matches!(
                lens.put_layout(&dragged),
                Err(DiagramLensError::LayoutEditCannotBeReemitted)
            ),
            "returning the old source would falsely report that a drag persisted"
        );
        assert_eq!(lens.source(), original_source);
    }

    #[test]
    fn diagram_lens_reemits_standalone_in_rank_drag_and_refreshes_layout() {
        let lens = DiagramLens::from_source(
            "flowchart TB\n  A[Alpha]\n  B[Bravo]\n  C[Charlie]\n  A --> B\n  A --> C\n",
            LayoutConfig::default(),
        )
        .expect("flowchart lens");
        let mut dragged = lens.positioned_graph().clone();
        let sibling_rank = dragged
            .nodes
            .iter()
            .map(|node| node.rank)
            .find(|rank| {
                dragged
                    .nodes
                    .iter()
                    .filter(|node| node.rank == *rank)
                    .count()
                    >= 2
            })
            .expect("fixture has a sibling rank");
        let mut sibling_ids: Vec<String> = dragged
            .nodes
            .iter()
            .filter(|node| node.rank == sibling_rank)
            .map(|node| node.node_id.clone())
            .collect();
        sibling_ids.reverse();
        for (index, node_id) in sibling_ids.iter().enumerate() {
            dragged
                .nodes
                .iter_mut()
                .find(|node| &node.node_id == node_id)
                .expect("sibling exists")
                .center
                .x = (index as f32) * 100.0;
        }

        let updated = lens
            .put_layout(&dragged)
            .expect("standalone node declarations should re-emit in-rank reorder");
        assert_eq!(
            updated
                .ir()
                .nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            vec!["A", "C", "B"]
        );
        assert!(
            updated.source().find("C[Charlie]").expect("C present")
                < updated.source().find("B[Bravo]").expect("B present"),
            "updated source must place C[Charlie] before B[Bravo]: {}",
            updated.source()
        );
    }

    #[test]
    fn diagram_lens_supports_sequence_class_state_and_er_label_and_layout_edits() {
        // 1. Sequence diagram: label edit + horizontal participant reorder
        let seq_lens = DiagramLens::from_source(
            "sequenceDiagram\n  participant A as Alpha\n  participant B as Bravo\n  A->>B: ping\n",
            LayoutConfig::default(),
        )
        .expect("sequence lens");
        let mut seq_ir = seq_lens.ir().clone();
        let b_label = seq_ir
            .nodes
            .iter()
            .find(|n| n.id == "B")
            .and_then(|n| n.label)
            .expect("B label");
        seq_ir.labels[b_label.0].text = "Bravo V2".to_string();
        let seq_renamed = seq_lens.put_ir(&seq_ir).expect("sequence label put_ir");
        assert!(seq_renamed.source().contains("participant B as Bravo V2"));

        let mut seq_dragged = seq_renamed.positioned_graph().clone();
        // Swap x coordinates of A and B within rank 0
        let a_x = seq_dragged
            .nodes
            .iter()
            .find(|n| n.node_id == "A")
            .unwrap()
            .center
            .x;
        let b_x = seq_dragged
            .nodes
            .iter()
            .find(|n| n.node_id == "B")
            .unwrap()
            .center
            .x;
        seq_dragged
            .nodes
            .iter_mut()
            .find(|n| n.node_id == "A")
            .unwrap()
            .center
            .x = b_x;
        seq_dragged
            .nodes
            .iter_mut()
            .find(|n| n.node_id == "B")
            .unwrap()
            .center
            .x = a_x;
        let seq_reordered = seq_renamed
            .put_layout(&seq_dragged)
            .expect("sequence participant reorder put_layout");
        assert_eq!(
            seq_reordered
                .ir()
                .nodes
                .iter()
                .map(|n| n.id.as_str())
                .collect::<Vec<_>>(),
            vec!["B", "A"]
        );

        // 2. Class diagram: label edit
        let class_lens = DiagramLens::from_source(
            "classDiagram\n  Animal[\"Living creature\"]\n  Dog[\"Canine\"]\n  Animal <|-- Dog\n",
            LayoutConfig::default(),
        )
        .expect("class lens");
        let mut class_ir = class_lens.ir().clone();
        let dog_label = class_ir
            .nodes
            .iter()
            .find(|n| n.id == "Dog")
            .and_then(|n| n.label)
            .expect("Dog label");
        class_ir.labels[dog_label.0].text = "Domestic dog".to_string();
        let class_renamed = class_lens.put_ir(&class_ir).expect("class label put_ir");
        assert!(class_renamed.source().contains("Dog[\"Domestic dog\"]"));

        // 3. State diagram: label edit
        let state_lens = DiagramLens::from_source(
            "stateDiagram-v2\n  state \"Idle State\" as Idle\n  state \"Active State\" as Active\n  Idle --> Active\n",
            LayoutConfig::default(),
        )
        .expect("state lens");
        let mut state_ir = state_lens.ir().clone();
        let idle_label = state_ir
            .nodes
            .iter()
            .find(|n| n.id == "Idle")
            .and_then(|n| n.label)
            .expect("Idle label");
        state_ir.labels[idle_label.0].text = "Waiting State".to_string();
        let state_renamed = state_lens.put_ir(&state_ir).expect("state label put_ir");
        assert!(
            state_renamed
                .source()
                .contains("state \"Waiting State\" as Idle")
        );

        // 4. ER diagram: label edit
        let er_lens = DiagramLens::from_source(
            "erDiagram\n  CUSTOMER[\"Customer Account\"]\n  ORDER[\"Purchase Order\"]\n  CUSTOMER ||--o{ ORDER : places\n",
            LayoutConfig::default(),
        )
        .expect("er lens");
        let mut er_ir = er_lens.ir().clone();
        let cust_label = er_ir
            .nodes
            .iter()
            .find(|n| n.id == "CUSTOMER")
            .and_then(|n| n.label)
            .expect("CUSTOMER label");
        er_ir.labels[cust_label.0].text = "Verified Customer".to_string();
        let er_renamed = er_lens.put_ir(&er_ir).expect("er label put_ir");
        assert!(
            er_renamed
                .source()
                .contains("CUSTOMER[\"Verified Customer\"]")
        );
    }

    #[test]
    fn x86_64_and_wasm32_render_the_same_bytes() {
        let _serial = config_guard();
        struct RuntimeConfigGuard(RuntimeConfig);

        impl Drop for RuntimeConfigGuard {
            fn drop(&mut self) {
                write_runtime_config(self.0.clone());
            }
        }

        // The Node driver starts a fresh WASM instance and never calls `init`, so its runtime is
        // exactly `RuntimeConfig::default()`. Reset the native arm to the same state before any
        // digest comparison. With source and package provenance checked below, a later byte
        // mismatch is then a real target disagreement rather than leaked process-global config.
        let _runtime_config_guard = RuntimeConfigGuard(read_runtime_config());
        write_runtime_config(RuntimeConfig::default());

        // These five files are the versioned code, interface, and metadata package surface. The
        // copied README is deliberately excluded so a documentation-only edit does not require a
        // bundle rebuild. Pinning the combined digest separately from rendered-output digests makes
        // a regenerated or partially rebuilt package fail with an artifact-specific instruction
        // before it can masquerade as a cross-target floating-point difference. Rebuild from the
        // same source revision, then update this digest and the per-fixture digests together after
        // reviewing every generated artifact.
        const EXPECTED_PACKAGE_ARTIFACT_DIGEST: u64 = 0xdd4c_66ae_6863_f106;
        let package_artifacts: [&[u8]; 5] = [
            include_bytes!("../../../pkg/frankenmermaid_bg.wasm"),
            include_bytes!("../../../pkg/frankenmermaid.js"),
            include_bytes!("../../../pkg/frankenmermaid.d.ts"),
            include_bytes!("../../../pkg/frankenmermaid_bg.wasm.d.ts"),
            include_bytes!("../../../pkg/package.json"),
        ];
        let mut package_hash = 0xcbf2_9ce4_8422_2325_u64;
        for artifact in package_artifacts {
            for byte in artifact {
                package_hash ^= u64::from(*byte);
                package_hash = package_hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        assert_eq!(
            package_hash, EXPECTED_PACKAGE_ARTIFACT_DIGEST,
            "the committed pkg artifact set changed or is only partially rebuilt; run the canonical \
             build-wasm.sh, review all five generated files, then update this package digest and \
             the six render digests together"
        );

        assert_package_source_matches_current_inputs();

        const EXPECTED: &[(&str, &str, u64)] = &[
            (
                "flowchart",
                "flowchart TD\n  a[Alpha] --> b[Beta]\n  b --> c[Gamma]\n  c -.--> a\n  b --> d[Delta]\n",
                0x46c3_6dc5_3f11_edf5,
            ),
            (
                "sequence",
                "sequenceDiagram\n  participant A\n  participant B\n  A->>B: hello\n  B-->>A: reply\n",
                0x90ea_4c56_a6a0_fc83,
            ),
            (
                "class",
                "classDiagram\n  class Alpha {\n    +String name\n    +run()\n  }\n  Alpha <|-- Beta\n",
                0x6171_445c_c897_64da,
            ),
            (
                "state",
                "stateDiagram-v2\n  [*] --> Idle\n  Idle --> Busy: start\n  Busy --> Idle: done\n",
                0x00cc_561c_c38f_85a6,
            ),
            (
                "sankey",
                "sankey-beta\nSolar,Grid,60\nWind,Grid,40\nGas,Grid,30\nGrid,Homes,65\nGrid,Industry,45\nGrid,Transport,20\n",
                0x2234_ea7f_995c_fd42,
            ),
            (
                "gantt",
                "gantt\n title Product rollout\n dateFormat YYYY-MM-DD\n axisFormat %Y-%m-%d\n tickInterval 1day\n topAxis\n section Design\n Research :a, 2026-01-01, 3d\n Prototype :b, after a, 4d\n section Engineering\n Implementation :c, after b, 5d\n Review :d, after c, 2d\n",
                0x2d77_7ed2_55a4_ed41,
            ),
        ];

        for (name, source, wasm_digest) in EXPECTED {
            let svg = render_svg_js(source, None).expect("renderSvg should succeed natively");
            let mut hash = 0xcbf2_9ce4_8422_2325_u64;
            for byte in svg.as_bytes() {
                hash ^= u64::from(*byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            assert!(
                svg.len() > 1000,
                "{name}: rendered only {} bytes, so this comparison is vacuous",
                svg.len()
            );
            assert_eq!(
                hash, *wasm_digest,
                "{name}: x86_64 rendered {hash:#018x}, wasm32 rendered {wasm_digest:#018x} \
                 (stale pkg/? config default? or a real cross-target divergence)"
            );
        }
    }

    #[test]
    fn canvas_session_and_navigation_direction_work_for_diagram_surface() {
        assert_eq!(
            super::parse_navigation_direction("ArrowDown"),
            Ok(fm_render_canvas::NavigationDirection::Down)
        );
        assert_eq!(
            super::parse_navigation_direction("left"),
            Ok(fm_render_canvas::NavigationDirection::Left)
        );
        assert!(super::parse_navigation_direction("diagonal").is_err());

        let parsed = fm_parser::parse("flowchart LR\nA --> B");
        let traced = fm_layout::layout_diagram_traced(&parsed.ir);
        let mut session = fm_render_canvas::CanvasSession::default();
        session.set_diagram(
            parsed.ir,
            std::sync::Arc::clone(&traced.layout),
            fm_render_canvas::CanvasRenderConfig::default(),
        );
        let mut ctx = fm_render_canvas::MockCanvas2dContext::new(800.0, 600.0);
        assert!(session.redraw(&mut ctx).is_some());
        assert!(session.select_node("A"));
        assert_eq!(session.selected_node_id(), Some("A"));
        assert!(session.navigate_selection(fm_render_canvas::NavigationDirection::Right));
        assert_eq!(session.selected_node_id(), Some("B"));
        assert!(session.clear_selection());
        assert_eq!(session.selected_node_id(), None);
    }
}
