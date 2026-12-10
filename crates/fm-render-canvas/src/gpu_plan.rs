//! GPU-ready primitive extraction from the shared diagram layout.
//!
//! A browser-side WebGPU encoder can upload these tightly packed instances directly:
//! node instances are suitable for an SDF shape shader and edge instances are suitable
//! for instanced line-segment rendering. Text remains a separate glyph-atlas pass.

use fm_core::{MermaidDiagramIr, NodeShape};
use fm_layout::edge_paths::flatten_connector_command;
use fm_layout::{
    DiagramLayout, LayoutPoint, LayoutRect, MarkerKind, PathCmd, RenderGroup, RenderItem,
    RenderScene,
};
use std::borrow::Cow;

/// Shape discriminator consumed by an SDF node shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum GpuNodeShape {
    Rect = 0,
    RoundedRect = 1,
    Circle = 2,
    Diamond = 3,
    Cylinder = 4,
    Polygon = 5,
    /// A rectangle with semicircular ends, used by measured sequence-number badges.
    Capsule = 6,
}

impl From<NodeShape> for GpuNodeShape {
    fn from(shape: NodeShape) -> Self {
        match shape {
            // bd-7ls21. The shader has no notch or rule primitive, and both shapes ARE rectangles
            // with interior detail, so `Rect` is the honest reduction rather than a wrong shape.
            NodeShape::Rect
            | NodeShape::Note
            | NodeShape::HorizontalBar
            | NodeShape::NotchedRect
            | NodeShape::LinedRect
            | NodeShape::DividedRect
            | NodeShape::NotchedPentagon
            | NodeShape::HorizontalCylinder
            | NodeShape::TaggedRect
            | NodeShape::Document
            | NodeShape::LinedDocument => Self::Rect,
            NodeShape::LightningBolt | NodeShape::Bang | NodeShape::Hourglass => Self::Polygon,
            NodeShape::BlockArrowRight
            | NodeShape::BlockArrowLeft
            | NodeShape::BlockArrowUp
            | NodeShape::BlockArrowDown
            | NodeShape::BlockArrowX
            | NodeShape::BlockArrowY => Self::Polygon,
            NodeShape::CurvedTrapezoid | NodeShape::TaggedDocument | NodeShape::BowTieRect => {
                Self::Rect
            }
            // bd-7ls21's last batch. The window pane and the data store ARE rectangles with
            // interior detail; the braces and the text block have no rectangle in them at all, but
            // the shader has no primitive for a bracket and none for "draw nothing", and the box is
            // where the node's label sits either way. Named separately from the arm above so the
            // reduction is not read as an equivalence.
            NodeShape::WindowPane | NodeShape::DataStore => Self::Rect,
            NodeShape::TextBlock
            | NodeShape::BraceLeft
            | NodeShape::BraceRight
            | NodeShape::Braces => Self::Rect,
            NodeShape::Flag => Self::Rect,
            NodeShape::HalfRoundedRect => Self::RoundedRect,
            NodeShape::StackedDocument | NodeShape::StackedRect => Self::Rect,
            NodeShape::LinedCylinder => Self::Cylinder,
            NodeShape::SmallCircle | NodeShape::FramedCircle => Self::Circle,
            NodeShape::Rounded => Self::RoundedRect,
            NodeShape::Stadium => Self::Capsule,
            NodeShape::Subroutine => Self::Rect,
            NodeShape::Circle | NodeShape::FilledCircle | NodeShape::DoubleCircle => Self::Circle,
            NodeShape::Diamond => Self::Diamond,
            NodeShape::Cylinder => Self::Cylinder,
            NodeShape::Hexagon
            | NodeShape::Asymmetric
            | NodeShape::Trapezoid
            | NodeShape::InvTrapezoid
            | NodeShape::Parallelogram
            | NodeShape::InvParallelogram
            | NodeShape::Triangle
            | NodeShape::FlippedTriangle
            | NodeShape::SlopedRect
            | NodeShape::Pentagon
            | NodeShape::Star
            | NodeShape::Cloud
            | NodeShape::Tag => Self::Polygon,
            NodeShape::CrossedCircle => Self::Circle,
        }
    }
}

/// Theme fill used when the author declared none.
///
/// Mirrors `CanvasRenderConfig::default().node_fill` (`#f8fafc`). Kept as a constant rather than
/// read from the config so this module does not depend on a renderer instance — and pinned by
/// `gpu_theme_defaults_match_the_canvas_config`, because a GPU pass that quietly disagreed with the
/// raster pass about the DEFAULT colour would repaint every unstyled diagram.
pub const DEFAULT_NODE_FILL_RGBA: [f32; 4] = [248.0 / 255.0, 250.0 / 255.0, 252.0 / 255.0, 1.0];
/// Subgraph container fill when the author declared none (bd-dh6cy).
///
/// The RGBA form of `CanvasRenderConfig::cluster_fill` (`#f1f5f9`), so an
/// undeclared subgraph is the same opaque slate on both surfaces. Taken from the raster
/// default rather than invented, because two renderers disagreeing about an UNDECLARED colour is
/// the same defect class as disagreeing about a declared one -- it just has nobody to report it.
pub const DEFAULT_CLUSTER_FILL_RGBA: [f32; 4] = [241.0 / 255.0, 245.0 / 255.0, 249.0 / 255.0, 1.0];

/// Theme stroke used when the author declared none: `#7c8da5`.
pub const DEFAULT_NODE_STROKE_RGBA: [f32; 4] = [124.0 / 255.0, 141.0 / 255.0, 165.0 / 255.0, 1.0];
/// Border width used when the author declared none. Matches `CanvasRenderConfig::node_stroke_width`
/// and the value the shader previously hard-coded, so an undeclared node renders identically to
/// before this became per-instance.
pub const DEFAULT_NODE_STROKE_WIDTH: f32 = 1.5;

/// Border width of a sequence note, which is NOT the node stroke width (bd-adabx).
///
/// `draw_sequence_notes` sets `line_width(1.0)` literally rather than reading
/// `config.node_stroke_width`, so a note's border is thinner than a node's. Planning it with the
/// node width would be a plausible-looking guess that renders a heavier box than the canvas draws.
pub const SEQUENCE_NOTE_STROKE_WIDTH: f32 = 1.0;

/// Dashed fragment perimeters use the same literal pattern as Canvas2D.
pub const SEQUENCE_FRAGMENT_BORDER_DASH: [f32; 2] = [6.0, 4.0];
/// Fragment outlines are deliberately thinner than ordinary node borders.
pub const SEQUENCE_FRAGMENT_STROKE_WIDTH: f32 = 1.0;
/// Fragment labels use the 80% font selected by the Canvas2D renderer.
pub const SEQUENCE_FRAGMENT_FONT_SIZE_PX: f32 = DEFAULT_FONT_SIZE_PX * 0.8;

/// Stroke width of a destroy marker's cross.
///
/// `draw_sequence_lifecycle_markers` sets `line_width(1.5)` literally. That happens to EQUAL
/// `DEFAULT_NODE_STROKE_WIDTH` today, which is a coincidence and not a shared source -- so this is
/// its own constant, and no test asserts the two differ, because they do not.
pub const LIFECYCLE_MARKER_STROKE_WIDTH: f32 = 1.5;

/// State-note boxes use the ordinary node border width in the Canvas2D pass.
///
/// A state note is not a node, so this remains a named source-specific value even though both
/// currently come from the default canvas configuration.
pub const STATE_NOTE_STROKE_WIDTH: f32 = 1.5;

/// State-note text is 80% of the canvas default font size.
pub const STATE_NOTE_FONT_SIZE_PX: f32 = DEFAULT_FONT_SIZE_PX * 0.8;

/// Distance between state-note text baselines, matching the Canvas2D pass.
pub const STATE_NOTE_LINE_HEIGHT: f32 = DEFAULT_FONT_SIZE_PX * 1.2;

/// Axis tick marks use the fixed one-unit stroke from the Canvas2D and SVG passes.
pub const AXIS_TICK_STROKE_WIDTH: f32 = 1.0;

/// Axis labels use 72% of the default text size, matching `draw_axis_ticks`.
pub const AXIS_TICK_FONT_SIZE_PX: f32 = DEFAULT_FONT_SIZE_PX * 0.72;

/// Panel fallbacks use the same quiet surfaces as the Canvas2D theme.
pub const BAND_SECTION_FILL_RGBA: [f32; 4] = DEFAULT_CLUSTER_FILL_RGBA;
pub const BAND_SECTION_STROKE_RGBA: [f32; 4] = DEFAULT_CLUSTER_STROKE_RGBA;
pub const BAND_STROKE_WIDTH: f32 = 1.0;
pub const BAND_LANE_DASH: [f32; 2] = [6.0, 4.0];
pub const BAND_LABEL_FONT_SIZE_PX: f32 = DEFAULT_FONT_SIZE_PX * 0.85;

/// Default subgraph border, which is NOT the node border (bd-adabx).
///
/// Clusters use the lighter `#cbd5e1` border; ordinary nodes use `#7c8da5`.
/// Keep the fallback distinct so a group does not acquire a node's heavier outline.
pub const DEFAULT_CLUSTER_STROKE_RGBA: [f32; 4] =
    [203.0 / 255.0, 213.0 / 255.0, 225.0 / 255.0, 1.0];

/// Dash pattern of a subgraph divider, in layout units.
pub const CLUSTER_DIVIDER_DASH: [f32; 2] = [6.0, 4.0];

/// Stroke width of a subgraph divider: `draw_cluster_dividers` sets `line_width(1.0)`.
pub const CLUSTER_DIVIDER_STROKE_WIDTH: f32 = 1.0;

/// `edge_index` on a segment that is NOT an edge.
///
/// A cross, a divider or a leader line is a line without an edge behind it, and `GpuEdgeSegment`
/// exists to describe lines. Reusing it means one shader and one vertex layout instead of a
/// parallel type -- but the `edge_index` field would then be a lookup key pointing at an unrelated
/// edge, which is the exact defect the text runs' `GpuTextSource` discriminator was added to
/// prevent. The sentinel makes "no edge" explicit and unresolvable rather than plausible.
pub const NO_EDGE_INDEX: u32 = u32::MAX;

/// One node instance for a WebGPU SDF shape pass.
///
/// Field ORDER is the vertex-attribute order a shader declares, so the two `u32` discriminators sit
/// last and the float vectors stay contiguous: `center`, `half_extent`, `fill`, `stroke` occupy a
/// clean 8+8+16+16 bytes before them.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct GpuNodeInstance {
    /// Center position in layout coordinates.
    pub center: [f32; 2],
    /// Half extents in layout coordinates.
    pub half_extent: [f32; 2],
    /// Premultiplied-alpha-free linear RGBA fill, resolved from the author's own styling.
    ///
    /// bd-2u0.2 specifies each node instance carries "fill color, stroke color". Resolved through
    /// the SAME `resolve_node_colors` the Canvas2D pass uses, so `classDef`, `style` and
    /// `inline_style` reach the GPU exactly as they reach the raster path instead of the GPU
    /// inventing a second styling model.
    pub fill: [f32; 4],
    /// Linear RGBA stroke, same resolution rule as [`Self::fill`].
    pub stroke: [f32; 4],
    /// Border width in LAYOUT units, resolved from the author's own styling (bd-lvj3, bd-2u0.2).
    ///
    /// The same units the Canvas2D pass uses: the shader's former `STROKE_WIDTH` constant was
    /// `1.5`, which is exactly `CanvasRenderConfig::node_stroke_width`, so the SDF band is already
    /// measured in the coordinates `half_extent` is in. A declared `stroke-width:4px` therefore
    /// travels here unscaled and the two renderers draw the same border.
    ///
    /// Placed with the floats rather than after `shape` so the vector members stay contiguous, per
    /// the note above; `offset_of!` derives the attribute offset either way, so this is about
    /// padding rather than correctness.
    pub stroke_width: f32,
    /// [`GpuNodeShape`] encoded as a shader-friendly integer.
    pub shape: u32,
    /// Index back into `MermaidDiagramIr::nodes` for labels.
    ///
    /// Retained even though colour no longer needs a lookup: the glyph-atlas text pass still has to
    /// find this node's label, and dropping the back-reference would strand it.
    pub node_index: u32,
}

/// Parse a CSS colour into RGBA floats for a shader, or `None` if it is not one we can honour.
///
/// Accepts hexadecimal and named CSS colors, `rgb()`/`rgba()` and `hsl()`/`hsla()` in both
/// comma-separated and space/slash forms, and `transparent`/`none`. Hue angles accept degrees,
/// radians, gradians and turns. Intrinsic alpha stays separate from element/channel opacity.
///
/// Returning `None` rather than a guess matters more on the GPU than on a canvas: a canvas ignores
/// an unparsable `fillStyle` and keeps the previous colour, but a shader reads whatever bytes are in
/// the buffer, so an invented value becomes a confidently wrong pixel. The caller substitutes the
/// theme default instead.
#[must_use]
pub fn parse_paint_rgba(value: &str) -> Option<[f32; 4]> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let lower = value.to_ascii_lowercase();

    if matches!(lower.as_str(), "transparent" | "none") {
        return Some([0.0, 0.0, 0.0, 0.0]);
    }
    if let Some(rgb) = fm_core::css_named_color_rgb(&lower) {
        let [red, green, blue] = rgb.map(|channel| f32::from(channel) / 255.0);
        return Some([red, green, blue, 1.0]);
    }

    if let Some(hex) = lower.strip_prefix('#') {
        return parse_hex_rgba(hex);
    }

    let (function, arguments) = lower.split_once('(')?;
    if !matches!(function, "rgb" | "rgba" | "hsl" | "hsla") {
        return None;
    }
    let arguments = arguments.strip_suffix(')')?;
    let legacy = arguments.contains(',');
    let (components, alpha) = paint_function_components(arguments, legacy)?;
    let alpha = match alpha {
        Some(value) => paint_number_or_percentage(value, 1.0)?,
        None => 1.0,
    }
    .clamp(0.0, 1.0) as f32;
    let rgb = if matches!(function, "rgb" | "rgba") {
        // Legacy RGB permits either three numbers or three percentages, never a mixture.
        if legacy
            && components
                .iter()
                .any(|value| value.ends_with('%') != components[0].ends_with('%'))
        {
            return None;
        }
        [
            paint_number_or_percentage(components[0], 255.0)?,
            paint_number_or_percentage(components[1], 255.0)?,
            paint_number_or_percentage(components[2], 255.0)?,
        ]
    } else {
        // Saturation/lightness numbers belong only to modern HSL; comma syntax requires %.
        if legacy && components[1..].iter().any(|value| !value.ends_with('%')) {
            return None;
        }
        let hue = paint_hue_degrees(components[0])?;
        let saturation = paint_number_or_percentage(components[1], 100.0)?.max(0.0);
        let lightness = paint_number_or_percentage(components[2], 100.0)?.clamp(0.0, 1.0);
        let amplitude = saturation * lightness.min(1.0 - lightness);
        let channel = |offset: f64| {
            let sector = (hue / 30.0 + offset) % 12.0;
            lightness - amplitude * (sector - 3.0).min(9.0 - sector).clamp(-1.0, 1.0)
        };
        [channel(0.0), channel(8.0), channel(4.0)]
    };
    let [red, green, blue] = rgb.map(|channel| channel.clamp(0.0, 1.0) as f32);
    Some([red, green, blue, alpha])
}

/// Parse exactly three color components and optional alpha without accepting mixed separators.
fn paint_function_components(arguments: &str, legacy: bool) -> Option<([&str; 3], Option<&str>)> {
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

fn paint_number_or_percentage(value: &str, number_scale: f64) -> Option<f64> {
    if let Some(number) = value.strip_suffix('%') {
        Some(paint_number(number)? / 100.0)
    } else {
        Some(paint_number(value)? / number_scale)
    }
}

/// CSS numbers have no internal whitespace or trailing decimal point. Checking the token before
/// parsing also keeps Rust spellings such as `NaN`/`inf` and CSS expressions out of GPU buffers.
fn paint_number(value: &str) -> Option<f64> {
    let bytes = value.as_bytes();
    let mut index = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let integer_start = index;
    while bytes.get(index).is_some_and(u8::is_ascii_digit) {
        index += 1;
    }
    let integer_digits = index - integer_start;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let fraction_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == fraction_start {
            return None;
        }
    } else if integer_digits == 0 {
        return None;
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exponent_start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == exponent_start {
            return None;
        }
    }
    if index != bytes.len() {
        return None;
    }
    value
        .parse::<f64>()
        .ok()
        .filter(|number| number.is_finite())
}

fn paint_hue_degrees(value: &str) -> Option<f64> {
    for (suffix, period) in [
        ("grad", 400.0),
        ("deg", 360.0),
        ("rad", std::f64::consts::TAU),
        ("turn", 1.0),
    ] {
        if let Some(number) = value.strip_suffix(suffix) {
            // Reduce before converting units so a large finite hue cannot overflow its range.
            return Some(paint_number(number)?.rem_euclid(period) / period * 360.0);
        }
    }
    Some(paint_number(value)?.rem_euclid(360.0))
}

/// `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`.
fn parse_hex_rgba(hex: &str) -> Option<[f32; 4]> {
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // No `as` casts: the workspace clippy gate runs with -D warnings, and a shorthand digit is
    // expanded by duplicating the nibble (`#abc` -> `#aabbcc`), which is exact integer work.
    let expand = |i: usize| -> Option<u8> {
        let d = u8::from_str_radix(hex.get(i..i + 1)?, 16).ok()?;
        Some((d << 4) | d)
    };
    let bytes = hex.as_bytes();
    let channels: [u8; 4] = match bytes.len() {
        3 => [expand(0)?, expand(1)?, expand(2)?, 255],
        4 => [expand(0)?, expand(1)?, expand(2)?, expand(3)?],
        6 | 8 => {
            let pair = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
            [
                pair(0)?,
                pair(2)?,
                pair(4)?,
                if bytes.len() == 8 { pair(6)? } else { 255 },
            ]
        }
        _ => return None,
    };
    Some(channels.map(|c| f32::from(c) / 255.0))
}

/// One edge segment for an instanced WebGPU line pass.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct GpuEdgeSegment {
    pub from: [f32; 2],
    pub to: [f32; 2],
    /// Index back into `MermaidDiagramIr::edges`.
    pub edge_index: u32,
    /// Linear RGBA stroke, resolved from `linkStyle` through the same helper the raster pass uses.
    pub color: [f32; 4],
    /// Distance along the whole edge at which this segment STARTS, in layout units (bd-f7ctn),
    /// minus the start offset of this segment's authored dash interval.
    ///
    /// A routed edge becomes one segment per `points.windows(2)` pair, and each fragment computes
    /// its dash phase from its distance along ITS OWN segment. Without this offset every segment
    /// restarts the pattern at zero, so a dotted edge with bends shows the dashes jumping at each
    /// vertex while the SVG and Canvas2D paths draw one continuous `stroke-dasharray` around the
    /// corners. Carrying the accumulated length makes the pattern march unbroken across the joins.
    pub dash_phase: f32,
    /// Dash pattern as `[on, off]` in layout units; `[0.0, 0.0]` means solid.
    ///
    /// Carried because a dotted edge is a SEMANTIC distinction in mermaid, not decoration: `-.->`
    /// and `-->` mean different things to a reader. The plan previously discarded the dash that
    /// `legacy_edge_stroke` returns, so every dotted edge would have reached the GPU solid.
    pub dash: [f32; 2],
    /// Stroke width in layout units, from the SAME `legacy_edge_stroke` rule the Canvas2D pass
    /// uses — bd-2u0.2 calls for "instanced line strips with VARIABLE WIDTH", and a plan that
    /// assumed one width could not draw a `==>` thick edge or a dotted one correctly.
    pub width: f32,
}

/// A filled triangle in diagram coordinates. Area charts use these to retain their
/// quantitative extent, including the lobes on either side of a zero baseline.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct GpuTriangleInstance {
    pub a: [f32; 2],
    pub b: [f32; 2],
    pub c: [f32; 2],
    pub color: [f32; 4],
}

/// Shape of a path-end marker consumed by the marker shader.
///
/// These values intentionally mirror [`MarkerKind`].  The GPU plan receives a render scene, not
/// just semantic edges, so retaining the scene marker kind is the only way to distinguish a UML
/// aggregation diamond from an ordinary arrow without guessing from an edge index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum GpuMarkerKind {
    Arrow = 0,
    Circle = 1,
    Cross = 2,
    Diamond = 3,
    DiamondOpen = 4,
    TriangleOpen = 5,
    Open = 6,
    HalfArrowTop = 7,
    HalfArrowBottom = 8,
    StickArrowTop = 9,
    StickArrowBottom = 10,
    Lollipop = 11,
    LollipopStart = 12,
    /// Fill under an ER zero-cardinality ring; its outline stays in the ER segment pass.
    ErBubble = 13,
}

impl From<MarkerKind> for GpuMarkerKind {
    fn from(value: MarkerKind) -> Self {
        match value {
            MarkerKind::Circle => Self::Circle,
            MarkerKind::Cross => Self::Cross,
            MarkerKind::Diamond => Self::Diamond,
            MarkerKind::DiamondOpen => Self::DiamondOpen,
            MarkerKind::TriangleOpen | MarkerKind::TriangleOpenStart => Self::TriangleOpen,
            MarkerKind::Open => Self::Open,
            MarkerKind::HalfArrowTop => Self::HalfArrowTop,
            MarkerKind::HalfArrowBottom => Self::HalfArrowBottom,
            MarkerKind::StickArrowTop => Self::StickArrowTop,
            MarkerKind::StickArrowBottom => Self::StickArrowBottom,
            MarkerKind::Lollipop => Self::Lollipop,
            MarkerKind::LollipopStart => Self::LollipopStart,
            MarkerKind::None
            | MarkerKind::Arrow
            | MarkerKind::ThickArrow
            | MarkerKind::DottedArrow => Self::Arrow,
            // ER cardinalities are decomposed before this conversion: bars and lenses use the
            // segment pass, while zero bubbles get their own translated fill instance. A complete
            // crow's foot must never fall through to an ordinary arrow.
            MarkerKind::ErOnlyOneStart
            | MarkerKind::ErOnlyOneEnd
            | MarkerKind::ErZeroOrOneStart
            | MarkerKind::ErZeroOrOneEnd
            | MarkerKind::ErOneOrMoreStart
            | MarkerKind::ErOneOrMoreEnd
            | MarkerKind::ErZeroOrMoreStart
            | MarkerKind::ErZeroOrMoreEnd => Self::Arrow,
        }
    }
}

/// One path-end marker for an instanced marker pass.
///
/// The endpoint sits on the path tangent the Canvas2D pass uses. Scene-aware construction selects
/// the marker shape instead of flattening every relation to a triangle.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct GpuArrowheadInstance {
    /// Marker origin in layout coordinates: the tip for arrows, the center for ER bubble fills.
    pub position: [f32; 2],
    /// Facing, in radians, matching `atan2` of the segment it terminates.
    pub angle: f32,
    /// Marker scale in layout units: the head length for arrows, the radius for ER bubble fills.
    pub size: f32,
    /// Index back into `MermaidDiagramIr::edges`.
    pub edge_index: u32,
    /// [`GpuMarkerKind`] selected from the scene path, never inferred from an edge decoration.
    pub kind: u32,
    /// Linear RGBA, matching the segment it terminates.
    ///
    /// A head that kept the theme colour while its line took the author's would be a worse bug than
    /// no colour support at all, because it looks deliberate.
    pub color: [f32; 4],
    /// Fill used by hollow versus filled marker forms.
    pub fill: [f32; 4],
}

/// One filled sector from Canvas2D's pie-chart pass.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct GpuPieWedge {
    pub center: [f32; 2],
    pub radius: f32,
    pub start_angle: f32,
    pub sweep_angle: f32,
    pub fill: [f32; 4],
    pub stroke: [f32; 4],
    pub stroke_width: f32,
    pub slice_index: u32,
}

/// Theme edge stroke used when no `linkStyle` applies: `#64748b`, mirroring
/// `CanvasRenderConfig::default().edge_stroke`. Pinned by
/// `gpu_theme_defaults_match_the_canvas_config`.
pub const DEFAULT_EDGE_STROKE_RGBA: [f32; 4] = [100.0 / 255.0, 116.0 / 255.0, 139.0 / 255.0, 1.0];

/// Theme label colour used for text quads: `#1e293b`, mirroring
/// `CanvasRenderConfig::default().label_color`. Pinned by
/// `gpu_theme_defaults_match_the_canvas_config`.
pub const DEFAULT_LABEL_RGBA: [f32; 4] = [30.0 / 255.0, 41.0 / 255.0, 59.0 / 255.0, 1.0];

/// Label font size in layout units, mirroring `CanvasRenderConfig::default().font_size`.
pub const DEFAULT_FONT_SIZE_PX: f32 = 15.0;

/// Collapse an SVG `stroke-dasharray` to the `[on, off]` pair the edge shader takes.
///
/// A dasharray may have any number of entries; the GPU dash is a two-value pattern, so a longer list
/// is reduced rather than rejected. `[4]` means 4 on, 4 off in SVG, so a single value doubles.
///
/// Returns `None` for a pattern that is entirely zero or negative: that is a solid border, not a
/// dashed one, and a zero-length dash would be divided by in the shader.
#[must_use]
fn dash_pair(pattern: &[f64]) -> Option<[f32; 2]> {
    let on = *pattern.first()? as f32;
    let off = pattern.get(1).map_or(on, |value| *value as f32);
    if !on.is_finite() || !off.is_finite() || on <= 0.0 || off < 0.0 {
        return None;
    }
    Some([on, off])
}

/// Encode a complete SVG dash array as disjoint repeating masks for the existing line shader.
///
/// Each even entry owns one on-interval in the full period. Rendering one ribbon per interval
/// preserves arbitrary and odd-length arrays without tessellating every individual dash: even a
/// tiny pattern on a long connector produces at most one mask per authored on-interval. Odd lists
/// repeat twice, as on Canvas2D, and zero-length entries consume no geometry or iteration budget.
fn edge_dash_masks(pattern: &[f64]) -> Vec<([f32; 2], f32)> {
    if pattern.is_empty() {
        return vec![([0.0, 0.0], 0.0)];
    }
    let count = pattern.len()
        * if pattern.len().is_multiple_of(2) {
            1
        } else {
            2
        };
    let period: f64 = pattern.iter().cycle().take(count).sum();
    if period <= 0.0 || !(period as f32).is_finite() {
        return vec![([0.0, 0.0], 0.0)];
    }
    let mut offset = 0.0;
    let mut masks = Vec::with_capacity(count / 2);
    for (index, &length) in pattern.iter().cycle().take(count).enumerate() {
        if index % 2 == 0 && length as f32 > 0.0 {
            masks.push(([length as f32, (period - length) as f32], offset as f32));
        }
        offset += length;
    }
    masks
}

fn resolved_edge_color(
    ir: &MermaidDiagramIr,
    edge_index: usize,
    config: &crate::CanvasRenderConfig,
) -> [f32; 4] {
    let (stroke, _) = crate::renderer::resolve_edge_style_with_defaults(ir, edge_index, config);
    let mut color = stroke
        .as_deref()
        .and_then(parse_paint_rgba)
        .or_else(|| parse_paint_rgba(&config.edge_stroke))
        .unwrap_or(DEFAULT_EDGE_STROKE_RGBA);
    color[3] *= crate::renderer::resolve_edge_opacity(ir, edge_index).unwrap_or(1.0) as f32;
    color[3] *= crate::renderer::resolve_edge_stroke_opacity(ir, edge_index).unwrap_or(1.0) as f32;
    color
}

fn apply_edge_marker_paint(
    marker: &mut GpuArrowheadInstance,
    ir: &MermaidDiagramIr,
    config: &crate::CanvasRenderConfig,
) {
    let edge_index = marker.edge_index as usize;
    marker.color = resolved_edge_color(ir, edge_index, config);
    marker.fill = if marker.kind == GpuMarkerKind::DiamondOpen as u32
        || marker.kind == GpuMarkerKind::TriangleOpen as u32
        || marker.kind == GpuMarkerKind::ErBubble as u32
    {
        let mut fill = parse_paint_rgba(&config.node_fill).unwrap_or(DEFAULT_NODE_FILL_RGBA);
        fill[3] *= crate::renderer::resolve_edge_opacity(ir, edge_index).unwrap_or(1.0) as f32;
        fill[3] *=
            crate::renderer::resolve_edge_stroke_opacity(ir, edge_index).unwrap_or(1.0) as f32;
        fill
    } else {
        marker.color
    };
}

/// Emit a node's border as dashed segments, carrying arc length across the joins (bd-l3nsf).
///
/// Each segment records the distance at which it STARTS, which is the whole reason this reuses
/// `GpuEdgeSegment`: without that accumulated phase every side would restart the pattern at its own
/// corner and the dashes would visibly jump at all four.
///
/// Curved shapes are approximated by the polyline rather than given their own arc-length function. A
/// node border at diagram scale is a few dozen pixels around, so the chord error of a 32-step
/// approximation is below the width of the stroke drawing it — and it keeps ONE dash implementation
/// for every shape instead of six that can each be wrong differently.
fn push_dashed_border(
    out: &mut Vec<GpuEdgeSegment>,
    bounds: fm_layout::LayoutRect,
    shape: GpuNodeShape,
    stroke: [f32; 4],
    width: f32,
    dash: [f32; 2],
    node_index: usize,
) {
    if width <= 0.0 || stroke[3] <= 0.0 {
        return;
    }
    let points = border_polyline(bounds, shape);
    if points.len() < 2 {
        return;
    }
    let mut phase = 0.0_f32;
    for pair in points.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        out.push(GpuEdgeSegment {
            from,
            to,
            // Indexes NODES here, not edges. The collection it lives in is what says so.
            edge_index: u32::try_from(node_index).unwrap_or(u32::MAX),
            color: stroke,
            dash_phase: phase,
            dash,
            width,
        });
        phase += (to[0] - from[0]).hypot(to[1] - from[1]);
    }
}

/// The closed border of a shape as a polyline, first point repeated last.
fn border_polyline(bounds: fm_layout::LayoutRect, shape: GpuNodeShape) -> Vec<[f32; 2]> {
    let (x, y) = (bounds.x, bounds.y);
    let (w, h) = (bounds.width, bounds.height);
    let (cx, cy) = (x + w * 0.5, y + h * 0.5);
    let (rx, ry) = (w * 0.5, h * 0.5);

    match shape {
        // The four axis extremes.
        GpuNodeShape::Diamond => vec![[cx, y], [x + w, cy], [cx, y + h], [x, cy], [cx, y]],
        // Round shapes as a polygon; 32 steps keeps the chord error under a stroke width at the
        // sizes diagrams actually use.
        GpuNodeShape::Circle | GpuNodeShape::Cylinder => {
            const STEPS: usize = 32;
            let mut points = Vec::with_capacity(STEPS + 1);
            for step in 0..=STEPS {
                let angle = (step as f32) / (STEPS as f32) * std::f32::consts::TAU;
                points.push([angle.cos().mul_add(rx, cx), angle.sin().mul_add(ry, cy)]);
            }
            points
        }
        // Everything else is a rectangle's perimeter. A rounded rect's corner radius is a smaller
        // deviation than the stroke width, so it shares this path rather than earning its own.
        _ => vec![[x, y], [x + w, y], [x + w, y + h], [x, y + h], [x, y]],
    }
}

/// Shapes whose painted geometry is richer than the available SDF primitives.
/// Use the same bodies and details as the shared scene rather than the routing boundary:
/// braces have no fill, open data stores have no side borders, and cylinders have rims.
fn node_uses_shared_path(shape: NodeShape) -> bool {
    matches!(
        shape,
        NodeShape::Hexagon
            | NodeShape::Asymmetric
            | NodeShape::Trapezoid
            | NodeShape::InvTrapezoid
            | NodeShape::Parallelogram
            | NodeShape::InvParallelogram
            | NodeShape::Triangle
            | NodeShape::FlippedTriangle
            | NodeShape::SlopedRect
            | NodeShape::Pentagon
            | NodeShape::Star
            | NodeShape::Tag
            | NodeShape::NotchedRect
            | NodeShape::NotchedPentagon
            | NodeShape::Hourglass
            | NodeShape::LightningBolt
            | NodeShape::Bang
            | NodeShape::Note
            | NodeShape::Document
            | NodeShape::LinedDocument
            | NodeShape::TaggedDocument
            | NodeShape::LinedRect
            | NodeShape::DividedRect
            | NodeShape::TaggedRect
            | NodeShape::WindowPane
            | NodeShape::DataStore
            | NodeShape::BraceLeft
            | NodeShape::BraceRight
            | NodeShape::Braces
            | NodeShape::Cylinder
            | NodeShape::LinedCylinder
            | NodeShape::HorizontalCylinder
            | NodeShape::CurvedTrapezoid
            | NodeShape::BowTieRect
            | NodeShape::Flag
            | NodeShape::HalfRoundedRect
            | NodeShape::BlockArrowRight
            | NodeShape::BlockArrowLeft
            | NodeShape::BlockArrowUp
            | NodeShape::BlockArrowDown
            | NodeShape::BlockArrowX
            | NodeShape::BlockArrowY
    )
}

#[allow(clippy::too_many_arguments)]
fn append_node_path(
    fills: &mut Vec<GpuTriangleInstance>,
    borders: &mut Vec<GpuEdgeSegment>,
    commands: &[PathCmd],
    fill: Option<[f32; 4]>,
    stroke: Option<[f32; 4]>,
    width: f32,
    dash: [f32; 2],
    node_index: usize,
) {
    let mut segments = Vec::new();
    let mut current = None;
    let mut first = None;
    let mut phase = 0.0;
    for command in commands {
        let mut append = |from: LayoutPoint, to: LayoutPoint| {
            let length = (to.x - from.x).hypot(to.y - from.y);
            if !finite_point(&from) || !finite_point(&to) || !length.is_finite() || length <= 0.0 {
                return;
            }
            segments.push((from, to));
            if let Some(color) = stroke.filter(|color| color[3] > 0.0 && width > 0.0) {
                borders.push(GpuEdgeSegment {
                    from: [from.x, from.y],
                    to: [to.x, to.y],
                    edge_index: u32::try_from(node_index).unwrap_or(u32::MAX),
                    color,
                    dash_phase: phase,
                    dash,
                    width,
                });
            }
            phase += length;
        };
        match *command {
            PathCmd::MoveTo { x, y } => {
                first = Some(LayoutPoint { x, y });
                current = first;
                phase = 0.0;
            }
            PathCmd::Close => {
                if let Some((from, to)) = current.zip(first) {
                    append(from, to);
                    current = first;
                }
            }
            command => flatten_connector_command(command, &mut current, &mut append),
        }
    }
    // The same nonzero rule covers concave and crossing outlines without alpha overdraw.
    if let Some(color) = fill.filter(|color| color[3] > 0.0) {
        tessellate_nonzero_fill(&segments, color, fills);
    }
}

/// Clip one triangle of a rounded task bar against the progress cutoff. The intersection
/// has at most four vertices and retains the disjoint coverage of the original fill.
fn push_clipped_progress(
    triangle: GpuTriangleInstance,
    cutoff: f32,
    color: [f32; 4],
    out: &mut Vec<GpuTriangleInstance>,
) {
    let mut polygon = [[0.0; 2]; 4];
    let mut len = 0;
    let mut previous = triangle.c;
    for current in [triangle.a, triangle.b, triangle.c] {
        if (previous[0] < cutoff && current[0] > cutoff)
            || (current[0] < cutoff && previous[0] > cutoff)
        {
            let t = (cutoff - previous[0]) / (current[0] - previous[0]);
            polygon[len] = [cutoff, (current[1] - previous[1]).mul_add(t, previous[1])];
            len += 1;
        }
        if current[0] <= cutoff {
            polygon[len] = current;
            len += 1;
        }
        previous = current;
    }
    for i in 2..len {
        out.push(GpuTriangleInstance {
            a: polygon[0],
            b: polygon[i - 1],
            c: polygon[i],
            color,
        });
    }
}

fn circular_node_bounds(bounds: LayoutRect, shape: NodeShape) -> LayoutRect {
    let radius = match shape {
        NodeShape::Circle
        | NodeShape::FilledCircle
        | NodeShape::DoubleCircle
        | NodeShape::CrossedCircle => bounds.width.min(bounds.height) * 0.5,
        NodeShape::SmallCircle | NodeShape::FramedCircle => fm_core::SMALL_CIRCLE_RADIUS,
        _ => return bounds,
    };
    let center = bounds.center();
    LayoutRect {
        x: center.x - radius,
        y: center.y - radius,
        width: radius * 2.0,
        height: radius * 2.0,
    }
}

/// Composite markers retain their semantic interior strokes. These dimensions follow
/// Canvas2D's shape primitives; node fills remain in the node pass and details in its border pass.
#[allow(clippy::too_many_arguments)]
fn append_node_details(
    nodes: &mut Vec<GpuNodeInstance>,
    borders: &mut Vec<GpuEdgeSegment>,
    shape: NodeShape,
    bounds: LayoutRect,
    node_index: usize,
    fill: [f32; 4],
    stroke: [f32; 4],
    width: f32,
    dash: [f32; 2],
    state_terminal_fill: Option<[f32; 4]>,
) {
    let LayoutRect {
        x,
        y,
        width: w,
        height: h,
    } = bounds;
    let center = bounds.center();
    let mut line = |from, to| {
        if width <= 0.0 || stroke[3] <= 0.0 {
            return;
        }
        borders.push(GpuEdgeSegment {
            from,
            to,
            edge_index: u32::try_from(node_index).unwrap_or(u32::MAX),
            color: stroke,
            dash_phase: 0.0,
            dash,
            width,
        });
    };
    match shape {
        NodeShape::Subroutine => {
            line([x + 8.0, y], [x + 8.0, y + h]);
            line([x + w - 8.0, y], [x + w - 8.0, y + h]);
        }
        NodeShape::CrossedCircle => {
            let offset = w.min(h) * 0.5 * 0.707;
            line(
                [center.x - offset, center.y - offset],
                [center.x + offset, center.y + offset],
            );
            line(
                [center.x + offset, center.y - offset],
                [center.x - offset, center.y + offset],
            );
        }
        NodeShape::DoubleCircle | NodeShape::FramedCircle => {
            let radius = if shape == NodeShape::FramedCircle {
                fm_core::FRAMED_CIRCLE_INNER_RADIUS
            } else {
                let outer = w.min(h) * 0.5;
                (outer - 4.0).max(outer * 0.5)
            };
            let inner_bounds = LayoutRect {
                x: center.x - radius,
                y: center.y - radius,
                width: radius * 2.0,
                height: radius * 2.0,
            };
            nodes.push(GpuNodeInstance {
                center: [center.x, center.y],
                half_extent: [radius; 2],
                fill: if shape == NodeShape::FramedCircle {
                    fill
                } else {
                    state_terminal_fill.unwrap_or([0.0; 4])
                },
                stroke,
                stroke_width: if dash == [0.0; 2] { width } else { 0.0 },
                shape: GpuNodeShape::Circle as u32,
                node_index: u32::try_from(node_index).unwrap_or(u32::MAX),
            });
            if dash != [0.0; 2] {
                push_dashed_border(
                    borders,
                    inner_bounds,
                    GpuNodeShape::Circle,
                    stroke,
                    width,
                    dash,
                    node_index,
                );
            }
        }
        _ => {}
    }
}

/// Horizontal advance for one glyph under the default sans-serif preset.
/// Configured plans use `FontMetrics` directly so monospace and other presets retain their widths.
#[must_use]
pub fn glyph_advance(glyph: char, font_px: f32) -> f32 {
    font_px
        * fm_core::FontPreset::SansSerif.avg_char_ratio()
        * fm_core::CharWidthClass::classify(glyph).multiplier()
}

/// Advance for a whole run: the sum of its glyphs', left to right.
///
/// Summed in the same order and with the same terms as `FontMetrics::estimate_width`, so the two
/// agree exactly rather than approximately — pinned by
/// `the_gpu_run_width_equals_the_metric_layout_sized_the_box_with`.
#[must_use]
pub fn run_advance(text: &str, font_px: f32) -> f32 {
    text.chars()
        .filter(|c| !c.is_control())
        .map(|c| glyph_advance(c, font_px))
        .sum()
}

/// A raster face shared by text runs, independently of their layout font size.
///
/// Family, weight and style all participate in the atlas key: an italic `a` cannot sample the
/// upright `a`'s cell. Font size stays on the quad, so differently sized runs can share one face.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphFace {
    pub family: String,
    pub weight: String,
    pub style: String,
}

impl Default for GlyphFace {
    fn default() -> Self {
        Self::new("sans-serif")
    }
}

impl GlyphFace {
    /// The normal, upright face from a CSS family stack.
    #[must_use]
    pub fn new(family: &str) -> Self {
        Self {
            family: if family.trim().is_empty() {
                "sans-serif".to_string()
            } else {
                family.to_string()
            },
            weight: "normal".to_string(),
            style: "normal".to_string(),
        }
    }

    fn from_render_font(font: &fm_layout::RenderFont, base: &Self) -> Self {
        Self {
            family: font.family().unwrap_or(&base.family).to_owned(),
            weight: font.weight().unwrap_or(&base.weight).to_owned(),
            style: font.style().unwrap_or(&base.style).to_owned(),
        }
    }

    /// Resolve the same declared components and semantic defaults as Canvas2D's node text.
    fn for_node(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        weight: Option<&str>,
        style: Option<&str>,
    ) -> Self {
        let fallback = crate::renderer::DeclaredNodeFont::default();
        let declared = node_fonts.get(index).unwrap_or(&fallback);
        Self {
            family: declared.family.as_ref().unwrap_or(&base.family).clone(),
            weight: declared
                .weight
                .or(weight)
                .unwrap_or(&base.weight)
                .to_string(),
            style: declared.style.or(style).unwrap_or(&base.style).to_string(),
        }
    }

    fn for_icon(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        text: &fm_layout::shapes::NodeIconText,
    ) -> Self {
        let mut face = Self::for_node(node_fonts, index, base, None, None);
        if text.monospace {
            face.family = "monospace".to_owned();
        }
        face
    }

    fn with_markdown(&self, style: crate::renderer::MarkdownLabelStyle) -> Self {
        Self {
            family: if style.code {
                "monospace".to_string()
            } else {
                self.family.clone()
            },
            weight: if style.bold {
                "700".to_string()
            } else {
                self.weight.clone()
            },
            style: if style.italic {
                "italic".to_string()
            } else {
                self.style.clone()
            },
        }
    }

    fn for_event_model_row(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        row: usize,
    ) -> Self {
        let declared = Self::for_node(node_fonts, index, base, None, None);
        let font = fm_layout::RenderFont::new(
            Some(&declared.family),
            Some(&declared.weight),
            Some(&declared.style),
        )
        .for_event_model_row(row);
        Self::from_render_font(&font, &declared)
    }

    fn for_class_row(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        row: &fm_core::ClassCompartmentRow,
    ) -> Self {
        Self::for_node(
            node_fonts,
            index,
            base,
            (row.kind == fm_core::ClassCompartmentRowKind::Name).then_some("600"),
            row.italic.then_some("italic"),
        )
    }

    fn for_er_row(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        row: &fm_core::ErCardText,
    ) -> Self {
        Self::for_node(
            node_fonts,
            index,
            base,
            row.emphasized.then_some("bold"),
            None,
        )
    }

    fn for_c4_row(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        row: &fm_core::C4CardRow,
    ) -> Self {
        Self::for_node(
            node_fonts,
            index,
            base,
            (row.kind == fm_core::C4CardRowKind::Name).then_some("600"),
            None,
        )
    }

    fn for_requirement_row(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        row: &fm_core::RequirementCardRow,
    ) -> Self {
        Self::for_node(
            node_fonts,
            index,
            base,
            (row.kind == fm_core::RequirementCardRowKind::Name).then_some("bold"),
            (row.kind == fm_core::RequirementCardRowKind::Stereotype).then_some("italic"),
        )
    }

    fn for_kanban_row(
        node_fonts: &[crate::renderer::DeclaredNodeFont],
        index: usize,
        base: &Self,
        row: &fm_core::KanbanCardRow,
    ) -> Self {
        Self::for_node(
            node_fonts,
            index,
            base,
            (row.kind == fm_core::KanbanCardRowKind::Title).then_some("600"),
            None,
        )
    }

    fn for_cluster_row(
        base: &Self,
        caption: &fm_layout::cluster_caption::ClusterCaptionLayout,
        row: &fm_layout::cluster_caption::ClusterCaptionRow,
    ) -> Self {
        Self {
            family: caption
                .font_family
                .clone()
                .unwrap_or_else(|| base.family.clone()),
            weight: caption.row_weight(row).to_string(),
            style: caption.font_style.unwrap_or(&base.style).to_string(),
        }
    }
}

/// One glyph's cell in the atlas texture.
///
/// UVs are normalised, so the shader samples without knowing the texture size, and the browser side
/// is free to rasterise at whatever device pixel ratio it likes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlyphCell {
    /// Index into [`GlyphAtlasPlan::faces`].
    pub face_index: u32,
    pub glyph: char,
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
}

/// A deterministic glyph atlas layout for one diagram (bd-2u0.2 component 3).
///
/// This plans the atlas; it does not rasterise. Rasterisation belongs on the browser side, where a
/// 2D context can draw each glyph into the texture — the same split FrankenTUI uses. What must be
/// decided HERE is which glyphs the diagram needs and where each one lives, because the quads in
/// [`GpuRenderPlan::text_quads`] carry UVs into this layout and both have to agree.
///
/// Deterministic by construction: faces use a `BTreeMap` and their glyphs use `BTreeSet`s, so the
/// atlas for a given diagram is byte-identical across runs. A hash-ordered atlas would reshuffle
/// UVs between two renders of the same document and make any golden comparison useless.
#[derive(Debug, Clone, PartialEq)]
pub struct GlyphAtlasPlan {
    /// Requested raster faces in deterministic lexical order.
    pub faces: Vec<GlyphFace>,
    /// Side of one square cell, in texture pixels.
    pub cell_px: u32,
    /// Cells per row.
    pub columns: u32,
    /// Total rows used.
    pub rows: u32,
    /// Texture dimensions in pixels.
    pub texture_px: [u32; 2],
    /// Distance from the TOP of a cell to the shared glyph baseline, in texture pixels.
    ///
    /// One value for the whole atlas: every cell is the same square and every face fits its own
    /// ascent/descent around this shared baseline. A per-glyph baseline would be a contradiction
    /// in terms — a baseline is precisely the line glyphs share.
    ///
    /// This is what makes a rasterised atlas typographic rather than merely populated. Centring each
    /// glyph in its cell — the obvious placement, and what this crate did first — aligns the MIDDLE
    /// of every letter instead of its foot, so `x` and `g` sit at the same height and a word appears
    /// to bounce. Placing ink relative to a shared baseline makes `g` hang below the line `x` rests
    /// on, which is what the SVG and Canvas2D backends do.
    ///
    /// A convention, not a measurement: this struct is built without a font, so it cannot ask for
    /// real ascent metrics. [`GLYPH_BASELINE_RATIO`] carries the reasoning, and
    /// `glyph_raster::fitted_pixel_size` scales a supplied face so its ascent lands exactly here.
    pub baseline_px: f32,
    /// Cells, sorted by `(face_index, glyph)` — binary-searchable and stable.
    pub cells: Vec<GlyphCell>,
}

/// Where the baseline sits inside a cell, as a fraction of the cell's height.
///
/// 0.8 is close to the ascent share of a text face's line box, so it is a convention rather than an
/// arbitrary number: the remaining 0.2 is the descender space that lets `g`, `p` and `y` hang below
/// the line without leaving their own cell and bleeding into a neighbour's.
///
/// It is a CONVENTION and faces differ. DejaVu Sans wants a hair more descender room than 0.2 of the
/// cell, and loses a sub-pixel sliver from its deepest glyph as a result. The ratio is deliberately
/// NOT tuned to any one face — that would simply move the mismatch to the next font — so
/// `glyph_raster::baseline_fits_font` reports the shortfall and `AtlasCoverage::clipped` names the
/// glyphs it actually cost.
pub const GLYPH_BASELINE_RATIO: f32 = 0.8;

impl GlyphAtlasPlan {
    /// Plan an atlas covering every glyph in `texts`.
    ///
    /// A square-ish grid rather than a tight shelf pack: every cell is the same size, so the
    /// packing problem a shelf packer solves does not exist here, and a grid is reproducible.
    #[must_use]
    pub fn for_texts<'a, I>(texts: I, cell_px: u32) -> Self
    where
        I: IntoIterator<Item = &'a str>,
    {
        Self::for_styled_texts(
            texts.into_iter().map(|text| (GlyphFace::default(), text)),
            cell_px,
        )
    }

    /// Plan only the face/glyph combinations that the text actually requests.
    ///
    /// Deduplication is per face. This avoids allocating every character in every family when a
    /// diagram contains many separately styled nodes, while keeping UVs independent of traversal
    /// order. Repeating a face or a label does not add cells.
    #[must_use]
    pub fn for_styled_texts<'a, I>(texts: I, cell_px: u32) -> Self
    where
        I: IntoIterator<Item = (GlyphFace, &'a str)>,
    {
        let mut faces: std::collections::BTreeMap<GlyphFace, std::collections::BTreeSet<char>> =
            std::collections::BTreeMap::new();
        for (face, text) in texts {
            let glyphs = faces.entry(face).or_default();
            for glyph in text.chars() {
                // Control characters have no raster; a newline is a layout instruction, not ink.
                if !glyph.is_control() {
                    glyphs.insert(glyph);
                }
            }
        }

        let count = u32::try_from(
            faces
                .values()
                .map(std::collections::BTreeSet::len)
                .sum::<usize>(),
        )
        .unwrap_or(u32::MAX);
        if count == 0 || cell_px == 0 {
            return Self {
                faces: faces.into_keys().collect(),
                cell_px,
                columns: 0,
                rows: 0,
                texture_px: [0, 0],
                baseline_px: 0.0,
                cells: Vec::new(),
            };
        }

        // Square-ish grid: ceil(sqrt(count)) columns.
        let mut columns = 1_u32;
        while columns * columns < count {
            columns += 1;
        }
        let rows = count.div_ceil(columns);
        let texture_px = [columns * cell_px, rows * cell_px];

        let width = f32::from(u16::try_from(texture_px[0]).unwrap_or(u16::MAX));
        let height = f32::from(u16::try_from(texture_px[1]).unwrap_or(u16::MAX));
        let cell = f32::from(u16::try_from(cell_px).unwrap_or(u16::MAX));

        let mut cells = Vec::with_capacity(count as usize);
        let glyphs = faces.values().enumerate().flat_map(|(face_index, glyphs)| {
            glyphs.iter().map(move |&glyph| (face_index as u32, glyph))
        });
        for (index, (face_index, glyph)) in glyphs.enumerate() {
            let i = u32::try_from(index).unwrap_or(u32::MAX);
            let col = f32::from(u16::try_from(i % columns).unwrap_or(u16::MAX));
            let row = f32::from(u16::try_from(i / columns).unwrap_or(u16::MAX));
            let x0 = (col * cell) / width;
            let y0 = (row * cell) / height;
            let x1 = ((col + 1.0) * cell) / width;
            let y1 = ((row + 1.0) * cell) / height;
            cells.push(GlyphCell {
                face_index,
                glyph,
                uv_min: [x0, y0],
                uv_max: [x1, y1],
            });
        }

        Self {
            faces: faces.into_keys().collect(),
            cell_px,
            columns,
            rows,
            texture_px,
            baseline_px: cell * GLYPH_BASELINE_RATIO,
            cells,
        }
    }

    /// The cell in the first face for a uniform-font caller. Multi-face callers use
    /// [`Self::cell_for_face`] with the face recorded by their text run.
    #[must_use]
    pub fn cell(&self, glyph: char) -> Option<&GlyphCell> {
        self.cell_for_face(0, glyph)
    }

    /// Resolve a raster face without depending on the order in which labels were collected.
    #[must_use]
    pub fn face_index(&self, face: &GlyphFace) -> Option<u32> {
        self.faces
            .binary_search(face)
            .ok()
            .and_then(|index| index.try_into().ok())
    }

    /// The cell for one exact face/glyph pair.
    #[must_use]
    pub fn cell_for_face(&self, face_index: u32, glyph: char) -> Option<&GlyphCell> {
        self.cells
            .binary_search_by_key(&(face_index, glyph), |candidate| {
                (candidate.face_index, candidate.glyph)
            })
            .ok()
            .and_then(|index| self.cells.get(index))
    }
}

/// One textured quad: a single glyph placed in layout space.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct GpuTextQuad {
    /// Centre of the glyph cell in layout coordinates.
    pub center: [f32; 2],
    /// Half extents in layout coordinates.
    pub half_extent: [f32; 2],
    pub uv_min: [f32; 2],
    pub uv_max: [f32; 2],
    pub color: [f32; 4],
    /// Which [`GpuTextRun`] this glyph belongs to.
    pub run_index: u32,
}

/// One drawn text run — the GPU counterpart of a single Canvas2D `fill_text` call.
///
/// Kept alongside the per-glyph quads because a run is the unit the raster pass draws in, so it is
/// the unit an equivalence check can compare. Counting quads instead would compare glyphs against
/// runs and never agree.
/// The name in a sequence foot-row header, resolved from the node it mirrors (bd-adabx).
///
/// The head row and the foot row name the same participant, so both read the IR node: its label if
/// it has one, else its id, and only then the layout box's own id as a last resort. Resolving them
/// from one source is what stops the foot row drifting from the head.
///
/// ONE helper for the atlas fill and the quad pass, for the reason recorded on bd-qj46q: a glyph
/// that never reached the atlas emits no quad and the run vanishes silently.
fn mirror_header_label<'a>(
    ir: &'a MermaidDiagramIr,
    node_box: &'a fm_layout::LayoutNodeBox,
) -> &'a str {
    ir.nodes
        .get(node_box.node_index)
        .map_or(node_box.node_id.as_str(), |node| {
            node.label
                .and_then(|label_id| ir.labels.get(label_id.0))
                .map_or(node.id.as_str(), |label| label.text.as_str())
        })
}

/// A cardinality's anchor: inset from its OWN endpoint, along the edge (bd-2ogh5, the GPU twin of the raster bead bd-rk14).
///
/// Each number goes by the end it belongs to, since which end carries `1` and which carries `many`
/// is the entire content. A zero-length first segment has no direction to inset along, so the text
/// sits on the point rather than being pushed to NaN by a divide by zero.
fn cardinality_anchor(from: LayoutPoint, toward: LayoutPoint, inset: f32) -> (f32, f32) {
    let (dx, dy) = (toward.x - from.x, toward.y - from.y);
    let len = (dx * dx + dy * dy).sqrt();
    if len > 0.0 {
        (from.x + (dx / len) * inset, from.y + (dy / len) * inset)
    } else {
        (from.x, from.y)
    }
}

/// Emit one centred text run, or nothing if it would be empty (bd-qj46q, bd-2ogh5).
///
/// ONE place where a glyph missing from the atlas is handled, because that is the failure that does
/// not announce itself: the loop skips uncelled glyphs, so a run whose text never reached
/// `GlyphAtlasPlan::for_texts` emits zero quads and the plan looks structurally correct while
/// rendering nothing. Three callers now share this, and every one of them must also have fed its
/// text into the atlas chain.
///
/// Centred on the anchor because that is what the raster pass does for both edge labels (a centred
/// label plate) and cardinalities (`TextAlign::Center` with a `Middle` baseline).
struct TextSink<'a> {
    atlas: &'a GlyphAtlasPlan,
    face_index: u32,
    quads: &'a mut Vec<GpuTextQuad>,
    runs: &'a mut Vec<GpuTextRun>,
    metrics: &'a fm_core::FontMetrics,
}

impl TextSink<'_> {
    /// Reborrow the sink for one resolved face; the caller's default face is unchanged.
    fn with_face<'a>(
        &'a mut self,
        face: &GlyphFace,
        metrics: &'a fm_core::FontMetrics,
    ) -> TextSink<'a> {
        TextSink {
            atlas: self.atlas,
            face_index: self
                .atlas
                .face_index(face)
                .expect("text face was collected into the atlas"),
            quads: &mut *self.quads,
            runs: &mut *self.runs,
            metrics,
        }
    }

    fn push_centred(
        &mut self,
        text: &str,
        center: (f32, f32),
        color: [f32; 4],
        source: GpuTextSource,
        index: usize,
    ) {
        self.push_centred_with_font(text, center, self.metrics.font_size(), color, source, index);
    }

    /// Keep an icon inside its shared footprint when the scalar atlas cannot shape a joined
    /// sequence. Every code point remains available; only the complete run's geometry scales.
    fn push_icon_text(
        &mut self,
        text: &str,
        center: (f32, f32),
        font_px: f32,
        width: f32,
        color: [f32; 4],
        index: usize,
    ) {
        let first_quad = self.quads.len();
        self.push_centred_with_font(text, center, font_px, color, GpuTextSource::NodeIcon, index);
        if !width.is_finite() || width <= 0.0 {
            return;
        }
        let half_width = self.quads[first_quad..]
            .iter()
            .map(|quad| (quad.center[0] - center.0).abs() + quad.half_extent[0])
            .fold(0.0_f32, f32::max);
        if !half_width.is_finite() || half_width <= width * 0.5 {
            return;
        }
        let scale = width * 0.5 / half_width;
        if !scale.is_finite() || scale <= 0.0 {
            return;
        }
        for quad in &mut self.quads[first_quad..] {
            quad.center[0] = (quad.center[0] - center.0).mul_add(scale, center.0);
            quad.center[1] = (quad.center[1] - center.1).mul_add(scale, center.1);
            quad.half_extent[0] *= scale;
            quad.half_extent[1] *= scale;
        }
    }

    /// Centre the complete label block, preserving authored rows and empty interior lines.
    fn push_centred_with_font(
        &mut self,
        text: &str,
        center: (f32, f32),
        font_px: f32,
        color: [f32; 4],
        source: GpuTextSource,
        index: usize,
    ) {
        self.push_centred_multiline(
            text,
            center,
            font_px,
            font_px * self.metrics.config().line_height,
            color,
            source,
            index,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn push_centred_multiline(
        &mut self,
        text: &str,
        center: (f32, f32),
        font_px: f32,
        line_height: f32,
        color: [f32; 4],
        source: GpuTextSource,
        index: usize,
    ) {
        let rows = text.lines().count().max(1);
        let first_y = center.1 - (rows - 1) as f32 * line_height * 0.5;
        for (row, line) in text.lines().enumerate() {
            self.push_line(
                line,
                (center.0, first_y + row as f32 * line_height),
                font_px,
                color,
                source,
                index,
                crate::TextAlign::Center,
            );
        }
    }

    /// Keep every C4 relationship row in one centred block, with an italic technology face.
    #[allow(clippy::too_many_arguments)]
    fn push_edge_caption(
        &mut self,
        caption: &fm_core::GraphEdgeCaption<'_>,
        center: (f32, f32),
        font_px: f32,
        line_height: f32,
        color: [f32; 4],
        edge_index: usize,
        technology_face: &GlyphFace,
    ) {
        let rows = caption.line_count().max(1);
        let first_y = center.1 - (rows - 1) as f32 * line_height * 0.5;
        let label_rows = caption.label.lines().count();
        let label_face = self.face_index;
        for (row, line) in caption.lines().enumerate() {
            if row >= label_rows {
                self.face_index = self
                    .atlas
                    .face_index(technology_face)
                    .expect("technology face was collected into the atlas");
            }
            self.push_line(
                line,
                (center.0, first_y + row as f32 * line_height),
                font_px,
                color,
                GpuTextSource::Edge,
                edge_index,
                crate::TextAlign::Center,
            );
        }
        self.face_index = label_face;
    }

    /// Emit one left-aligned text run at the raster pass's anchor point.
    fn push_left(
        &mut self,
        text: &str,
        anchor: (f32, f32),
        font_px: f32,
        color: [f32; 4],
        source: GpuTextSource,
        index: usize,
    ) {
        self.push_line(
            text,
            anchor,
            font_px,
            color,
            source,
            index,
            crate::TextAlign::Left,
        );
    }

    /// Emit one right-aligned text run at the raster pass's anchor point.
    fn push_right(
        &mut self,
        text: &str,
        anchor: (f32, f32),
        font_px: f32,
        color: [f32; 4],
        source: GpuTextSource,
        index: usize,
    ) {
        self.push_line(
            text,
            anchor,
            font_px,
            color,
            source,
            index,
            crate::TextAlign::Right,
        );
    }

    /// All text sources use the configured font preset, including fixed-width faces. Square
    /// drawing quads are independent of the pen advance so narrow letters are not squeezed.
    #[allow(clippy::too_many_arguments)]
    fn push_line(
        &mut self,
        text: &str,
        anchor: (f32, f32),
        font_px: f32,
        color: [f32; 4],
        source: GpuTextSource,
        index: usize,
        align: crate::TextAlign,
    ) {
        let mut config = self.metrics.config().clone();
        config.font_size = font_px;
        if let Some(face) = self.atlas.faces.get(self.face_index as usize) {
            config.preset = fm_core::FontPreset::from_family(&face.family);
        }
        let metrics = fm_core::FontMetrics::new(config);
        let glyphs: Vec<_> = text
            .chars()
            .filter(|glyph| !glyph.is_control())
            .map(|glyph| {
                let mut encoded = [0; 4];
                let advance = metrics.estimate_width(glyph.encode_utf8(&mut encoded));
                (glyph, advance)
            })
            .collect();
        if glyphs.is_empty() {
            return;
        }
        let first_quad = u32::try_from(self.quads.len()).unwrap_or(u32::MAX);
        let half_height = metrics.font_size() * 0.5;
        let run_width: f32 = glyphs.iter().map(|(_, advance)| advance).sum();
        let mut pen_x = anchor.0
            - run_width
                * match align {
                    crate::TextAlign::Left => 0.0,
                    crate::TextAlign::Center => 0.5,
                    crate::TextAlign::Right => 1.0,
                };
        let run_index = u32::try_from(self.runs.len()).unwrap_or(u32::MAX);
        for (glyph, advance) in glyphs {
            let Some(cell) = self.atlas.cell_for_face(self.face_index, glyph) else {
                pen_x += advance;
                continue;
            };
            self.quads.push(GpuTextQuad {
                center: [pen_x + (advance * 0.5), anchor.1],
                half_extent: [half_height, half_height],
                uv_min: cell.uv_min,
                uv_max: cell.uv_max,
                color,
                run_index,
            });
            pen_x += advance;
        }
        let quad_count = u32::try_from(self.quads.len()).unwrap_or(u32::MAX) - first_quad;
        if quad_count > 0 {
            self.runs.push(GpuTextRun {
                source,
                face_index: self.face_index,
                node_index: u32::try_from(index).unwrap_or(u32::MAX),
                first_quad,
                quad_count,
            });
        }
    }

    /// Center or align complete Markdown rows while each run samples its own raster face.
    /// The advances use the same scalar metrics as `push_line`, including monospace code.
    #[allow(clippy::too_many_arguments)]
    fn push_markdown_rows(
        &mut self,
        rows: &[Vec<crate::renderer::MarkdownLabelRun>],
        face: &GlyphFace,
        metrics: &fm_core::FontMetrics,
        center: (f32, f32),
        color: [f32; 4],
        node_index: usize,
        align: crate::TextAlign,
        decorations: &mut Vec<GpuEdgeSegment>,
    ) {
        let font_px = metrics.font_size();
        let line_height = metrics.line_height_px();
        let first_y = center.1 - rows.len().saturating_sub(1) as f32 * line_height * 0.5;
        for (row_index, row) in rows.iter().enumerate() {
            let runs: Vec<_> = row
                .iter()
                .map(|run| {
                    let face = face.with_markdown(run.style);
                    let metrics = fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                        preset: fm_core::FontPreset::from_family(&face.family),
                        ..metrics.config().clone()
                    });
                    let width: f32 = run
                        .text
                        .chars()
                        .filter(|c| !c.is_control())
                        .map(|glyph| {
                            let mut encoded = [0; 4];
                            metrics.estimate_width(glyph.encode_utf8(&mut encoded))
                        })
                        .sum();
                    (run, face, width)
                })
                .collect();
            let width: f32 = runs.iter().map(|(_, _, width)| width).sum();
            let mut x = center.0
                - width
                    * match align {
                        crate::TextAlign::Left => 0.0,
                        crate::TextAlign::Center => 0.5,
                        crate::TextAlign::Right => 1.0,
                    };
            let y = first_y + row_index as f32 * line_height;
            for (run, face, width) in runs {
                self.with_face(&face, metrics).push_left(
                    &run.text,
                    (x, y),
                    font_px,
                    color,
                    GpuTextSource::Node,
                    node_index,
                );
                if run.style.strike {
                    decorations.push(GpuEdgeSegment {
                        from: [x, y],
                        to: [x + width, y],
                        edge_index: u32::try_from(node_index).unwrap_or(u32::MAX),
                        color,
                        dash_phase: 0.0,
                        dash: [0.0; 2],
                        width: (font_px / 14.0).max(1.0),
                    });
                }
                x += width;
            }
        }
    }

    /// Crop only the row just emitted, preserving texture scale by interpolating its UVs.
    /// Tile captions already fit measured bounds; this catches raster-cell overhang without
    /// allowing a neighboring quantitative tile to receive another tile's glyph pixels.
    fn clip_last_row(&mut self, first_quad: usize, clip: LayoutRect) {
        if first_quad == self.quads.len() {
            return;
        }
        let mut next = first_quad;
        for index in first_quad..self.quads.len() {
            let mut quad = self.quads[index];
            let left = quad.center[0] - quad.half_extent[0];
            let top = quad.center[1] - quad.half_extent[1];
            let right = quad.center[0] + quad.half_extent[0];
            let bottom = quad.center[1] + quad.half_extent[1];
            let clipped_left = left.max(clip.x);
            let clipped_top = top.max(clip.y);
            let clipped_right = right.min(clip.x + clip.width);
            let clipped_bottom = bottom.min(clip.y + clip.height);
            if clipped_right <= clipped_left || clipped_bottom <= clipped_top {
                continue;
            }
            if clipped_left != left || clipped_right != right {
                let span = quad.uv_max[0] - quad.uv_min[0];
                let origin = quad.uv_min[0];
                quad.uv_min[0] = origin + span * (clipped_left - left) / (right - left);
                quad.uv_max[0] = origin + span * (clipped_right - left) / (right - left);
                quad.center[0] = (clipped_left + clipped_right) * 0.5;
                quad.half_extent[0] = (clipped_right - clipped_left) * 0.5;
            }
            if clipped_top != top || clipped_bottom != bottom {
                let span = quad.uv_max[1] - quad.uv_min[1];
                let origin = quad.uv_min[1];
                quad.uv_min[1] = origin + span * (clipped_top - top) / (bottom - top);
                quad.uv_max[1] = origin + span * (clipped_bottom - top) / (bottom - top);
                quad.center[1] = (clipped_top + clipped_bottom) * 0.5;
                quad.half_extent[1] = (clipped_bottom - clipped_top) * 0.5;
            }
            self.quads[next] = quad;
            next += 1;
        }
        self.quads.truncate(next);
        if next == first_quad {
            self.runs.pop();
        } else if let Some(run) = self.runs.last_mut() {
            run.quad_count = u32::try_from(next - first_quad).unwrap_or(u32::MAX);
        }
    }

    /// Emit source lines at a top-left text inset, matching state-note rendering.
    #[allow(clippy::too_many_arguments)]
    fn push_left_multiline(
        &mut self,
        text: &str,
        origin: (f32, f32),
        font_px: f32,
        line_height: f32,
        color: [f32; 4],
        source: GpuTextSource,
        index: usize,
    ) {
        for (row, line) in text.lines().enumerate() {
            self.push_left(
                line,
                (
                    origin.0,
                    origin.1 + font_px * 0.5 + row as f32 * line_height,
                ),
                font_px,
                color,
                source,
                index,
            );
        }
    }
}

/// The explicit class multiplicities at an edge's two ends, source first.
///
/// ER cardinalities are carried by crow's-foot glyphs, matching Canvas2D and SVG. Falling back
/// to `er_cardinality_labels` would add duplicate numeric text over those endpoint glyphs.
fn edge_cardinality_texts<'a>(
    ir: &'a MermaidDiagramIr,
    edge: &fm_layout::LayoutEdgePath,
) -> (Option<&'a str>, Option<&'a str>) {
    let Some(ir_edge) = ir.edges.get(edge.edge_index) else {
        return (None, None);
    };
    let source = ir_edge.source_cardinality().filter(|text| !text.is_empty());
    let target = ir_edge.target_cardinality().filter(|text| !text.is_empty());
    (source, target)
}

/// An edge's complete caption, or `None` when it has none.
///
/// ONE lookup used by BOTH the atlas fill and the quad pass. Two copies of "which edges have text"
/// is precisely how a glyph ends up missing from the atlas and its label silently emits zero quads,
/// which is the trap already flagged where the atlas is built.
fn edge_label_caption<'a>(
    ir: &'a MermaidDiagramIr,
    edge: &fm_layout::LayoutEdgePath,
) -> Option<fm_core::GraphEdgeCaption<'a>> {
    // Sankey edge labels are numeric input data, represented by ribbon widths and node totals.
    if ir.diagram_type == fm_core::DiagramType::Sankey || edge.bundled || edge.points.len() < 2 {
        return None;
    }
    ir.edges
        .get(edge.edge_index)
        .filter(|ir_edge| ir_edge.arrow != fm_core::ArrowType::Invisible)
        .and_then(|_| ir.graph_edge_caption(edge.edge_index))
}

/// Anchor for specialized diagram families without generic graph-label placement.
///
/// `draw_edges` picks the anchor by POINT COUNT, not by a general midpoint: a 4-point route uses the
/// middle of its two interior points, a straight 2-point edge the middle of the whole span, and any
/// other route the middle POINT itself. Approximating all three as "halfway along the polyline"
/// would put the label somewhere the raster pass never draws it on exactly the routes that bend,
/// which is most of them. Both surfaces then lift it by the same `font_size * 0.8`.
fn edge_label_anchor(points: &[LayoutPoint], label_offset: f32) -> Option<(f32, f32)> {
    let (x, y) = match points.len() {
        0 | 1 => return None,
        2 => (
            f32::midpoint(points[0].x, points[1].x),
            f32::midpoint(points[0].y, points[1].y),
        ),
        4 => (
            f32::midpoint(points[1].x, points[2].x),
            f32::midpoint(points[1].y, points[2].y),
        ),
        len => {
            let mid = &points[len / 2];
            (mid.x, mid.y)
        }
    };
    Some((x, y - label_offset))
}

/// The GPU text pass has no opaque plate primitive. Cut covered connector intervals out of
/// its segment buffer, preserving the original dash phase across every hidden interval.
fn clip_segments_around_labels(
    segments: &[GpuEdgeSegment],
    plates: &[LayoutRect],
) -> Vec<GpuEdgeSegment> {
    let mut visible = Vec::with_capacity(segments.len());
    for segment in segments {
        let dx = segment.to[0] - segment.from[0];
        let dy = segment.to[1] - segment.from[1];
        let length = dx.hypot(dy);
        let mut intervals = Vec::new();
        for plate in plates {
            let clearance = segment.width * 0.5;
            let mut low = 0.0_f32;
            let mut high = 1.0_f32;
            for (origin, delta, min, max) in [
                (
                    segment.from[0],
                    dx,
                    plate.x - clearance,
                    plate.x + plate.width + clearance,
                ),
                (
                    segment.from[1],
                    dy,
                    plate.y - clearance,
                    plate.y + plate.height + clearance,
                ),
            ] {
                if delta.abs() <= f32::EPSILON {
                    if origin < min || origin > max {
                        high = -1.0;
                        break;
                    }
                } else {
                    let a = (min - origin) / delta;
                    let b = (max - origin) / delta;
                    low = low.max(a.min(b));
                    high = high.min(a.max(b));
                }
            }
            if low < high {
                intervals.push((low, high));
            }
        }
        intervals.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let mut emit = |low: f32, high: f32| {
            if high > low {
                visible.push(GpuEdgeSegment {
                    from: [segment.from[0] + dx * low, segment.from[1] + dy * low],
                    to: [segment.from[0] + dx * high, segment.from[1] + dy * high],
                    dash_phase: segment.dash_phase + length * low,
                    ..*segment
                });
            }
        };
        let mut current = 0.0_f32;
        for (low, high) in intervals {
            emit(current, low);
            current = current.max(high);
        }
        emit(current, 1.0);
    }
    visible
}

/// A fragment row prepared with its geometry so the atlas and text pass cannot lose branches.
struct SequenceFragmentText {
    fragment_index: usize,
    text: String,
    anchor: (f32, f32),
    font_size: f32,
    align: crate::TextAlign,
}

/// Which collection a [`GpuTextRun`]'s index refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuTextSource {
    Node,
    Cluster,
    Edge,
    /// A class multiplicity at the edge's SOURCE end (`"1" --> "many"`).
    ///
    /// Split from `EdgeTargetCardinality` rather than sharing one variant with `node_index`: both
    /// ends of one edge carry the same edge index, so a single variant would emit two runs a
    /// consumer could not tell apart, and WHICH end carries `1` and which carries `many` is the
    /// entire content of a cardinality.
    EdgeSourceCardinality,
    /// A class multiplicity at the edge's TARGET end.
    EdgeTargetCardinality,
    /// The body of a sequence note.
    ///
    /// `node_index` here indexes `layout.extensions.sequence_notes`, NOT `ir.nodes`: a note has no
    /// node of its own, and pointing this at an unrelated node would be exactly the wrong-key
    /// defect the discriminator exists to prevent.
    SequenceNote,
    /// A sequence interaction fragment's keyword, condition, or alternative-branch caption.
    ///
    /// `node_index` indexes `layout.extensions.sequence_fragments`; a fragment
    /// is layout furniture rather than an IR node.
    SequenceFragment,
    /// An exact sequence counter; `node_index` refers to its message in `ir.edges`.
    SequenceNumber,
    /// The participant name repeated in a sequence diagram's foot row.
    ///
    /// `node_index` is the participant's index in `ir.nodes`, the same node the head row names --
    /// the two rows resolve their text from ONE source so the foot cannot drift from the head.
    MirrorHeader,
    /// One line of a state-note body.
    ///
    /// `node_index` indexes `layout.extensions.state_notes`, not `ir.nodes`: the annotated state
    /// is a different object from the note being drawn.
    StateNote,
    /// A gantt or xychart axis label.
    ///
    /// `node_index` indexes `layout.extensions.axis_ticks`: ticks are layout furniture, not IR
    /// nodes, so resolving this as a node index would attach a date to an unrelated shape.
    AxisTick,
    /// An XY value-axis tick, indexed in the shared nice-tick sequence.
    XyValueTick,
    /// An XY category-axis tick, indexed in the shared category sequence.
    XyCategory,
    /// An XY axis title: zero is the category axis, one is the value axis.
    XyAxisTitle,
    /// The diagram's declared title.
    DiagramTitle,
    /// The `info` diagram's version banner. `node_index` is zero, not an IR node.
    InfoVersion,
    /// A requested C4 legend: zero is the heading, subsequent indices are its role entries.
    C4Legend,
    /// A label attached to a non-sequence layout band.
    ///
    /// `node_index` indexes `layout.extensions.bands`, since a band is layout furniture rather
    /// than an IR node.
    Band,
    /// Actor overview row; `node_index` indexes the measured legend, not IR nodes.
    JourneyLegend,
    /// Diagram-title row; `node_index` indexes the measured Journey title.
    JourneyTitle,
    /// A wrapped packet field's repeated label.
    ///
    /// `node_index` is the packet field node index carried by the continuation extension.
    PacketFieldContinuation,
    /// A packet row segment's first or last bit, attributed to its original field node.
    PacketBit,
    /// One of the four labels that annotate a quadrant chart's axes.
    ///
    /// `node_index` is the fixed axis-label position: left x, right x, top y, then bottom y.
    QuadrantAxis,
    /// One of the four region names in a quadrant chart.
    ///
    /// `node_index` is the documented `quadrant_labels` index: Q1, Q2, Q3, then Q4.
    QuadrantLabel,
    /// A pie-slice percentage or legend row; `node_index` indexes `IrPieMeta::slices`.
    PieSlice,
    /// An authored radar axis or series legend; indexes the corresponding radar metadata.
    RadarAxis,
    RadarLegend,
    /// Treemap captions and quantities, indexed in `IrTreemapMeta::nodes`.
    TreemapLabel,
    TreemapValue,
    /// Full ancestry for a caption moved into the external details column.
    TreemapDetail,
    /// Reference number inside a tile whose complete caption is in the details column.
    TreemapReference,
    /// A Unicode icon or named-icon fallback, attributed to its original IR node.
    NodeIcon,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuTextRun {
    /// What `node_index` indexes. Without this the field is a lookup key that is NOT the id it
    /// claims to be: a cluster title's run carries a CLUSTER index, and a consumer resolving it
    /// against `ir.nodes` would silently read an unrelated node or none at all.
    pub source: GpuTextSource,
    /// The exact raster face sampled by this run's quads.
    pub face_index: u32,
    /// Index back into `MermaidDiagramIr::nodes`, or `::clusters` / `::edges` when `source` says so.
    pub node_index: u32,
    /// Index of this run's first quad in [`GpuRenderPlan::text_quads`].
    pub first_quad: u32,
    /// How many quads belong to this run.
    pub quad_count: u32,
}

/// Default glyph cell side in texture pixels.
///
/// 32 comfortably holds a 14px glyph with room for the antialiased fringe, and a power of two keeps
/// the atlas texture friendly to every backend.
pub const DEFAULT_GLYPH_CELL_PX: u32 = 32;

/// Deterministic primitive buffers for a future WebGPU command encoder.
///
/// Subgraph containers ARE planned as of bd-dh6cy (`cluster_instances`), with their fill, stroke,
/// border width and opacity resolved through the same helpers the Canvas2D pass uses.
///
/// The text pass plans NODE labels, CLUSTER titles and EDGE labels, each tagged by `GpuTextSource`
/// so a consumer can tell which collection `node_index` indexes. This note is where a reader looks
/// to find out what a plan covers, so it is kept current: it claimed cluster titles were absent for
/// a while after they landed, which is worse than saying nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuRenderPlan {
    pub bounds: LayoutRect,
    /// Resolved document surface, cleared once before drawing any primitive family.
    /// `None` preserves a transparent backing store for an unthemed caller.
    pub background: Option<[f32; 4]>,
    /// Retained node-link policy for interaction results from this cached plan.
    pub link_mode: fm_core::MermaidLinkMode,
    /// XY plot or quadrant region backgrounds, before the grid and quantitative marks.
    pub xy_plot_instances: Vec<GpuNodeInstance>,
    /// Chart axes, tick marks, grid lines, and quadrant label leaders, before the marks.
    pub xy_axis_segments: Vec<GpuEdgeSegment>,
    /// Quantitative area fills, behind XY marks or radar outlines.
    pub xy_area_triangles: Vec<GpuTriangleInstance>,
    /// XY bar marks or quadrant label plates, below line series and point markers.
    pub xy_bar_instances: Vec<GpuNodeInstance>,
    /// Subgraph containers, as rect instances (bd-dh6cy).
    ///
    /// ⚠️ DECLARED BEFORE `node_instances` BECAUSE THAT IS THE DRAW ORDER. A container painted after
    /// its contents covers them, and the Canvas2D pass draws clusters first for exactly this
    /// reason -- the peer who added cluster opacity there had to restore `globalAlpha` afterwards
    /// so it did not fade the nodes drawn inside. Use [`crate::gpu_pipeline::draw_batches`] for
    /// submission: it interleaves each container with its separate outline before the next
    /// container fill, so an opaque child also covers any overlapping parent border.
    ///
    /// Reuses `GpuNodeInstance` rather than introducing a cluster type: a subgraph box IS a rect
    /// with a fill, a stroke, a border width and an opacity, which is exactly this struct, and the
    /// SDF shader already draws that shape. A parallel type would have needed its own attribute
    /// table and its own WGSL for no expressive gain, and would have had to be kept in step with
    /// this one by hand.
    ///
    /// `node_index` on these instances refers to the CLUSTER index, not a node. It is the label
    /// back-reference the text pass uses -- cluster titles ARE planned now, tagged
    /// `GpuTextSource::Cluster`.
    pub cluster_instances: Vec<GpuNodeInstance>,
    /// Authored dashed container outlines and C4 boundary outlines, above container fills.
    /// `edge_index` refers to the cluster index. Each mask shares one continuous perimeter phase.
    /// Outlines are contiguous per cluster, in the same order as `cluster_instances`.
    pub cluster_border_segments: Vec<GpuEdgeSegment>,
    /// Authored `rect` fills in parent-before-child order, underneath sequence lifelines.
    pub sequence_background_instances: Vec<GpuNodeInstance>,
    /// Sequence lifelines. Other lane kinds use the panel buffer below.
    pub band_lane_segments: Vec<GpuEdgeSegment>,
    /// Solid section, lane and column panels. `node_index` refers to the layout band.
    pub band_section_instances: Vec<GpuNodeInstance>,
    /// Reserved separator buffer for callers constructing plans directly.
    pub band_column_segments: Vec<GpuEdgeSegment>,
    /// Colored treemap tiles in parent-before-child order, followed by overflow-detail swatches.
    /// `node_index` refers to the treemap metadata arena for both kinds of rectangle.
    pub treemap_tile_instances: Vec<GpuNodeInstance>,
    /// Graticule rings, spokes and series outlines of a `radar-beta` wheel, as line segments
    /// (bd-dw450). Rings are sampled polylines — the segment pipeline has no arc primitive.
    pub radar_segments: Vec<GpuEdgeSegment>,
    /// Gantt and xychart axis tick marks and a supplied Gantt today marker, as non-edge lines.
    ///
    /// The Canvas2D pass draws these after bands and before the other extension furniture. They
    /// use [`NO_EDGE_INDEX`] because a tick marks a layout coordinate rather than an IR edge.
    pub axis_tick_segments: Vec<GpuEdgeSegment>,
    /// Subgraph dividers, as dashed line segments (bd-adabx).
    ///
    /// Directly after the clusters, matching the raster call order. A dashed LINE is expressible
    /// where a dashed BORDER is not: `GpuEdgeSegment` carries a real dash pattern, while the rect
    /// SDF has no perimeter arc length to phase one along (bd-l3nsf). `edge_index` is
    /// [`NO_EDGE_INDEX`] -- a divider is not an edge.
    pub cluster_divider_segments: Vec<GpuEdgeSegment>,
    /// State-note leader lines, then their boxes (bd-adabx).
    ///
    /// The leader comes first because `draw_state_notes` strokes it before it fills the note box.
    /// Both vectors use the state-note index, never an IR node index: a note annotates a node but
    /// is not one itself.
    pub state_note_leader_segments: Vec<GpuEdgeSegment>,
    /// State-note boxes, after their leaders and before sequence furniture (bd-adabx).
    pub state_note_instances: Vec<GpuNodeInstance>,
    /// Plain sequence foot-row participant headers, as rect instances (bd-adabx).
    /// Typed symbols use `node_fill_triangles` and `node_border_segments`.
    ///
    /// Before the activation bars because `render` draws them first (call order: draw_clusters,
    /// draw_sequence_mirror_headers, draw_activation_bars, draw_edges, draw_nodes). Their labels
    /// are planned too, tagged `GpuTextSource::MirrorHeader`.
    pub mirror_header_instances: Vec<GpuNodeInstance>,
    /// Wrapped packet field rows, after mirror headers and before activation bars (bd-adabx).
    pub packet_field_continuation_instances: Vec<GpuNodeInstance>,
    /// Sequence activation bars, as rect instances (bd-adabx).
    ///
    /// Between the clusters and the edges because that is where `render` draws them (call order:
    /// draw_clusters, draw_activation_bars, draw_edges, draw_nodes). Reuses `GpuNodeInstance` for
    /// the same reason the clusters do: an activation bar IS a filled, stroked rect, which is
    /// exactly this struct and a shape the SDF shader already draws.
    ///
    /// `node_index` here is the PARTICIPANT node index the bar sits on, which is a genuine index
    /// into `ir.nodes` -- unlike the cluster instances, where it indexes clusters.
    pub activation_instances: Vec<GpuNodeInstance>,
    /// Filled keyword tabs for interaction fragments; the full frame interior stays transparent.
    pub sequence_fragment_instances: Vec<GpuNodeInstance>,
    /// Outer fragment perimeters and `else`/`and` dividers, as dashed segments.
    pub sequence_fragment_border_segments: Vec<GpuEdgeSegment>,
    /// Sequence notes, as rect instances (bd-adabx).
    ///
    /// After the activation bars and before the edges, matching the raster call order. Their text
    /// is planned too, tagged `GpuTextSource::SequenceNote`.
    pub sequence_note_instances: Vec<GpuNodeInstance>,
    pub edge_segments: Vec<GpuEdgeSegment>,
    /// Ordinary endpoint markers followed by optional filled sequence central connections.
    pub arrowheads: Vec<GpuArrowheadInstance>,
    /// Start of the foreground central-connection tail; ordinary markers remain below nodes.
    /// None means the entire buffer uses the ordinary marker pass.
    pub sequence_central_connection_start: Option<usize>,
    /// ER crow's-foot cardinality glyphs, as line segments (bd-hh0o7).
    ///
    /// SEGMENTS RATHER THAN MARKER INSTANCES, deliberately. The arrowhead shader carries six SDF
    /// glyphs and none of them is a crow's foot; `GpuMarkerKind`'s fallback is `Arrow`, and an
    /// arrowhead where a crow's foot belongs states a DIFFERENT cardinality rather than an absent
    /// one. Emitting the real outline through the segment pipeline draws the right shape without
    /// inventing a shader glyph, and it is the same pipeline the radar wheel already uses.
    ///
    /// ⚠️ DECLARED AFTER `edge_segments`, AND THAT POSITION IS THE POINT. This struct documents its
    /// field order as the SUBMISSION order, so a field declared among the background furniture is
    /// painted over by the edge that runs through it — which for a cardinality marker means the
    /// edge line crossing the glyph it is supposed to terminate at. Beside `arrowheads` is where a
    /// marker belongs: after the edge, before the node box.
    ///
    /// Zero-cardinality bubbles also emit `ErBubble` fills in `arrowheads`, after connector
    /// shafts and before this outline pass. Their configured node paint and relationship opacity
    /// match Canvas2D, so a solid bubble masks the line through its interior while a deliberately
    /// translucent bubble retains the requested compositing.
    pub er_marker_segments: Vec<GpuEdgeSegment>,
    /// Pie-chart sectors, before their slice labels (bd-adabx).
    pub pie_wedges: Vec<GpuPieWedge>,
    /// ⚠️ AFTER THE EDGES, BECAUSE THE RASTER PASS DRAWS NODES LAST (bd-adabx).
    ///
    /// `render` calls `draw_edges` and THEN `draw_nodes`, so an opaque node fill covers any edge
    /// routed under it. This field sat before `edge_segments`, which -- under the submit-in-field-
    /// order contract the cluster field documents -- paints the edges ON TOP of the nodes instead.
    /// Every route that passes under a node, every self-loop, and every arrowhead meeting a node
    /// boundary renders differently between the two surfaces under that order.
    ///
    /// Pinned by `the_plan_field_order_matches_the_raster_draw_order`, which reads the call order
    /// out of renderer.rs rather than trusting this comment to stay true.
    pub node_instances: Vec<GpuNodeInstance>,
    /// Exact shared-path fills for node shapes that the SDF cannot represent. These are drawn
    /// after graph edges and before node outlines; a bounding-box stand-in would change the
    /// meaning of triangles, stars, block arrows, and other distinct Mermaid shapes.
    pub node_fill_triangles: Vec<GpuTriangleInstance>,
    /// Exact path outlines, composite-shape details, and dashed SDF node borders.
    ///
    /// Declared after both node fill buffers because an outline sits on top of its fill.
    /// An SDF node with a dashed border is planned with `stroke_width: 0.0` so the SDF
    /// draws no border of its own — these segments ARE its border, and a solid one underneath would
    /// show the dashes lying on a continuous line.
    ///
    /// They are `GpuEdgeSegment` because the edge pipeline already carries `dash` and the accumulated
    /// `dash_phase` that makes a pattern march unbroken across corners, which is exactly the arc
    /// length `shape_distance` cannot supply. `edge_index` on these indexes NODES.
    pub node_border_segments: Vec<GpuEdgeSegment>,
    /// Per-glyph textured quads. Ordinary text occupies the prefix before
    /// `sequence_number_quad_start`; number glyphs occupy the foreground tail.
    pub text_quads: Vec<GpuTextQuad>,
    /// Measured sequence-counter capsules, above ordinary text and below their own digits.
    pub sequence_number_instances: Vec<GpuNodeInstance>,
    /// Two foreground segments per destruction cross, after messages, nodes, and labels.
    /// Their `edge_index` is [`NO_EDGE_INDEX`], since a participant lifecycle produced them.
    pub lifecycle_marker_segments: Vec<GpuEdgeSegment>,
    /// First number glyph in `text_quads`. Keeping one vector preserves every `GpuTextRun` index
    /// while the submission splits its ordinary-label and foreground-number passes.
    pub sequence_number_quad_start: usize,
    /// One entry per visible text row — the unit the Canvas2D pass draws in.
    pub text_runs: Vec<GpuTextRun>,
    /// Where each glyph lives in the atlas the quads sample.
    pub glyph_atlas: GlyphAtlasPlan,
}

impl GpuRenderPlan {
    /// Build GPU-uploadable primitives without changing layout or render ordering.
    ///
    /// `edge_stroke_width` is the Canvas2D config's default, so a plan and a raster render of the
    /// same diagram agree on stroke width rather than each inventing one.
    #[must_use]
    pub fn from_layout(
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        edge_stroke_width: f32,
    ) -> Self {
        Self::from_layout_with_config(
            ir,
            layout,
            &crate::CanvasRenderConfig {
                edge_stroke_width: f64::from(edge_stroke_width),
                ..Default::default()
            },
        )
    }

    /// Build primitives using the same resolved typography as Canvas2D and layout measurement.
    /// Every text run carries its resolved face, including authored node font overrides.
    #[must_use]
    pub fn from_layout_with_config(
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        config: &crate::CanvasRenderConfig,
    ) -> Self {
        let overrides = &ir.meta.theme_overrides;
        let effective_config = if overrides.theme.is_none() && overrides.theme_variables.is_empty()
        {
            Cow::Borrowed(config)
        } else {
            let mut effective = config.clone();
            effective.apply_theme_overrides(overrides);
            Cow::Owned(effective)
        };
        let config = effective_config.as_ref();
        let metrics = config.font_metrics();
        let packet_bits = fm_layout::packet_bit_labels(ir, layout, &metrics);
        let font_px = metrics.font_size();
        let font_scale = font_px / DEFAULT_FONT_SIZE_PX;
        let edge_stroke_width = config.edge_stroke_width as f32;
        if ir.diagram_type == fm_core::DiagramType::QuadrantChart
            && let Some(meta) = ir.quadrant_meta.as_ref()
        {
            return Self::from_quadrant(ir, meta, layout, config, &metrics);
        }
        if ir.diagram_type == fm_core::DiagramType::XyChart
            && let Some(meta) = ir.xy_chart_meta.as_ref()
        {
            return Self::from_xychart(ir, meta, layout, config, &metrics);
        }
        // Pie parser nodes carry slice names for layout. They are not graph circles: drawing
        // them after the sectors would cover the chart and duplicate its percentage labels.
        let graph_nodes = if ir.diagram_type == fm_core::DiagramType::Pie && ir.pie_meta.is_some() {
            &[][..]
        } else {
            layout.nodes.as_slice()
        };
        // Clusters first, so the buffer order is the draw order.
        let mut cluster_instances = Vec::with_capacity(layout.clusters.len());
        let mut cluster_border_segments = Vec::new();
        let cluster_depths = ir.cluster_nesting_depths();
        for cluster in crate::renderer::ordered_cluster_boxes(layout) {
            let (resolved_fill, resolved_stroke) = crate::renderer::resolve_cluster_paint(
                ir,
                cluster,
                config,
                cluster_depths
                    .get(cluster.cluster_index)
                    .copied()
                    .unwrap_or(0),
            );
            let opacity = crate::renderer::resolve_cluster_opacity(ir, cluster.cluster_index)
                .map(|value| value.clamp(0.0, 1.0) as f32)
                .unwrap_or(1.0);
            let mut fill = parse_paint_rgba(&resolved_fill)
                .or_else(|| parse_paint_rgba(&config.cluster_fill))
                .unwrap_or(DEFAULT_CLUSTER_FILL_RGBA);
            let mut stroke = parse_paint_rgba(&resolved_stroke)
                .or_else(|| parse_paint_rgba(&config.cluster_stroke))
                .unwrap_or(DEFAULT_CLUSTER_STROKE_RGBA);
            let stroke_width =
                crate::renderer::resolve_cluster_stroke_width(ir, cluster.cluster_index)
                    .map(|width| width as f32)
                    .filter(|width| width.is_finite() && *width >= 0.0)
                    .unwrap_or(DEFAULT_NODE_STROKE_WIDTH);
            let style = crate::renderer::merged_cluster_style(ir, cluster.cluster_index);
            fill[3] *= opacity
                * crate::renderer::parse_opacity(style.get("fill-opacity").map(String::as_str))
                    .unwrap_or(1.0) as f32;
            stroke[3] *= opacity
                * crate::renderer::parse_opacity(style.get("stroke-opacity").map(String::as_str))
                    .unwrap_or(1.0) as f32;
            let is_c4_boundary = ir
                .clusters
                .get(cluster.cluster_index)
                .is_some_and(|cluster| cluster.c4_boundary_type.is_some());
            let pattern = crate::renderer::resolve_cluster_dash_array(ir, cluster.cluster_index)
                .or_else(|| is_c4_boundary.then(|| vec![4.0, 2.0]));
            if let Some(pattern) = &pattern {
                for (dash, offset) in edge_dash_masks(pattern) {
                    let first = cluster_border_segments.len();
                    push_dashed_border(
                        &mut cluster_border_segments,
                        cluster.bounds,
                        GpuNodeShape::Rect,
                        stroke,
                        stroke_width,
                        dash,
                        cluster.cluster_index,
                    );
                    for segment in &mut cluster_border_segments[first..] {
                        segment.dash_phase -= offset;
                    }
                }
            }
            cluster_instances.push(GpuNodeInstance {
                center: [
                    cluster.bounds.x + (cluster.bounds.width * 0.5),
                    cluster.bounds.y + (cluster.bounds.height * 0.5),
                ],
                half_extent: [cluster.bounds.width * 0.5, cluster.bounds.height * 0.5],
                fill,
                stroke,
                stroke_width: if pattern.is_some() { 0.0 } else { stroke_width },
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::try_from(cluster.cluster_index).unwrap_or(u32::MAX),
            });
        }

        // BANDS (bd-adabx). Keep the three Canvas2D primitives distinct: lanes are dashed
        // centre-lines, sections are filled rectangles, and columns are right-edge separators.
        // ER bars, lenses and rings use the segment pass. Zero bubbles also contribute filled
        // masks to the preceding marker pass, so the relationship shaft cannot cross their center.
        let mut er_marker_segments = Vec::new();

        let treemap_chart = (ir.diagram_type == fm_core::DiagramType::Treemap
            && ir.treemap_meta.is_some())
        .then(|| fm_layout::TreemapChartLayout::new(ir, layout, &metrics));
        let mut treemap_tile_instances = Vec::new();
        if let Some(chart) = &treemap_chart {
            for tile in &chart.tiles {
                let mut fill = parse_paint_rgba(&tile.fill).unwrap_or(DEFAULT_NODE_FILL_RGBA);
                fill[3] *= tile.fill_opacity;
                let mut stroke =
                    parse_paint_rgba(tile.stroke.as_deref().unwrap_or(&config.node_stroke))
                        .unwrap_or(DEFAULT_NODE_STROKE_RGBA);
                stroke[3] *= tile.stroke_opacity;
                treemap_tile_instances.push(GpuNodeInstance {
                    center: [
                        tile.bounds.x + tile.bounds.width * 0.5,
                        tile.bounds.y + tile.bounds.height * 0.5,
                    ],
                    half_extent: [tile.bounds.width * 0.5, tile.bounds.height * 0.5],
                    fill,
                    stroke,
                    stroke_width: tile.stroke_width,
                    shape: GpuNodeShape::Rect as u32,
                    node_index: u32::try_from(tile.node).unwrap_or(u32::MAX),
                });
            }
            for detail in &chart.details {
                let mut fill = parse_paint_rgba(&detail.fill).unwrap_or(DEFAULT_NODE_FILL_RGBA);
                fill[3] *= detail.opacity;
                treemap_tile_instances.push(GpuNodeInstance {
                    center: [
                        detail.swatch.x + detail.swatch.width * 0.5,
                        detail.swatch.y + detail.swatch.height * 0.5,
                    ],
                    half_extent: [detail.swatch.width * 0.5, detail.swatch.height * 0.5],
                    fill,
                    stroke: [0.0; 4],
                    stroke_width: 0.0,
                    shape: GpuNodeShape::Rect as u32,
                    node_index: u32::try_from(detail.node).unwrap_or(u32::MAX),
                });
            }
        }

        let radar_chart = ir
            .radar_meta
            .as_ref()
            .zip(layout.extensions.radar.as_ref())
            .map(|(meta, radar)| {
                fm_layout::RadarChartLayout::new(
                    meta,
                    radar,
                    ir.declared_title_if_drawn(),
                    &metrics,
                )
            });
        let mut radar_segments = Vec::new();
        let mut radar_triangles = Vec::new();
        if let Some(chart) = &radar_chart {
            let scene = chart.to_scene(&config.label_color, &config.node_stroke);
            for item in &scene.root.children {
                let fm_layout::RenderItem::Path(path) = item else {
                    continue;
                };
                let mut current = None;
                let mut first = None;
                let mut segments = Vec::new();
                for command in &path.commands {
                    if let PathCmd::MoveTo { x, y } = *command {
                        first = Some(LayoutPoint { x, y });
                    }
                    if *command == PathCmd::Close {
                        if let (Some(from), Some(to)) = (current, first) {
                            segments.push((from, to));
                        }
                    } else {
                        flatten_connector_command(*command, &mut current, &mut |from, to| {
                            segments.push((from, to));
                        });
                    }
                }
                if let Some(stroke) = &path.stroke {
                    let mut color =
                        parse_paint_rgba(&stroke.color).unwrap_or(DEFAULT_NODE_STROKE_RGBA);
                    color[3] *= stroke.opacity;
                    // Closed cubics already end at their start; omit zero-length strokes.
                    radar_segments.extend(segments.iter().filter(|(from, to)| from != to).map(
                        |(from, to)| {
                            xy_segment(
                                [from.x, from.y],
                                [to.x, to.y],
                                color,
                                stroke.width,
                                [0.0, 0.0],
                            )
                        },
                    ));
                }
                if let Some(fm_layout::FillStyle::Solid { color, opacity }) = &path.fill {
                    let mut color = parse_paint_rgba(color).unwrap_or(DEFAULT_NODE_FILL_RGBA);
                    color[3] *= opacity;
                    tessellate_nonzero_fill(&segments, color, &mut radar_triangles);
                }
            }
        }

        let mut band_lane_segments = Vec::new();
        let mut band_section_instances = Vec::new();
        let band_column_segments = Vec::new();
        let gantt_bands = ir.diagram_type == fm_core::DiagramType::Gantt;
        for (band_index, band) in layout.extensions.bands.iter().enumerate() {
            if crate::renderer::band_has_cluster_background(ir.diagram_type, layout, band) {
                continue;
            }
            if ir.diagram_type == fm_core::DiagramType::Sequence
                && band.kind == fm_layout::LayoutBandKind::Lane
            {
                let center_x = band.bounds.x + (band.bounds.width * 0.5);
                band_lane_segments.push(GpuEdgeSegment {
                    from: [center_x, band.bounds.y],
                    to: [center_x, band.bounds.y + band.bounds.height],
                    edge_index: NO_EDGE_INDEX,
                    color: parse_paint_rgba(&config.node_stroke)
                        .unwrap_or(DEFAULT_NODE_STROKE_RGBA),
                    dash_phase: 0.0,
                    dash: BAND_LANE_DASH,
                    width: BAND_STROKE_WIDTH,
                });
                continue;
            }
            let fill = if gantt_bands && !band_index.is_multiple_of(2) {
                &config.node_fill
            } else {
                &config.cluster_fill
            };
            // This existing node buffer carries every panel kind; only true lifelines use
            // the edge buffer. Keeping panels together preserves background submission order.
            band_section_instances.push(GpuNodeInstance {
                center: [
                    band.bounds.x + (band.bounds.width * 0.5),
                    band.bounds.y + (band.bounds.height * 0.5),
                ],
                half_extent: [band.bounds.width * 0.5, band.bounds.height * 0.5],
                fill: parse_paint_rgba(fill).unwrap_or(BAND_SECTION_FILL_RGBA),
                stroke: parse_paint_rgba(&config.cluster_stroke)
                    .unwrap_or(BAND_SECTION_STROKE_RGBA),
                stroke_width: if gantt_bands { 0.75 } else { BAND_STROKE_WIDTH },
                shape: GpuNodeShape::RoundedRect as u32,
                node_index: u32::try_from(band_index).unwrap_or(u32::MAX),
            });
        }

        // AXIS TICKS (bd-adabx). The same extension drives the gantt date row and xychart
        // categories. A blank label is not drawn by Canvas2D, so it must not leave a line in the
        // GPU plan either.
        let axis_rows: Vec<f32> = if layout.extensions.gantt_axis_rows.is_empty() {
            vec![layout.bounds.y - 12.0]
        } else {
            layout
                .extensions
                .gantt_axis_rows
                .iter()
                .map(|row| row.y)
                .collect()
        };
        let mut axis_tick_segments = Vec::new();
        let axis_label_rows = fm_layout::gantt_axis_label_rows(layout, &metrics);
        let axis_stroke = parse_paint_rgba(&config.edge_stroke).unwrap_or(DEFAULT_EDGE_STROKE_RGBA);
        for &axis_y in &axis_rows {
            for tick in &layout.extensions.axis_ticks {
                if tick.label.is_empty() {
                    continue;
                }
                axis_tick_segments.push(GpuEdgeSegment {
                    from: [tick.position, axis_y + 4.0],
                    to: [tick.position, axis_y + 16.0],
                    edge_index: NO_EDGE_INDEX,
                    color: axis_stroke,
                    dash_phase: 0.0,
                    dash: [0.0, 0.0],
                    width: AXIS_TICK_STROKE_WIDTH,
                });
            }
        }
        // The marker shares the axis pass: after section backgrounds, before task bars.
        // Both Canvas backends use the same date parser, chart projection and `off` gate.
        if let Some((start, end)) = crate::renderer::gantt_today_marker(layout, ir, config) {
            axis_tick_segments.push(xy_segment(
                [start.x, start.y],
                [end.x, end.y],
                [1.0, 0.0, 0.0, 1.0],
                2.0,
                [0.0, 0.0],
            ));
        }

        // SUBGRAPH DIVIDERS (bd-adabx). One dashed segment each, in the cluster stroke.
        let mut cluster_divider_segments =
            Vec::with_capacity(layout.extensions.cluster_dividers.len());
        for divider in &layout.extensions.cluster_dividers {
            cluster_divider_segments.push(GpuEdgeSegment {
                from: [divider.start.x, divider.start.y],
                to: [divider.end.x, divider.end.y],
                edge_index: NO_EDGE_INDEX,
                color: DEFAULT_CLUSTER_STROKE_RGBA,
                dash_phase: 0.0,
                dash: CLUSTER_DIVIDER_DASH,
                width: CLUSTER_DIVIDER_STROKE_WIDTH,
            });
        }

        // STATE NOTES (bd-adabx). The raster pass draws a leader, then a rectangular note box,
        // then each text line at the layout-reserved inset. A note is not a graph node, so every
        // primitive uses its extension index; resolving that key against `ir.nodes` would style an
        // unrelated state and make a faithful-looking but wrong annotation.
        let mut state_note_leader_segments =
            Vec::with_capacity(layout.extensions.state_notes.len());
        let mut state_note_instances = Vec::with_capacity(layout.extensions.state_notes.len());
        for (note_index, note) in layout.extensions.state_notes.iter().enumerate() {
            if note.bounds.width <= 0.0 || note.bounds.height <= 0.0 {
                continue;
            }
            // A note on the whole diagram has no leader, as in the raster pass.
            if note.leader_start != note.leader_end {
                state_note_leader_segments.push(GpuEdgeSegment {
                    from: [note.leader_start.x, note.leader_start.y],
                    to: [note.leader_end.x, note.leader_end.y],
                    edge_index: NO_EDGE_INDEX,
                    color: DEFAULT_EDGE_STROKE_RGBA,
                    dash_phase: 0.0,
                    dash: [0.0, 0.0],
                    width: STATE_NOTE_STROKE_WIDTH,
                });
            }
            state_note_instances.push(GpuNodeInstance {
                center: [
                    note.bounds.x + (note.bounds.width * 0.5),
                    note.bounds.y + (note.bounds.height * 0.5),
                ],
                half_extent: [note.bounds.width * 0.5, note.bounds.height * 0.5],
                fill: DEFAULT_NODE_FILL_RGBA,
                stroke: DEFAULT_NODE_STROKE_RGBA,
                stroke_width: STATE_NOTE_STROKE_WIDTH,
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::try_from(note_index).unwrap_or(u32::MAX),
            });
        }

        // SEQUENCE FOOT-ROW HEADERS (bd-adabx). Same rect the participant's head row is, drawn
        // with the node fill, stroke and width, and carrying the participant's name.
        let sequence_node_fill =
            parse_paint_rgba(&config.node_fill).unwrap_or(DEFAULT_NODE_FILL_RGBA);
        let sequence_node_stroke =
            parse_paint_rgba(&config.node_stroke).unwrap_or(DEFAULT_NODE_STROKE_RGBA);
        let sequence_label_color =
            parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
        let mut mirror_header_instances =
            Vec::with_capacity(layout.extensions.sequence_mirror_headers.len());
        for node_box in &layout.extensions.sequence_mirror_headers {
            if node_box.bounds.width <= 0.0
                || node_box.bounds.height <= 0.0
                || ir
                    .nodes
                    .get(node_box.node_index)
                    .is_some_and(|node| node.hidden)
            {
                continue;
            }
            if fm_layout::shapes::sequence_participant_kind(ir, node_box.node_index).is_some() {
                // Typed mirror symbols are painted through the shared node paths below.
                continue;
            }
            mirror_header_instances.push(GpuNodeInstance {
                center: [
                    node_box.bounds.x + (node_box.bounds.width * 0.5),
                    node_box.bounds.y + (node_box.bounds.height * 0.5),
                ],
                half_extent: [node_box.bounds.width * 0.5, node_box.bounds.height * 0.5],
                fill: sequence_node_fill,
                stroke: sequence_node_stroke,
                stroke_width: config.node_stroke_width as f32,
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::try_from(node_box.node_index).unwrap_or(u32::MAX),
            });
        }

        // PACKET FIELD CONTINUATIONS (bd-adabx). These are ordinary field rectangles on later
        // 32-bit rows, keyed to the original field node so their repeated labels cannot drift.
        let mut packet_field_continuation_instances =
            Vec::with_capacity(layout.extensions.packet_field_continuations.len());
        for continuation in &layout.extensions.packet_field_continuations {
            if continuation.bounds.width <= 0.0 || continuation.bounds.height <= 0.0 {
                continue;
            }
            packet_field_continuation_instances.push(GpuNodeInstance {
                center: [
                    continuation.bounds.x + (continuation.bounds.width * 0.5),
                    continuation.bounds.y + (continuation.bounds.height * 0.5),
                ],
                half_extent: [
                    continuation.bounds.width * 0.5,
                    continuation.bounds.height * 0.5,
                ],
                fill: DEFAULT_NODE_FILL_RGBA,
                stroke: DEFAULT_NODE_STROKE_RGBA,
                stroke_width: DEFAULT_NODE_STROKE_WIDTH,
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::try_from(continuation.node_index).unwrap_or(u32::MAX),
            });
        }

        // SEQUENCE ACTIVATION BARS (bd-adabx). Plain rects on a participant's lifeline, drawn by
        // the raster pass with the node fill, node stroke and node stroke width -- so they are
        // planned with the same three, not with a bar-specific guess.
        //
        // The degenerate-size skip mirrors `draw_activation_bars`: a zero-width or zero-height bar
        // is not drawn there, and planning one would put a rect with no area in the buffer for a
        // consumer to rasterise into nothing.
        let mut activation_instances = Vec::with_capacity(layout.extensions.activation_bars.len());
        for bar in &layout.extensions.activation_bars {
            if bar.bounds.width <= 0.0 || bar.bounds.height <= 0.0 {
                continue;
            }
            activation_instances.push(GpuNodeInstance {
                center: [
                    bar.bounds.x + (bar.bounds.width * 0.5),
                    bar.bounds.y + (bar.bounds.height * 0.5),
                ],
                half_extent: [bar.bounds.width * 0.5, bar.bounds.height * 0.5],
                fill: sequence_node_fill,
                stroke: sequence_node_stroke,
                stroke_width: config.node_stroke_width as f32,
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::try_from(bar.participant_index).unwrap_or(u32::MAX),
            });
        }

        // DESTROY MARKERS (bd-adabx). The X that terminates a destroyed participant's lifeline:
        // two crossing segments through `center`, half a `size` in each direction.
        //
        // The zero-size skip mirrors the raster pass, which bails when `half <= 0.0` -- a cross
        // with no extent is drawn by nobody.
        let mut lifecycle_marker_segments =
            Vec::with_capacity(layout.extensions.sequence_lifecycle_markers.len() * 2);
        for marker in &layout.extensions.sequence_lifecycle_markers {
            match marker.kind {
                fm_layout::LayoutSequenceLifecycleMarkerKind::Destroy => {
                    let half = marker.size * 0.5;
                    if half <= 0.0 {
                        continue;
                    }
                    let (cx, cy) = (marker.center.x, marker.center.y);
                    for (from, to) in [
                        ([cx - half, cy - half], [cx + half, cy + half]),
                        ([cx + half, cy - half], [cx - half, cy + half]),
                    ] {
                        lifecycle_marker_segments.push(GpuEdgeSegment {
                            from,
                            to,
                            edge_index: NO_EDGE_INDEX,
                            color: parse_paint_rgba(&config.edge_stroke)
                                .unwrap_or(DEFAULT_EDGE_STROKE_RGBA),
                            dash_phase: 0.0,
                            dash: [0.0, 0.0],
                            width: LIFECYCLE_MARKER_STROKE_WIDTH,
                        });
                    }
                }
            }
        }

        // Interaction frames have transparent interiors. Only their keyword tabs are filled;
        // perimeter and branch dividers use EDGE segments to retain the authored dash pattern.
        // Authored `rect` backgrounds (bd-adabx, 89d6d275): `draw_sequence_backgrounds` fills these
        // before the lifelines. Only Rect fragments with a parseable authored colour contribute, so
        // the GPU path carries the same early fill the Canvas2D pass draws instead of omitting it.
        let mut sequence_background_instances = Vec::new();
        for fragment_index in fm_layout::sequence_fragment_paint_order(ir, layout) {
            let fragment = &layout.extensions.sequence_fragments[fragment_index];
            if fragment.kind != fm_core::FragmentKind::Rect {
                continue;
            }
            let Some(fill) = fragment.color.as_deref().and_then(parse_paint_rgba) else {
                continue;
            };
            let bounds = fragment.bounds;
            if bounds.width <= 0.0 || bounds.height <= 0.0 {
                continue;
            }
            sequence_background_instances.push(GpuNodeInstance {
                center: [
                    bounds.x + (bounds.width * 0.5),
                    bounds.y + (bounds.height * 0.5),
                ],
                half_extent: [bounds.width * 0.5, bounds.height * 0.5],
                fill,
                stroke: [0.0, 0.0, 0.0, 0.0],
                stroke_width: 0.0,
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::MAX,
            });
        }
        let mut sequence_fragment_instances =
            Vec::with_capacity(layout.extensions.sequence_fragments.len());
        let mut sequence_fragment_border_segments = Vec::new();
        let mut sequence_fragment_text = Vec::new();
        let fragment_font_size = SEQUENCE_FRAGMENT_FONT_SIZE_PX * font_scale;
        let condition_font_size = font_px * 0.75;
        let fragment_tab_height = font_px + 8.0;
        for (fragment_index, fragment) in layout.extensions.sequence_fragments.iter().enumerate() {
            let bounds = fragment.bounds;
            let is_region = fragment.kind == fm_core::FragmentKind::Rect;
            let stroke = if is_region {
                fragment
                    .color
                    .as_deref()
                    .filter(|color| !color.eq_ignore_ascii_case("transparent"))
                    .and_then(parse_paint_rgba)
            } else {
                None
            }
            .or_else(|| parse_paint_rgba(&config.node_stroke))
            .unwrap_or(DEFAULT_NODE_STROKE_RGBA);
            let left = bounds.x;
            let right = bounds.x + bounds.width;
            let top = bounds.y;
            let bottom = bounds.y + bounds.height;
            for (from, to) in [
                ([left, top], [right, top]),
                ([right, top], [right, bottom]),
                ([right, bottom], [left, bottom]),
                ([left, bottom], [left, top]),
            ] {
                sequence_fragment_border_segments.push(GpuEdgeSegment {
                    from,
                    to,
                    edge_index: NO_EDGE_INDEX,
                    color: stroke,
                    dash_phase: 0.0,
                    dash: if is_region {
                        [0.0, 0.0]
                    } else {
                        SEQUENCE_FRAGMENT_BORDER_DASH
                    },
                    width: SEQUENCE_FRAGMENT_STROKE_WIDTH,
                });
            }

            if is_region {
                continue;
            }

            let keyword = match fragment.kind {
                fm_core::FragmentKind::Loop => "loop",
                fm_core::FragmentKind::Alt => "alt",
                fm_core::FragmentKind::Opt => "opt",
                fm_core::FragmentKind::Par => "par",
                fm_core::FragmentKind::Critical => "critical",
                fm_core::FragmentKind::Break => "break",
                fm_core::FragmentKind::Rect => unreachable!("regions have no keyword tab"),
            };
            let tab_width = keyword.chars().count() as f32 * font_px * 0.5 + 12.0;
            sequence_fragment_instances.push(GpuNodeInstance {
                center: [left + tab_width * 0.5, top + fragment_tab_height * 0.5],
                half_extent: [tab_width * 0.5, fragment_tab_height * 0.5],
                fill: parse_paint_rgba(&config.cluster_fill).unwrap_or(DEFAULT_CLUSTER_FILL_RGBA),
                stroke,
                stroke_width: SEQUENCE_FRAGMENT_STROKE_WIDTH,
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::try_from(fragment_index).unwrap_or(u32::MAX),
            });
            sequence_fragment_text.push(SequenceFragmentText {
                fragment_index,
                text: keyword.to_owned(),
                anchor: (left + 6.0, top + fragment_tab_height * 0.5),
                font_size: fragment_font_size,
                align: crate::TextAlign::Left,
            });
            if let Some(caption) = fragment.caption(None) {
                for (text, y) in caption.lines() {
                    sequence_fragment_text.push(SequenceFragmentText {
                        fragment_index,
                        text: text.to_owned(),
                        anchor: (caption.bounds.center().x, y),
                        font_size: caption.font_size,
                        align: crate::TextAlign::Center,
                    });
                }
            } else if !fragment.label.is_empty() {
                sequence_fragment_text.push(SequenceFragmentText {
                    fragment_index,
                    text: format!("[{}]", fragment.label),
                    anchor: (
                        left + bounds.width * 0.5,
                        top + fragment_tab_height + condition_font_size,
                    ),
                    font_size: condition_font_size,
                    align: crate::TextAlign::Center,
                });
            }

            let Some(ir_fragment) = ir
                .sequence_meta
                .as_ref()
                .and_then(|meta| meta.fragments.get(fragment_index))
            else {
                continue;
            };
            let message_y = |edge_index: usize| {
                layout
                    .edges
                    .iter()
                    .find(|edge| edge.edge_index == edge_index)
                    .and_then(|edge| edge.points.first())
                    .map(|point| point.y)
            };
            let lead = message_y(ir_fragment.start_edge).map_or(0.0, |first_y| first_y - top);
            for (branch_index, alternative) in ir_fragment.alternatives.iter().enumerate() {
                let Some(divider_y) =
                    fragment.branch_tops.get(branch_index).copied().or_else(|| {
                        message_y(alternative.start_edge).map(|branch_y| branch_y - lead)
                    })
                else {
                    continue;
                };
                sequence_fragment_border_segments.push(GpuEdgeSegment {
                    from: [left, divider_y],
                    to: [right, divider_y],
                    edge_index: NO_EDGE_INDEX,
                    color: stroke,
                    dash_phase: 0.0,
                    dash: SEQUENCE_FRAGMENT_BORDER_DASH,
                    width: SEQUENCE_FRAGMENT_STROKE_WIDTH,
                });
                if let Some(caption) = fragment.caption(Some(branch_index)) {
                    for (text, y) in caption.lines() {
                        sequence_fragment_text.push(SequenceFragmentText {
                            fragment_index,
                            text: text.to_owned(),
                            anchor: (caption.bounds.x, y),
                            font_size: caption.font_size,
                            align: crate::TextAlign::Left,
                        });
                    }
                } else if !alternative.label.is_empty() {
                    sequence_fragment_text.push(SequenceFragmentText {
                        fragment_index,
                        text: format!("[{}]", alternative.label),
                        // Canvas anchors alternative captions at their bottom, just above the
                        // divider. TextSink anchors glyph cells at their vertical center.
                        anchor: (left + 6.0, divider_y - 3.0 - fragment_font_size * 0.5),
                        font_size: fragment_font_size,
                        align: crate::TextAlign::Left,
                    });
                }
            }
        }

        let sequence_numbers: Vec<_> = layout
            .edges
            .iter()
            .filter_map(|edge| fm_layout::LayoutSequenceNumber::for_edge(ir, edge, &metrics))
            .collect();
        let sequence_number_instances = sequence_numbers
            .iter()
            .map(|number| GpuNodeInstance {
                center: [number.bounds.center().x, number.bounds.center().y],
                half_extent: [number.bounds.width * 0.5, number.bounds.height * 0.5],
                fill: parse_paint_rgba(&config.edge_stroke).unwrap_or(DEFAULT_EDGE_STROKE_RGBA),
                stroke: [0.0; 4],
                stroke_width: 0.0,
                shape: GpuNodeShape::Capsule as u32,
                node_index: u32::try_from(number.edge_index).unwrap_or(u32::MAX),
            })
            .collect();

        // SEQUENCE NOTES (bd-adabx). Rect plus centred body text.
        //
        // NO degenerate-size skip here, deliberately: unlike draw_activation_bars and
        // draw_sequence_mirror_headers, draw_sequence_notes has no such guard and draws whatever
        // bounds it is given. Adding one would make the plan disagree with the canvas on the very
        // case the guard is about, so the two surfaces stay identical instead of the plan being
        // independently "tidier".
        let mut sequence_note_instances =
            Vec::with_capacity(layout.extensions.sequence_notes.len());
        for note in &layout.extensions.sequence_notes {
            sequence_note_instances.push(GpuNodeInstance {
                center: [
                    note.bounds.x + (note.bounds.width * 0.5),
                    note.bounds.y + (note.bounds.height * 0.5),
                ],
                half_extent: [note.bounds.width * 0.5, note.bounds.height * 0.5],
                fill: sequence_node_fill,
                stroke: sequence_node_stroke,
                stroke_width: SEQUENCE_NOTE_STROKE_WIDTH,
                shape: GpuNodeShape::Rect as u32,
                node_index: u32::try_from(sequence_note_instances.len()).unwrap_or(u32::MAX),
            });
        }

        let gantt_tasks: std::collections::BTreeMap<_, _> = ir
            .gantt_meta
            .iter()
            .filter(|_| gantt_bands)
            .flat_map(|meta| &meta.tasks)
            .map(|task| (task.node.0, task))
            .collect();
        let gantt_labels: std::collections::BTreeMap<_, _> = layout
            .extensions
            .gantt_task_labels
            .iter()
            .map(|label| (label.node_index, label))
            .collect();
        let mut node_instances = Vec::with_capacity(graph_nodes.len());
        let mut node_fill_triangles = Vec::new();
        // Plain SDF nodes need no separate outline allocation. Exact polygon outlines,
        // composite details, and authored dashes populate this foreground buffer.
        let mut node_border_segments: Vec<GpuEdgeSegment> = Vec::new();
        for node in
            graph_nodes
                .iter()
                .chain(
                    layout
                        .extensions
                        .sequence_mirror_headers
                        .iter()
                        .filter(|node| {
                            fm_layout::shapes::sequence_participant_kind(ir, node.node_index)
                                .is_some()
                        }),
                )
        {
            if fm_layout::is_composite_state_node(ir, node)
                || ir
                    .nodes
                    .get(node.node_index)
                    .is_some_and(|node| node.hidden)
            {
                continue;
            }
            let authored_shape = ir
                .nodes
                .get(node.node_index)
                .map_or(NodeShape::Rect, |ir_node| ir_node.shape);
            // A text block has a label box for layout and picking, but paints no shape.
            if authored_shape == NodeShape::TextBlock {
                continue;
            }
            let shape = authored_shape.into();
            // Colour resolved through the raster pass's own helper, so a GPU render and a Canvas2D
            // render of the same document cannot disagree about what the author asked for. An
            // undeclared or unparsable colour falls back to the theme constant rather than to
            // whatever happens to be in the instance buffer.
            let authored = ir.resolved_node_style(node.node_index);
            let channel_opacity = |key: &str| {
                crate::renderer::parse_opacity(authored.get(key).map(String::as_str)).unwrap_or(1.0)
                    as f32
            };
            let task = gantt_tasks.get(&node.node_index).copied();
            let (declared_fill, declared_stroke) =
                crate::renderer::resolve_node_colors_with_defaults(ir, node.node_index, config);
            // Keep intrinsic paint alpha separate from overall and per-channel opacity until
            // the final multiplication, just as the Canvas drawing operations do.
            let fill = authored
                .get("fill")
                .and_then(|paint| parse_paint_rgba(paint))
                .or_else(|| declared_fill.as_deref().and_then(parse_paint_rgba))
                .or_else(|| {
                    task.and_then(|task| parse_paint_rgba(fm_layout::gantt_task_fill(task.flags)))
                })
                .or_else(|| parse_paint_rgba(&config.node_fill))
                .unwrap_or(DEFAULT_NODE_FILL_RGBA);
            let stroke = declared_stroke
                .as_deref()
                .and_then(parse_paint_rgba)
                .or_else(|| {
                    task.filter(|task| task.flags.crit)
                        .and_then(|_| parse_paint_rgba("#dc2626"))
                })
                .or_else(|| parse_paint_rgba(&config.node_stroke))
                .unwrap_or(DEFAULT_NODE_STROKE_RGBA);
            // A declared `opacity` multiplies BOTH alphas, which is what the property means: CSS
            // `opacity` applies to the whole element, and the Canvas2D pass implements it with
            // `globalAlpha` around the shape. Folding it into the instance alphas is the shader
            // equivalent -- fs_main already composites stroke over fill using those alphas, so a
            // half-transparent node comes out half-transparent as a unit rather than as two
            // independently faded layers.
            //
            // Fourth field in this struct resolved from the author's styling, and the fourth time
            // the field ALREADY EXISTED while nothing wrote the declared value into it: alpha rode
            // in on the colour and the separate `opacity` declaration was dropped.
            let opacity = crate::renderer::resolve_node_opacity(ir, node.node_index)
                .map(|value| value.clamp(0.0, 1.0) as f32)
                .unwrap_or(1.0);
            let fill = [
                fill[0],
                fill[1],
                fill[2],
                fill[3] * opacity * channel_opacity("fill-opacity"),
            ];
            let stroke = [
                stroke[0],
                stroke[1],
                stroke[2],
                stroke[3] * opacity * channel_opacity("stroke-opacity"),
            ];

            // Zero is an intentional absent border, not a request for the default width.
            let stroke_width = crate::renderer::resolve_node_stroke_width(ir, node.node_index)
                .map(|width| width as f32)
                .or_else(|| {
                    authored
                        .get("stroke-width")
                        .and_then(|value| {
                            value
                                .trim()
                                .trim_end_matches("px")
                                .trim()
                                .parse::<f32>()
                                .ok()
                        })
                        .filter(|width| *width == 0.0)
                })
                .or_else(|| {
                    let width = if task.is_some_and(|task| task.flags.crit) {
                        2.0
                    } else {
                        config.node_stroke_width as f32
                    };
                    (width.is_finite() && width >= 0.0).then_some(width)
                })
                .unwrap_or(DEFAULT_NODE_STROKE_WIDTH);
            // DASHED BORDERS ARE DRAWN AS SEGMENTS, NOT BY THE SDF (bd-l3nsf).
            //
            // `shape_distance` is a signed DISTANCE field: it says how far a fragment is from the
            // border and nothing about where along it. A dash needs arc length, and for the shapes
            // this pass draws there is no cheap closed form the SDF could use. The edge pipeline
            // already solves exactly this — `dash` plus the accumulated `dash_phase` — so a dashed
            // border reuses that working implementation instead of hand-rolling six arc-length
            // parameterisations in WGSL that nothing here can visually verify.
            //
            // The alternative is screen-space dashing keyed on fragment coordinates: cheap, and
            // wrong in the way that matters. The pattern would not follow the border, it would look
            // like a hatch showing through it, and it would satisfy any test asserting only that
            // "some dash is present".
            let dash = crate::renderer::resolve_node_stroke_dasharray(ir, node.node_index)
                .and_then(|pattern| dash_pair(&pattern));
            if let Some(task) = task {
                let commands = crate::renderer::gantt_task_path(node.bounds, task.flags.milestone);
                let start = node_fill_triangles.len();
                let progress = task.progress.filter(|p| {
                    !task.flags.milestone && p.is_finite() && *p > 0.0 && opacity > 0.0
                });
                // Progress also paints on transparent task bars. Keep an opaque silhouette
                // until clipping is complete, then restore the authored base fill.
                let mut silhouette = fill;
                if progress.is_some() {
                    silhouette[3] = 1.0;
                }
                append_node_path(
                    &mut node_fill_triangles,
                    &mut node_border_segments,
                    &commands,
                    Some(silhouette),
                    Some(stroke),
                    stroke_width,
                    dash.unwrap_or([0.0; 2]),
                    node.node_index,
                );
                if let Some(fraction) = progress {
                    let cutoff = node.bounds.x + node.bounds.width * fraction.min(1.0);
                    let overlay = [15.0 / 255.0, 23.0 / 255.0, 42.0 / 255.0, opacity * 0.22];
                    for index in start..node_fill_triangles.len() {
                        let triangle = node_fill_triangles[index];
                        node_fill_triangles[index].color = fill;
                        push_clipped_progress(triangle, cutoff, overlay, &mut node_fill_triangles);
                    }
                }
                continue;
            }
            let participant = fm_layout::shapes::sequence_participant_kind(ir, node.node_index)
                .map(|kind| fm_layout::shapes::sequence_participant_geometry(node.bounds, kind));
            if participant.is_some() || node_uses_shared_path(authored_shape) {
                let paths = participant.map_or_else(
                    || fm_layout::node_paint_paths(node.bounds, authored_shape),
                    |geometry| geometry.paths,
                );
                for piece in paths {
                    append_node_path(
                        &mut node_fill_triangles,
                        &mut node_border_segments,
                        &piece.commands,
                        piece.fill.then_some(fill),
                        piece.stroke.then_some(stroke),
                        stroke_width,
                        dash.unwrap_or([0.0; 2]),
                        node.node_index,
                    );
                }
                continue;
            }
            let bounds = circular_node_bounds(node.bounds, authored_shape);
            if let Some(dash) = dash {
                push_dashed_border(
                    &mut node_border_segments,
                    bounds,
                    shape,
                    stroke,
                    stroke_width,
                    dash,
                    node.node_index,
                );
            }
            node_instances.push(GpuNodeInstance {
                center: [
                    bounds.x + (bounds.width * 0.5),
                    bounds.y + (bounds.height * 0.5),
                ],
                half_extent: [bounds.width * 0.5, bounds.height * 0.5],
                fill,
                stroke,
                // A dashed node draws NO SDF border: the segments above are its border, and leaving
                // a solid one underneath would show the dashes sitting on a continuous line.
                stroke_width: if dash.is_some() { 0.0 } else { stroke_width },
                shape: shape as u32,
                node_index: node.node_index.try_into().unwrap_or(u32::MAX),
            });
            append_node_details(
                &mut node_instances,
                &mut node_border_segments,
                authored_shape,
                bounds,
                node.node_index,
                fill,
                stroke,
                stroke_width,
                dash.unwrap_or([0.0; 2]),
                (ir.diagram_type == fm_core::DiagramType::State).then(|| {
                    let mut color = authored
                        .get("fill")
                        .and_then(|paint| parse_paint_rgba(paint))
                        .or_else(|| declared_fill.as_deref().and_then(parse_paint_rgba))
                        .or_else(|| parse_paint_rgba(&config.edge_stroke))
                        .unwrap_or(DEFAULT_EDGE_STROKE_RGBA);
                    color[3] *= opacity * channel_opacity("fill-opacity");
                    color
                }),
            );
        }

        let segment_count = layout
            .edges
            .iter()
            .filter(|edge| !edge.bundled)
            .map(|edge| edge.points.len().saturating_sub(1))
            .sum();
        let mut edge_segments = Vec::with_capacity(segment_count);
        let mut arrowheads = Vec::new();
        let sankey_widest = fm_layout::sankey_widest_flow(ir);
        for edge in layout.edges.iter().filter(|edge| !edge.bundled) {
            let arrow = ir
                .edges
                .get(edge.edge_index)
                .map_or(fm_core::ArrowType::Arrow, |ir_edge| ir_edge.arrow);
            if arrow == fm_core::ArrowType::Invisible
                || !crate::renderer::edge_stroke_visible(ir, edge.edge_index, config)
            {
                continue;
            }
            // ONE source of truth with the raster pass: `legacy_edge_stroke` is the same function
            // `draw_edges` strokes with, so a `==>` thick edge and a dotted edge carry the widths
            // they are actually drawn at instead of a plan-local guess.
            let (width, dash_pattern) =
                crate::renderer::legacy_edge_stroke(arrow, f64::from(edge_stroke_width));
            let width = fm_layout::sankey_flow_stroke_width(
                ir,
                ir.edges.get(edge.edge_index),
                sankey_widest,
            )
            .unwrap_or(width as f32);
            let edge_index = edge.edge_index.try_into().unwrap_or(u32::MAX);

            // `linkStyle` resolved through the raster pass's own helper, so a GPU render and a
            // Canvas2D render cannot disagree about what the author declared. A declared width
            // overrides the arrow-derived one exactly as it does in `draw_edges`.
            let (_, declared_width) =
                crate::renderer::resolve_edge_style_with_defaults(ir, edge.edge_index, config);
            let color = resolved_edge_color(ir, edge.edge_index, config);
            let width = declared_width.map_or(width, |declared| declared as f32);

            let declared_dash = crate::renderer::resolve_edge_dash_array(ir, edge.edge_index);
            let dash_masks = edge_dash_masks(declared_dash.as_deref().unwrap_or(dash_pattern));

            // Sample the same bounded curves Canvas and Scene draw. Dash phase follows the sampled
            // arc length, so a dotted connector keeps its rhythm through both lines and elbows.
            let mut dash_phase = 0.0f32;
            let mut current = None;
            let endpoints = fm_layout::edge_paths::emit_diagram_edge_path(
                ir,
                edge.edge_index,
                &edge.points,
                |command| {
                    flatten_connector_command(command, &mut current, &mut |from, to| {
                        let dx = to.x - from.x;
                        let dy = to.y - from.y;
                        let length = (dx * dx + dy * dy).sqrt();
                        if !length.is_finite() || length <= 0.0 {
                            return;
                        }
                        for &(dash, offset) in &dash_masks {
                            edge_segments.push(GpuEdgeSegment {
                                from: [from.x, from.y],
                                to: [to.x, to.y],
                                edge_index,
                                color,
                                dash_phase: dash_phase - offset,
                                dash,
                                width,
                            });
                        }
                        dash_phase += length;
                    })
                },
            );

            // Cardinality glyphs use the drawn path's tangents, including a collapsed tiny jog or
            // duplicate terminal points. A degenerate route has no direction and gets no marker.
            if let Some(notation) = ir
                .edges
                .get(edge.edge_index)
                .and_then(fm_core::IrEdge::er_notation)
                && let Some(endpoints) = endpoints
            {
                let (left, right) = fm_core::parse_er_cardinality_forms(notation);
                for (kind, endpoint) in [
                    (
                        left.map(|form| MarkerKind::er_pair(form).0),
                        endpoints.start,
                    ),
                    (right.map(|form| MarkerKind::er_pair(form).1), endpoints.end),
                ] {
                    if let Some(glyph) = kind.and_then(MarkerKind::er_glyph) {
                        push_er_glyph_segments(
                            &glyph,
                            [endpoint.point.x, endpoint.point.y],
                            endpoint.tangent.y.atan2(endpoint.tangent.x),
                            color,
                            edge_index,
                            &mut er_marker_segments,
                        );
                    }
                }
            }

            // Markers come from the same semantic mapping as SVG scenes and Canvas2D, even when
            // the caller supplies only a layout. Their tangents come from the emitted curves.
            if let Some(endpoints) = endpoints {
                let (start, end) = ir
                    .edges
                    .get(edge.edge_index)
                    .map_or((MarkerKind::None, MarkerKind::Arrow), |ir_edge| {
                        fm_layout::edge_marker_kinds(ir_edge, edge.reversed)
                    });
                for (marker, endpoint, at_start) in
                    [(start, endpoints.start, true), (end, endpoints.end, false)]
                {
                    if marker == MarkerKind::None {
                        continue;
                    }
                    let mut angle = endpoint.tangent.y.atan2(endpoint.tangent.x);
                    if marker == MarkerKind::TriangleOpenStart {
                        angle += core::f32::consts::PI;
                    } else if at_start {
                        angle =
                            crate::renderer::start_marker_angle(marker, f64::from(angle)) as f32;
                    }
                    let Some(mut instance) = scene_marker_instance(
                        marker,
                        [endpoint.point.x, endpoint.point.y],
                        angle,
                        color,
                    ) else {
                        continue;
                    };
                    instance.edge_index = edge_index;
                    apply_edge_marker_paint(&mut instance, ir, config);
                    arrowheads.push(instance);
                }
            }
        }
        let sequence_central_connection_start =
            append_sequence_central_markers(ir, layout, config, &metrics, &mut arrowheads);

        // Preserve the same measured pie composition as Canvas2D: its legend and title are
        // already included in the frame, so deriving a radius from that frame would enlarge
        // and recenter the quantitative marks whenever a legend wraps.
        let pie_layout = ir
            .pie_meta
            .as_ref()
            .filter(|_| ir.diagram_type == fm_core::DiagramType::Pie)
            .map(|meta| {
                fm_layout::PieChartLayout::new(
                    meta,
                    ir.meta.title.as_deref().or(meta.title.as_deref()),
                    &metrics,
                    8.0,
                    metrics.avg_char_width(),
                )
            });
        let mut pie_wedges = Vec::new();
        let mut pie_text_blocks = Vec::new();
        if let Some(pie) = &pie_layout {
            let panel_fill = parse_paint_rgba(&config.node_fill).unwrap_or(DEFAULT_NODE_FILL_RGBA);
            let panel_stroke =
                parse_paint_rgba(&config.node_stroke).unwrap_or(DEFAULT_NODE_STROKE_RGBA);
            let slice_stroke = config
                .background
                .as_deref()
                .and_then(parse_paint_rgba)
                .unwrap_or(panel_fill);
            node_instances.push(xy_node(
                pie.legend,
                GpuNodeShape::Rect,
                panel_fill,
                panel_stroke,
                1.0,
            ));
            if let Some(title) = &pie.title {
                pie_text_blocks.push((title, GpuTextSource::DiagramTitle, 0));
            }
            let mut leader_color =
                parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
            leader_color[3] *= 0.45;
            let palette_len = if config.accents.is_empty() {
                fm_core::mindmap::DEFAULT_BRANCH_ACCENTS.len()
            } else {
                config.accents.len()
            };
            for (index, slice) in pie.slices.iter().enumerate() {
                let palette_index = index % palette_len;
                let fallback_color = config.accents.get(palette_index).map_or(
                    fm_core::mindmap::DEFAULT_BRANCH_ACCENTS[index % 8],
                    String::as_str,
                );
                let color = ir
                    .meta
                    .theme_overrides
                    .theme_variables
                    .get(&format!("pie{}", palette_index + 1))
                    .and_then(|paint| parse_paint_rgba(paint))
                    .or_else(|| parse_paint_rgba(fallback_color))
                    .unwrap_or(DEFAULT_NODE_FILL_RGBA);
                pie_wedges.push(GpuPieWedge {
                    center: [pie.center.x, pie.center.y],
                    radius: pie.radius,
                    start_angle: slice.start_angle,
                    sweep_angle: slice.sweep_angle,
                    fill: color,
                    stroke: slice_stroke,
                    stroke_width: 2.0,
                    slice_index: u32::try_from(index).unwrap_or(u32::MAX),
                });
                if let Some(leader) = slice.leader {
                    for pair in leader.windows(2) {
                        edge_segments.push(xy_segment(
                            [pair[0].x, pair[0].y],
                            [pair[1].x, pair[1].y],
                            leader_color,
                            1.0,
                            [0.0, 0.0],
                        ));
                    }
                }
                let entry = &pie.entries[index];
                let mut swatch = xy_node(entry.swatch, GpuNodeShape::Rect, color, [0.0; 4], 0.0);
                swatch.node_index = u32::try_from(index).unwrap_or(u32::MAX);
                node_instances.push(swatch);
                pie_text_blocks.push((&slice.label, GpuTextSource::PieSlice, index));
                pie_text_blocks.push((&entry.label, GpuTextSource::PieSlice, index));
            }
        }

        // Collect complete label blocks; TextSink emits one run per visible row. Node labels,
        // including Sankey names and totals, share the Canvas2D line-height and centering rules.
        //
        // Two passes on purpose: the atlas has to know every glyph the diagram uses before any quad
        // can be given a UV, and a quad built against a half-finished atlas would point at a cell
        // that later moves.
        let sankey_labels: Vec<Option<String>> = if ir.diagram_type == fm_core::DiagramType::Sankey
        {
            layout
                .nodes
                .iter()
                .map(|node| fm_layout::sankey_node_label(ir, node.node_index))
                .collect()
        } else {
            Vec::new()
        };
        let mut labelled: Vec<(u32, [f32; 2], Cow<'_, str>)> = Vec::new();
        let mut icon_texts = Vec::new();
        let mut class_cards = Vec::new();
        let mut er_cards = Vec::new();
        let mut c4_cards = Vec::new();
        let mut requirement_cards = Vec::new();
        let mut kanban_cards = Vec::new();
        for (position, node) in graph_nodes.iter().enumerate() {
            if fm_layout::is_composite_state_node(ir, node)
                || ir
                    .nodes
                    .get(node.node_index)
                    .is_some_and(|node| node.hidden)
            {
                continue;
            }
            if ir.diagram_type == fm_core::DiagramType::Kanban
                && let Some(ir_node) = ir.nodes.get(node.node_index)
            {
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
                let (fill, _) =
                    crate::renderer::resolve_node_colors_with_defaults(ir, node.node_index, config);
                let readable = fm_core::readable_label_color(
                    fill.as_deref().unwrap_or(&config.node_fill),
                    &config.label_color,
                    &config.node_fill,
                );
                let mut color = crate::renderer::resolve_node_text_color(ir, node.node_index)
                    .as_deref()
                    .and_then(parse_paint_rgba)
                    .or_else(|| parse_paint_rgba(readable))
                    .unwrap_or(DEFAULT_LABEL_RGBA);
                color[3] *= crate::renderer::resolve_node_opacity(ir, node.node_index)
                    .unwrap_or(1.0) as f32;
                kanban_cards.push((node.node_index, node.bounds, card, color));
                continue;
            }
            if let Some(ir_node) = ir.nodes.get(node.node_index)
                && let Some(meta) = ir_node
                    .class_meta
                    .as_deref()
                    .filter(|meta| meta.has_compartments())
            {
                let name = ir_node
                    .label
                    .and_then(|id| ir.labels.get(id.0))
                    .map_or(ir_node.id.as_str(), |label| label.text.as_str());
                let declared = ir.resolved_node_style(node.node_index);
                let compartments = fm_core::ClassCompartmentLayout::with_font_size_override(
                    meta,
                    name,
                    font_px,
                    metrics.config().line_height,
                    declared.get("font-size").map(String::as_str),
                );
                let opacity = crate::renderer::resolve_node_opacity(ir, node.node_index)
                    .unwrap_or(1.0) as f32;
                let border = declared
                    .get("stroke")
                    .map_or(config.node_stroke.as_str(), String::as_str);
                let mut border_rgba = parse_paint_rgba(border).unwrap_or(DEFAULT_NODE_STROKE_RGBA);
                border_rgba[3] *= opacity * 0.65;
                if !declared.contains_key("fill")
                    && node.bounds.width > 2.0
                    && node.bounds.height > 2.0
                {
                    let header_height = compartments.header_height.min(node.bounds.height) - 0.75;
                    let header_fill =
                        fm_core::mindmap::branch_fill(&config.node_fill, border, false);
                    let mut fill = parse_paint_rgba(&header_fill).unwrap_or(DEFAULT_NODE_FILL_RGBA);
                    fill[3] *= opacity;
                    node_instances.push(GpuNodeInstance {
                        center: [
                            node.bounds.x + node.bounds.width * 0.5,
                            node.bounds.y + 0.75 + header_height * 0.5,
                        ],
                        half_extent: [(node.bounds.width - 1.5) * 0.5, header_height * 0.5],
                        fill,
                        stroke: [0.0; 4],
                        stroke_width: 0.0,
                        shape: GpuNodeShape::Rect as u32,
                        node_index: u32::try_from(node.node_index).unwrap_or(u32::MAX),
                    });
                }
                for separator_y in compartments.separator_ys {
                    node_border_segments.push(GpuEdgeSegment {
                        from: [node.bounds.x + 0.75, node.bounds.y + separator_y],
                        to: [
                            node.bounds.x + node.bounds.width - 0.75,
                            node.bounds.y + separator_y,
                        ],
                        edge_index: u32::try_from(node.node_index).unwrap_or(u32::MAX),
                        color: border_rgba,
                        dash_phase: 0.0,
                        dash: [0.0; 2],
                        width: 0.75,
                    });
                }
                let mut color = crate::renderer::resolve_node_text_color(ir, node.node_index)
                    .as_deref()
                    .and_then(parse_paint_rgba)
                    .or_else(|| parse_paint_rgba(&config.label_color))
                    .unwrap_or(DEFAULT_LABEL_RGBA);
                color[3] *= opacity;
                for row in &compartments.rows {
                    if row.underline {
                        let x = node.bounds.x + fm_core::ClassCompartmentLayout::PADDING_X;
                        let y = node.bounds.y + row.center_y + row.font_size * 0.5;
                        let width = metrics.estimate_width(&row.text) * row.font_size / font_px;
                        node_border_segments.push(GpuEdgeSegment {
                            from: [x, y],
                            to: [x + width, y],
                            edge_index: u32::try_from(node.node_index).unwrap_or(u32::MAX),
                            color,
                            dash_phase: 0.0,
                            dash: [0.0; 2],
                            width: 0.75,
                        });
                    }
                }
                class_cards.push((node.node_index, node.bounds, compartments, color));
                continue;
            }
            if let Some(ir_node) = ir
                .nodes
                .get(node.node_index)
                .filter(|node| !node.members.is_empty())
            {
                let name = ir_node
                    .label
                    .and_then(|id| ir.labels.get(id.0))
                    .map_or(ir_node.id.as_str(), |label| label.text.as_str());
                let declared = ir.resolved_node_style(node.node_index);
                let card_metrics = declared.get("font-family").map(|family| {
                    fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                        preset: fm_core::FontPreset::from_family(family),
                        ..metrics.config().clone()
                    })
                });
                let card = fm_core::ErCardLayout::new(
                    &ir_node.members,
                    name,
                    card_metrics.as_ref().unwrap_or(&metrics),
                    declared.get("font-size").map(String::as_str),
                    fm_core::ErCardLayout::MIN_ATTRIBUTE_FONT_SIZE,
                );
                let opacity = crate::renderer::resolve_node_opacity(ir, node.node_index)
                    .unwrap_or(1.0) as f32;
                let border = declared
                    .get("stroke")
                    .map_or(config.node_stroke.as_str(), String::as_str);
                let mut border_color = parse_paint_rgba(border).unwrap_or(DEFAULT_NODE_STROKE_RGBA);
                border_color[3] *= opacity;
                node_border_segments.push(GpuEdgeSegment {
                    from: [node.bounds.x + 2.0, node.bounds.y + card.header_height],
                    to: [
                        node.bounds.x + node.bounds.width - 2.0,
                        node.bounds.y + card.header_height,
                    ],
                    edge_index: u32::try_from(node.node_index).unwrap_or(u32::MAX),
                    color: border_color,
                    dash_phase: 0.0,
                    dash: [0.0; 2],
                    width: 0.8,
                });
                let mut color = crate::renderer::resolve_node_text_color(ir, node.node_index)
                    .as_deref()
                    .and_then(parse_paint_rgba)
                    .or_else(|| parse_paint_rgba(&config.label_color))
                    .unwrap_or(DEFAULT_LABEL_RGBA);
                color[3] *= opacity;
                er_cards.push((node.node_index, node.bounds, card, color));
                continue;
            }
            if let Some(ir_node) = ir.nodes.get(node.node_index)
                && let Some(meta) = ir_node.requirement_meta.as_deref()
            {
                let name = ir.node_display_text(ir_node);
                let declared = ir.resolved_node_style(node.node_index);
                let card_metrics = declared.get("font-family").map(|family| {
                    fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                        preset: fm_core::FontPreset::from_family(family),
                        ..metrics.config().clone()
                    })
                });
                let card = fm_core::RequirementCardLayout::new(
                    meta,
                    name,
                    card_metrics.as_ref().unwrap_or(&metrics),
                    Some(node.bounds.width),
                    declared.get("font-size").map(String::as_str),
                )
                .fit_to_height(node.bounds.height);
                let opacity = crate::renderer::resolve_node_opacity(ir, node.node_index)
                    .unwrap_or(1.0) as f32;
                let (fill, stroke) =
                    crate::renderer::resolve_node_colors_with_defaults(ir, node.node_index, config);
                let fallback_color = fm_core::readable_label_color(
                    fill.as_deref().unwrap_or(&config.node_fill),
                    &config.label_color,
                    &config.node_fill,
                );
                let mut color = crate::renderer::resolve_node_text_color(ir, node.node_index)
                    .as_deref()
                    .and_then(parse_paint_rgba)
                    .or_else(|| parse_paint_rgba(fallback_color))
                    .unwrap_or(DEFAULT_LABEL_RGBA);
                color[3] *= opacity;
                if card.rows.iter().any(|row| {
                    !matches!(
                        row.kind,
                        fm_core::RequirementCardRowKind::Name
                            | fm_core::RequirementCardRowKind::Stereotype
                    )
                }) {
                    let mut border =
                        parse_paint_rgba(stroke.as_deref().unwrap_or(&config.node_stroke))
                            .unwrap_or(DEFAULT_NODE_STROKE_RGBA);
                    border[3] *= opacity;
                    let y = node.bounds.y
                        + ((node.bounds.height - card.height) * 0.5).max(0.0)
                        + card.header_height;
                    node_border_segments.push(GpuEdgeSegment {
                        from: [node.bounds.x + 2.0, y],
                        to: [node.bounds.x + node.bounds.width - 2.0, y],
                        edge_index: u32::try_from(node.node_index).unwrap_or(u32::MAX),
                        color: border,
                        dash_phase: 0.0,
                        dash: [0.0; 2],
                        width: 0.8,
                    });
                }
                requirement_cards.push((node.node_index, node.bounds, card, color));
                continue;
            }
            if let Some(ir_node) = ir.nodes.get(node.node_index)
                && let Some(meta) = ir_node.c4_meta.as_deref()
            {
                let name = ir_node
                    .label
                    .and_then(|id| ir.labels.get(id.0))
                    .map_or(ir_node.id.as_str(), |label| label.text.as_str());
                let declared = ir.resolved_node_style(node.node_index);
                let card_metrics = declared.get("font-family").map(|family| {
                    fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                        preset: fm_core::FontPreset::from_family(family),
                        ..metrics.config().clone()
                    })
                });
                let card = fm_core::C4CardLayout::new(
                    meta,
                    name,
                    ir_node.shape,
                    card_metrics.as_ref().unwrap_or(&metrics),
                    Some(node.bounds.width),
                    declared.get("font-size").map(String::as_str),
                );
                let mut color = crate::renderer::resolve_node_text_color(ir, node.node_index)
                    .as_deref()
                    .and_then(parse_paint_rgba)
                    .or_else(|| parse_paint_rgba(&config.label_color))
                    .unwrap_or(DEFAULT_LABEL_RGBA);
                color[3] *= crate::renderer::resolve_node_opacity(ir, node.node_index)
                    .unwrap_or(1.0) as f32;
                c4_cards.push((node.node_index, node.bounds, card, color));
                continue;
            }
            if layout
                .extensions
                .journey
                .as_ref()
                .is_some_and(|journey| journey.step(node.node_index).is_some())
            {
                continue;
            }
            if let Some(Some(label)) = sankey_labels.get(position) {
                labelled.push((
                    node.node_index.try_into().unwrap_or(u32::MAX),
                    [
                        node.bounds.x + node.bounds.width * 0.5,
                        node.bounds.y + node.bounds.height * 0.5,
                    ],
                    Cow::Borrowed(label.as_str()),
                ));
                continue;
            }
            if let Some(ir_node) = ir.nodes.get(node.node_index) {
                // Share Canvas/SVG's display rule: implicit state names are visible,
                // while state ornaments have no text even when their internal ID exists.
                let declared = ir.resolved_node_style(node.node_index);
                let styled_metrics = metrics.with_style_overrides(
                    declared.get("font-size").map(String::as_str),
                    declared.get("font-family").map(String::as_str),
                );
                let node_metrics = styled_metrics.as_ref().unwrap_or(&metrics);
                let icon_layout = ir_node.icon().and_then(|icon| {
                    let placed = fm_layout::shapes::node_icon_layout_with_metrics(
                        node.bounds,
                        ir_node.shape,
                        icon,
                        node_metrics,
                        config.node_icon_position,
                    )?;
                    let geometry =
                        fm_layout::shapes::node_icon_geometry(icon, placed.center, placed.size)?;
                    let (fill, stroke) = crate::renderer::resolve_node_colors_with_defaults(
                        ir,
                        node.node_index,
                        config,
                    );
                    let mut fill = fill
                        .as_deref()
                        .and_then(parse_paint_rgba)
                        .or_else(|| parse_paint_rgba(&config.node_fill))
                        .unwrap_or(DEFAULT_NODE_FILL_RGBA);
                    let mut stroke = stroke
                        .as_deref()
                        .and_then(parse_paint_rgba)
                        .or_else(|| parse_paint_rgba(&config.node_stroke))
                        .unwrap_or(DEFAULT_NODE_STROKE_RGBA);
                    let opacity = crate::renderer::resolve_node_opacity(ir, node.node_index)
                        .unwrap_or(1.0) as f32;
                    if let Some(text) = geometry.text {
                        let mut color = if text.use_label_color {
                            crate::renderer::resolve_node_text_color(ir, node.node_index)
                                .as_deref()
                                .and_then(parse_paint_rgba)
                                .or_else(|| parse_paint_rgba(&config.label_color))
                                .unwrap_or(DEFAULT_LABEL_RGBA)
                        } else {
                            stroke
                        };
                        color[3] *= opacity
                            * if text.use_label_color {
                                1.0
                            } else {
                                crate::renderer::parse_opacity(
                                    declared.get("stroke-opacity").map(String::as_str),
                                )
                                .unwrap_or(1.0) as f32
                            };
                        icon_texts.push((node.node_index, text, color, placed.width));
                    }
                    fill[3] *= opacity
                        * crate::renderer::parse_opacity(
                            declared.get("fill-opacity").map(String::as_str),
                        )
                        .unwrap_or(1.0) as f32;
                    stroke[3] *= opacity
                        * crate::renderer::parse_opacity(
                            declared.get("stroke-opacity").map(String::as_str),
                        )
                        .unwrap_or(1.0) as f32;
                    for path in geometry.paths {
                        let paint = path.fill.map(|paint| match paint {
                            fm_layout::shapes::NodeIconPaint::Fill => fill,
                            fm_layout::shapes::NodeIconPaint::Stroke => stroke,
                        });
                        append_node_path(
                            &mut node_fill_triangles,
                            &mut node_border_segments,
                            &path.commands,
                            paint,
                            (path.stroke_width > 0.0).then_some(stroke),
                            path.stroke_width,
                            [0.0; 2],
                            node.node_index,
                        );
                    }
                    Some(placed)
                });
                let label = ir.node_layout_text(ir_node, node_metrics);
                if label.is_empty() {
                    continue;
                }
                let mut center = icon_layout.map_or_else(
                    || {
                        ir_node
                            .shape
                            .label_region(node.bounds.width, node.bounds.height)
                            .map_or_else(
                                || node.bounds.center(),
                                |region| fm_layout::LayoutPoint {
                                    x: node.bounds.x + region.x + region.width / 2.0,
                                    y: node.bounds.y + region.y + region.height / 2.0,
                                },
                            )
                    },
                    |icon| icon.label_bounds.center(),
                );
                if let Some(kind) =
                    fm_layout::shapes::sequence_participant_kind(ir, node.node_index)
                {
                    center = fm_layout::shapes::sequence_participant_geometry(node.bounds, kind)
                        .label_bounds
                        .center();
                }
                labelled.push((
                    node.node_index.try_into().unwrap_or(u32::MAX),
                    [center.x, center.y],
                    label,
                ));
            }
        }

        // Paragraph breaks and glyph advances use the same authored font metrics as layout.
        let run_metrics: Vec<Cow<'_, fm_core::FontMetrics>> = labelled
            .iter()
            .map(|(node_index, _, _)| {
                ir.effective_node_font_metrics(
                    usize::try_from(*node_index).unwrap_or(usize::MAX),
                    &metrics,
                )
            })
            .collect();
        let markdown_labels: Vec<_> = labelled
            .iter()
            .map(|(index, _, text)| {
                (ir.diagram_type != fm_core::DiagramType::EventModeling)
                    .then(|| crate::renderer::node_markdown_rows(ir, *index as usize, text))
                    .flatten()
            })
            .collect();

        // Use the measured task content without inventing graph nodes for actor annotations.
        let mut journey_rows = Vec::new();
        if let Some(journey) = &layout.extensions.journey {
            let defaults = crate::renderer::CanvasRenderConfig::default();
            for step in &journey.steps {
                let (fill, _) = crate::renderer::resolve_node_colors_with_defaults(
                    ir,
                    step.node_index,
                    &defaults,
                );
                let fallback = fm_core::readable_label_color(
                    fill.as_deref().unwrap_or(&defaults.node_fill),
                    &defaults.label_color,
                    &defaults.node_fill,
                );
                let mut color = crate::renderer::resolve_node_text_color(ir, step.node_index)
                    .as_deref()
                    .and_then(parse_paint_rgba)
                    .or_else(|| parse_paint_rgba(fallback))
                    .unwrap_or(DEFAULT_LABEL_RGBA);
                color[3] *= crate::renderer::resolve_node_opacity(ir, step.node_index)
                    .unwrap_or(1.0) as f32;
                for row in &step.rows {
                    journey_rows.push((
                        row,
                        GpuTextSource::Node,
                        u32::try_from(step.node_index).unwrap_or(u32::MAX),
                        color,
                    ));
                }
            }
            for (index, row) in journey.legend.iter().enumerate() {
                journey_rows.push((
                    row,
                    GpuTextSource::JourneyLegend,
                    u32::try_from(index).unwrap_or(u32::MAX),
                    DEFAULT_LABEL_RGBA,
                ));
            }
            for (index, row) in journey.title.iter().enumerate() {
                journey_rows.push((
                    row,
                    GpuTextSource::JourneyTitle,
                    u32::try_from(index).unwrap_or(u32::MAX),
                    DEFAULT_LABEL_RGBA,
                ));
            }
        }

        // Resolve captions once for measurement, atlas population, and drawing. A C4Dynamic
        // ordinal or technology-only glyph must not disappear because the atlas saw raw labels.
        let edge_captions: Vec<_> = layout
            .edges
            .iter()
            .map(|edge| edge_label_caption(ir, edge))
            .collect();
        let cluster_captions: Vec<_> = layout
            .clusters
            .iter()
            .map(|cluster| {
                fm_layout::cluster_caption::ClusterCaptionLayout::new(
                    ir,
                    cluster.cluster_index,
                    cluster.title.as_deref(),
                    &metrics,
                )
            })
            .collect();
        // Specialized compositions already own their title. Generic authored titles and C4
        // legends are diagram furniture on the GPU, so their bounds travel with the camera.
        let generic_title = if layout.extensions.journey.is_none()
            && pie_layout.is_none()
            && radar_chart.is_none()
            && treemap_chart.is_none()
        {
            crate::renderer::generic_canvas_diagram_title(ir)
        } else {
            None
        };
        let c4_legend = crate::renderer::canvas_c4_legend_enabled(ir)
            .then(|| crate::renderer::canvas_c4_legend_entries(ir));
        let info_version = (ir.diagram_type == fm_core::DiagramType::Info)
            .then_some(crate::renderer::INFO_VERSION_TEXT);

        // ⚠️ THE ATLAS MUST GROW WITH THE LARGEST LABEL, or this renders BLURRY rather than wrong --
        // a failure that survives review because the geometry is right and only the raster is soft.
        // The default cell is 32px for a 14px glyph, so the headroom ratio is what scales; smaller
        // labels then sample DOWN from a sharp cell, which is the harmless direction. Capped so a
        // pathological declaration cannot ask a backend for an enormous texture.
        let max_font_px = run_metrics
            .iter()
            .map(|run| run.as_ref().font_size())
            .chain(
                class_cards
                    .iter()
                    .flat_map(|(_, _, card, _)| card.rows.iter().map(|row| row.font_size)),
            )
            .chain(
                er_cards
                    .iter()
                    .flat_map(|(_, _, card, _)| card.text.iter().map(|run| run.font_size)),
            )
            .chain(
                c4_cards
                    .iter()
                    .flat_map(|(_, _, card, _)| card.rows.iter().map(|row| row.font_size)),
            )
            .chain(
                requirement_cards
                    .iter()
                    .flat_map(|(_, _, card, _)| card.rows.iter().map(|row| row.font_size)),
            )
            .chain(
                kanban_cards
                    .iter()
                    .flat_map(|(_, _, card, _)| card.rows.iter().map(|row| row.font_size)),
            )
            .chain(journey_rows.iter().map(|(row, _, _, _)| row.font_size))
            .chain(icon_texts.iter().map(|(_, text, _, _)| text.font_size))
            .chain(
                cluster_captions
                    .iter()
                    .filter(|caption| !caption.rows.is_empty())
                    .map(|caption| caption.font_size),
            )
            .chain(
                layout
                    .extensions
                    .sequence_messages
                    .iter()
                    .map(|message| message.font_size),
            )
            .chain(
                layout
                    .edges
                    .iter()
                    .zip(&edge_captions)
                    .filter_map(|(edge, caption)| {
                        caption.as_ref()?;
                        crate::renderer::resolve_edge_label_font_size(ir, edge.edge_index)
                            .map(|size| size as f32)
                    }),
            )
            .chain(pie_text_blocks.iter().map(|(block, _, _)| block.font_size))
            .chain(
                radar_chart
                    .iter()
                    .flat_map(|chart| chart.text.iter().map(|block| block.font_size)),
            )
            .chain(
                treemap_chart
                    .iter()
                    .flat_map(|chart| chart.text.iter().map(|block| block.font_size)),
            )
            .chain(info_version.iter().map(|_| 32.0))
            .fold(font_px, f32::max);
        let cell_px = ((DEFAULT_GLYPH_CELL_PX as f32) * (max_font_px / DEFAULT_FONT_SIZE_PX))
            .ceil()
            .clamp(DEFAULT_GLYPH_CELL_PX as f32, 256.0) as u32;

        let default_face = GlyphFace::new(&config.font_family);
        let legend_heading_face = GlyphFace {
            weight: "600".to_string(),
            ..default_face.clone()
        };
        // Merge the cascade once per node, not once per attribute row in each atlas/text pass.
        let node_fonts: Vec<_> = (0..ir.nodes.len())
            .map(|index| crate::renderer::resolve_declared_node_font(ir, index))
            .collect();
        let mut styled_texts = Vec::new();
        for (edge, caption) in layout.edges.iter().zip(&edge_captions) {
            let message = layout.extensions.sequence_message(edge.edge_index);
            if message.is_none() && caption.is_none() {
                continue;
            }
            let style = fm_layout::edge_labels::edge_label_style(ir, edge.edge_index);
            let face = GlyphFace::from_render_font(
                &fm_layout::RenderFont::from_style(&style),
                &default_face,
            );
            if let Some(message) = message {
                styled_texts.push((face, message.text.as_str()));
            } else if let Some(caption) = caption {
                styled_texts.push((face.clone(), caption.label.as_ref()));
                if let Some(technology) = &caption.technology {
                    styled_texts.push((
                        GlyphFace {
                            style: "italic".to_string(),
                            ..face
                        },
                        technology.as_str(),
                    ));
                }
            }
        }
        if c4_legend.is_some() {
            styled_texts.push((legend_heading_face.clone(), "C4 Legend"));
        }
        for (index, text, _, _) in &icon_texts {
            styled_texts.push((
                GlyphFace::for_icon(&node_fonts, *index, &default_face, text),
                text.text.as_str(),
            ));
        }
        for ((index, _, text), markdown_rows) in labelled.iter().zip(&markdown_labels) {
            if ir.diagram_type == fm_core::DiagramType::EventModeling {
                for (row, line) in text.lines().enumerate() {
                    styled_texts.push((
                        GlyphFace::for_event_model_row(
                            &node_fonts,
                            *index as usize,
                            &default_face,
                            row,
                        ),
                        line,
                    ));
                }
            } else if let Some(rows) = markdown_rows {
                let face =
                    GlyphFace::for_node(&node_fonts, *index as usize, &default_face, None, None);
                for run in rows.iter().flatten() {
                    styled_texts.push((face.with_markdown(run.style), run.text.as_str()));
                }
            } else {
                styled_texts.push((
                    GlyphFace::for_node(&node_fonts, *index as usize, &default_face, None, None),
                    text.as_ref(),
                ));
            }
        }
        for (index, _, card, _) in &class_cards {
            for row in &card.rows {
                styled_texts.push((
                    GlyphFace::for_class_row(&node_fonts, *index, &default_face, row),
                    row.text.as_str(),
                ));
            }
        }
        for (index, _, card, _) in &er_cards {
            for row in &card.text {
                styled_texts.push((
                    GlyphFace::for_er_row(&node_fonts, *index, &default_face, row),
                    row.text.as_str(),
                ));
            }
        }
        for (index, _, card, _) in &c4_cards {
            for row in &card.rows {
                styled_texts.push((
                    GlyphFace::for_c4_row(&node_fonts, *index, &default_face, row),
                    row.text.as_str(),
                ));
            }
        }
        for (index, _, card, _) in &requirement_cards {
            for row in &card.rows {
                styled_texts.push((
                    GlyphFace::for_requirement_row(&node_fonts, *index, &default_face, row),
                    row.text.as_str(),
                ));
            }
        }
        for (index, _, card, _) in &kanban_cards {
            for row in &card.rows {
                styled_texts.push((
                    GlyphFace::for_kanban_row(&node_fonts, *index, &default_face, row),
                    row.text.as_str(),
                ));
            }
        }
        for (row, source, index, _) in &journey_rows {
            let face = if *source == GpuTextSource::Node {
                GlyphFace::for_node(&node_fonts, *index as usize, &default_face, None, None)
            } else {
                default_face.clone()
            };
            styled_texts.push((face, row.text.as_str()));
        }
        for caption in &cluster_captions {
            for row in &caption.rows {
                styled_texts.push((
                    GlyphFace::for_cluster_row(&default_face, caption, row),
                    row.text.as_str(),
                ));
            }
        }
        let mirror_labels: Vec<_> = layout
            .extensions
            .sequence_mirror_headers
            .iter()
            .map(|node_box| {
                let node_metrics = ir.effective_node_font_metrics(node_box.node_index, &metrics);
                if fm_layout::shapes::sequence_participant_kind(ir, node_box.node_index).is_some() {
                    ir.nodes
                        .get(node_box.node_index)
                        .map(|node| ir.node_layout_text(node, node_metrics.as_ref()))
                        .unwrap_or_else(|| Cow::Borrowed(mirror_header_label(ir, node_box)))
                } else {
                    Cow::Borrowed(mirror_header_label(ir, node_box))
                }
            })
            .collect();
        for (node_box, label) in layout
            .extensions
            .sequence_mirror_headers
            .iter()
            .zip(&mirror_labels)
        {
            styled_texts.push((
                GlyphFace::for_node(&node_fonts, node_box.node_index, &default_face, None, None),
                label.as_ref(),
            ));
        }
        if let Some(chart) = &treemap_chart {
            for block in &chart.text {
                let face = GlyphFace::from_render_font(&block.font, &default_face);
                styled_texts.extend(block.lines.iter().map(|line| (face.clone(), line.as_str())));
            }
        }

        // Unstyled annotation text uses the configured default face. Styled rows above feed only
        // their requested face/glyph pairs, rather than an atlas-wide fonts × glyphs product.
        let default_texts = layout
            .edges
            .iter()
            // CARDINALITIES GO IN THE ATLAS TOO. Same trap: a `1` that never reached the
            // atlas emits no quad and the run vanishes without an error anywhere.
            .filter(|edge| !edge.bundled)
            .flat_map(|edge| {
                let (source, target) = edge_cardinality_texts(ir, edge);
                [source, target]
            })
            .flatten()
            // NOTE BODIES GO IN THE ATLAS TOO -- same silent-vanish trap.
            .chain(
                layout
                    .extensions
                    .sequence_notes
                    .iter()
                    .map(|note| note.text.as_str()),
            )
            .chain(
                sequence_fragment_text
                    .iter()
                    .map(|caption| caption.text.as_str()),
            )
            .chain(sequence_numbers.iter().map(|number| number.text.as_str()))
            .chain(packet_bits.iter().map(|label| label.text.as_str()))
            // STATE-NOTE LINES GO IN THE ATLAS TOO. The plan emits one run per line;
            // feeding that same iterator prevents a future line filter from starving a
            // run that still looks structurally present.
            .chain(
                layout
                    .extensions
                    .state_notes
                    .iter()
                    .flat_map(|note| note.text.lines()),
            )
            // AXIS LABELS GO IN THE ATLAS TOO. Tick segments without their dates or
            // categories are geometry with no scale, which is the same missing-source
            // failure as an entirely absent axis.
            .chain(
                layout
                    .extensions
                    .axis_ticks
                    .iter()
                    .filter(|tick| !tick.label.is_empty())
                    .map(|tick| tick.label.as_str()),
            )
            // Band captions exclude timeline sections, already named by their cluster
            // titles, and sequence/journey lanes, already named by their headers.
            .chain(layout.extensions.bands.iter().filter_map(|band| {
                let draw_label = (matches!(band.kind, fm_layout::LayoutBandKind::Section)
                    && ir.diagram_type != fm_core::DiagramType::Timeline)
                    || (matches!(band.kind, fm_layout::LayoutBandKind::Lane)
                        && !matches!(
                            ir.diagram_type,
                            fm_core::DiagramType::Sequence | fm_core::DiagramType::Journey
                        ));
                draw_label
                    .then_some(band.label.as_str())
                    .filter(|label| !label.is_empty())
            }))
            .chain(
                layout
                    .extensions
                    .packet_field_continuations
                    .iter()
                    .filter_map(|continuation| ir.nodes.get(continuation.node_index))
                    .filter_map(|node| {
                        node.label
                            .and_then(|label| ir.labels.get(label.0))
                            .map_or(Some(node.id.as_str()), |label| {
                                label.text.split('\n').next()
                            })
                    }),
            )
            .chain(
                pie_text_blocks
                    .iter()
                    .flat_map(|(block, _, _)| block.lines.iter().map(String::as_str)),
            )
            .chain(radar_chart.iter().flat_map(|chart| {
                chart
                    .text
                    .iter()
                    .flat_map(|block| block.lines.iter().map(String::as_str))
            }))
            .chain(generic_title)
            .chain(info_version)
            .chain(c4_legend.iter().flatten().copied());
        let glyph_atlas = GlyphAtlasPlan::for_styled_texts(
            styled_texts
                .into_iter()
                .chain(default_texts.map(|text| (default_face.clone(), text))),
            cell_px,
        );
        let mut text_quads: Vec<GpuTextQuad> = Vec::new();
        let mut text_runs: Vec<GpuTextRun> = Vec::with_capacity(labelled.len());
        let mut sink = TextSink {
            atlas: &glyph_atlas,
            face_index: glyph_atlas.face_index(&default_face).unwrap_or(0),
            quads: &mut text_quads,
            runs: &mut text_runs,
            metrics: &metrics,
        };

        for (index, text, color, width) in &icon_texts {
            let face = GlyphFace::for_icon(&node_fonts, *index, &default_face, text);
            let mut icon_sink = sink.with_face(&face, &metrics);
            icon_sink.push_icon_text(
                &text.text,
                (text.center.x, text.center.y),
                text.font_size,
                *width,
                *color,
                *index,
            );
        }

        for (((node_index, center, text), node_metrics), markdown_rows) in
            labelled.iter().zip(&run_metrics).zip(&markdown_labels)
        {
            let index = *node_index as usize;
            let placement = gantt_labels.get(&index).copied();
            let mut label_rgba = crate::renderer::resolve_node_text_color(ir, index)
                .as_deref()
                .and_then(parse_paint_rgba)
                .or_else(|| {
                    let task = gantt_tasks.get(&index)?;
                    if placement
                        .is_some_and(|p| p.placement != fm_layout::GanttLabelPlacement::Inside)
                    {
                        return None;
                    }
                    let (fill, _) =
                        crate::renderer::resolve_node_colors_with_defaults(ir, index, config);
                    parse_paint_rgba(fm_core::readable_label_color(
                        fill.as_deref()
                            .unwrap_or_else(|| fm_layout::gantt_task_fill(task.flags)),
                        &config.label_color,
                        &config.node_fill,
                    ))
                })
                .or_else(|| parse_paint_rgba(&config.label_color))
                .unwrap_or(DEFAULT_LABEL_RGBA);
            label_rgba[3] *= crate::renderer::resolve_node_opacity(ir, *node_index as usize)
                .unwrap_or(1.0) as f32;
            let node_metrics = node_metrics.as_ref();
            if ir.diagram_type == fm_core::DiagramType::EventModeling {
                let line_height = node_metrics.line_height_px();
                let first_y =
                    center[1] - text.lines().count().saturating_sub(1) as f32 * line_height * 0.5;
                for (row, line) in text.lines().enumerate() {
                    let face =
                        GlyphFace::for_event_model_row(&node_fonts, index, &default_face, row);
                    sink.with_face(&face, node_metrics).push_line(
                        line,
                        (center[0], first_y + row as f32 * line_height),
                        node_metrics.font_size(),
                        label_rgba,
                        GpuTextSource::Node,
                        index,
                        crate::TextAlign::Center,
                    );
                }
                continue;
            }
            let face =
                GlyphFace::for_node(&node_fonts, *node_index as usize, &default_face, None, None);
            if let Some(rows) = markdown_rows {
                let (x, align) = placement.map_or((center[0], crate::TextAlign::Center), |entry| {
                    (
                        entry.x,
                        match entry.placement {
                            fm_layout::GanttLabelPlacement::Inside => crate::TextAlign::Center,
                            fm_layout::GanttLabelPlacement::OutsideLeft => crate::TextAlign::Right,
                            fm_layout::GanttLabelPlacement::OutsideRight => crate::TextAlign::Left,
                        },
                    )
                });
                sink.push_markdown_rows(
                    rows,
                    &face,
                    node_metrics,
                    (x, center[1]),
                    label_rgba,
                    index,
                    align,
                    &mut node_border_segments,
                );
                continue;
            }
            let mut node_sink = sink.with_face(&face, node_metrics);
            if let Some(entry) = placement {
                let align = match entry.placement {
                    fm_layout::GanttLabelPlacement::Inside => crate::TextAlign::Center,
                    fm_layout::GanttLabelPlacement::OutsideLeft => crate::TextAlign::Right,
                    fm_layout::GanttLabelPlacement::OutsideRight => crate::TextAlign::Left,
                };
                let line_height = node_metrics.font_size() * node_metrics.config().line_height;
                let first_y =
                    center[1] - text.lines().count().saturating_sub(1) as f32 * line_height * 0.5;
                for (row, line) in text.lines().enumerate() {
                    node_sink.push_line(
                        line,
                        (entry.x, first_y + row as f32 * line_height),
                        node_metrics.font_size(),
                        label_rgba,
                        GpuTextSource::Node,
                        index,
                        align,
                    );
                }
            } else {
                node_sink.push_centred_with_font(
                    text,
                    (center[0], center[1]),
                    node_metrics.font_size(),
                    label_rgba,
                    GpuTextSource::Node,
                    index,
                );
            }
        }

        for (node_index, bounds, card, color) in class_cards {
            for row in card.rows {
                let face = GlyphFace::for_class_row(&node_fonts, node_index, &default_face, &row);
                let mut sink = sink.with_face(&face, &metrics);
                let anchor = (
                    if row.centered() {
                        bounds.x + bounds.width * 0.5
                    } else {
                        bounds.x + fm_core::ClassCompartmentLayout::PADDING_X
                    },
                    bounds.y + row.center_y,
                );
                if row.centered() {
                    sink.push_centred_with_font(
                        &row.text,
                        anchor,
                        row.font_size,
                        color,
                        GpuTextSource::Node,
                        node_index,
                    );
                } else {
                    sink.push_left(
                        &row.text,
                        anchor,
                        row.font_size,
                        color,
                        GpuTextSource::Node,
                        node_index,
                    );
                }
            }
        }

        for (node_index, bounds, card, color) in er_cards {
            for run in card.text {
                let face = GlyphFace::for_er_row(&node_fonts, node_index, &default_face, &run);
                let mut sink = sink.with_face(&face, &metrics);
                if let Some(column) = run.column {
                    sink.push_left(
                        &run.text,
                        (
                            bounds.x
                                + fm_core::ErCardLayout::PADDING_X
                                + card.column_offsets[column],
                            bounds.y + run.center_y,
                        ),
                        run.font_size,
                        color,
                        GpuTextSource::Node,
                        node_index,
                    );
                } else {
                    sink.push_centred_with_font(
                        &run.text,
                        (bounds.x + bounds.width * 0.5, bounds.y + run.center_y),
                        run.font_size,
                        color,
                        GpuTextSource::Node,
                        node_index,
                    );
                }
            }
        }

        for (node_index, bounds, card, color) in requirement_cards {
            let top = bounds.y + ((bounds.height - card.height) * 0.5).max(0.0);
            for row in card.rows {
                let face =
                    GlyphFace::for_requirement_row(&node_fonts, node_index, &default_face, &row);
                let mut sink = sink.with_face(&face, &metrics);
                sink.push_centred_with_font(
                    &row.text,
                    (bounds.x + bounds.width * 0.5, top + row.center_y),
                    row.font_size,
                    color,
                    GpuTextSource::Node,
                    node_index,
                );
            }
        }

        for (node_index, bounds, card, color) in c4_cards {
            let top = bounds.y + ((bounds.height - card.height) * 0.5).max(0.0);
            for row in card.rows {
                let face = GlyphFace::for_c4_row(&node_fonts, node_index, &default_face, &row);
                let mut sink = sink.with_face(&face, &metrics);
                sink.push_centred_with_font(
                    &row.text,
                    (bounds.x + bounds.width * 0.5, top + row.center_y),
                    row.font_size,
                    color,
                    GpuTextSource::Node,
                    node_index,
                );
            }
        }

        for (node_index, bounds, card, color) in kanban_cards {
            let top = bounds.y + ((bounds.height - card.height) * 0.5).max(0.0);
            for row in card.rows {
                let face = GlyphFace::for_kanban_row(&node_fonts, node_index, &default_face, &row);
                let mut sink = sink.with_face(&face, &metrics);
                sink.push_left(
                    &row.text,
                    (bounds.x + card.padding, top + row.center_y),
                    row.font_size,
                    color,
                    GpuTextSource::Node,
                    node_index,
                );
            }
        }

        for (row, source, node_index, color) in journey_rows {
            let face = if source == GpuTextSource::Node {
                GlyphFace::for_node(&node_fonts, node_index as usize, &default_face, None, None)
            } else {
                default_face.clone()
            };
            let mut sink = sink.with_face(&face, &metrics);
            let center = row.bounds.center();
            sink.push_centred_with_font(
                &row.text,
                (center.x, center.y),
                row.font_size,
                color,
                source,
                node_index as usize,
            );
        }

        // Preserve every measured caption row, including its typography and C4 type subtitles.
        for (cluster, caption) in layout.clusters.iter().zip(&cluster_captions) {
            let mut colour = crate::renderer::resolve_cluster_text_color(ir, cluster.cluster_index)
                .as_deref()
                .and_then(parse_paint_rgba)
                .or_else(|| {
                    let variables = &ir.meta.theme_overrides.theme_variables;
                    variables
                        .get("primaryTextColor")
                        .or_else(|| variables.get("textColor"))
                        .and_then(|paint| parse_paint_rgba(paint))
                })
                .or_else(|| parse_paint_rgba(&config.label_color))
                .unwrap_or(DEFAULT_LABEL_RGBA);
            colour[3] *= crate::renderer::resolve_cluster_opacity(ir, cluster.cluster_index)
                .unwrap_or(1.0) as f32;
            for row in &caption.rows {
                let face = GlyphFace::for_cluster_row(&default_face, caption, row);
                let mut sink = sink.with_face(&face, &metrics);
                sink.push_left(
                    &row.text,
                    (
                        cluster.bounds.x + fm_layout::cluster_caption::CAPTION_INSET,
                        cluster.bounds.y + row.baseline
                            - (GLYPH_BASELINE_RATIO - 0.5) * caption.font_size,
                    ),
                    caption.font_size,
                    colour,
                    GpuTextSource::Cluster,
                    cluster.cluster_index,
                );
            }
        }

        // EDGE LABELS AND CARDINALITIES (bd-qj46q, bd-2ogh5). `draw_edges` emits a fill_text for a
        // labelled edge and one PER END for a class multiplicity, so without this pass a
        // `A -->|yes| B` flowchart planned its edge and dropped the word on it, and a class diagram
        // planned a relationship with no `1` or `many` at either end.
        //
        // Cardinalities are placed OUTSIDE the label branch on purpose, mirroring the raster pass:
        // an edge may carry cardinality and no label at all.
        let mut graph_label_placer =
            fm_layout::edge_labels::uses_graph_edge_labels(ir.diagram_type).then(|| {
                fm_layout::edge_labels::EdgeLabelPlacer::with_font_metrics(
                    ir,
                    layout,
                    config.padding as f32,
                    &metrics,
                )
            });
        let mut graph_label_plates = Vec::new();
        for (edge, caption) in layout.edges.iter().zip(&edge_captions) {
            if edge.bundled
                || ir
                    .edges
                    .get(edge.edge_index)
                    .is_some_and(|edge| edge.arrow == fm_core::ArrowType::Invisible)
            {
                continue;
            }
            let mut colour = crate::renderer::resolve_edge_label_color(ir, edge.edge_index)
                .as_deref()
                .and_then(parse_paint_rgba)
                .or_else(|| parse_paint_rgba(&config.label_color))
                .unwrap_or(DEFAULT_LABEL_RGBA);
            let opacity =
                crate::renderer::resolve_edge_opacity(ir, edge.edge_index).unwrap_or(1.0) as f32;
            colour[3] *= opacity;

            if let Some(message) = layout.extensions.sequence_message(edge.edge_index) {
                if opacity > 0.0 {
                    graph_label_plates.push(message.bounds);
                }
                let style = fm_layout::edge_labels::edge_label_style(ir, edge.edge_index);
                let face = GlyphFace::from_render_font(
                    &fm_layout::RenderFont::from_style(&style),
                    &default_face,
                );
                let label_metrics = fm_layout::edge_labels::edge_label_font_metrics(
                    &style,
                    &metrics,
                    message.font_size,
                );
                let mut sink = sink.with_face(&face, &label_metrics);
                for (row, text) in message.text.split('\n').enumerate() {
                    let center = message.line_center(row);
                    sink.push_centred_with_font(
                        text,
                        (center.x, center.y),
                        message.font_size,
                        colour,
                        GpuTextSource::Edge,
                        edge.edge_index,
                    );
                }
            } else if let Some(caption) = caption {
                let style = fm_layout::edge_labels::edge_label_style(ir, edge.edge_index);
                let face = GlyphFace::from_render_font(
                    &fm_layout::RenderFont::from_style(&style),
                    &default_face,
                );
                let technology_face = GlyphFace {
                    style: "italic".to_string(),
                    ..face.clone()
                };
                let label_metrics = fm_layout::edge_labels::edge_label_font_metrics(
                    &style,
                    &metrics,
                    font_px * 0.85,
                );
                let font = label_metrics.font_size();
                let line_height = (font_px * 1.2).max(font * 1.2);
                let mut sink = sink.with_face(&face, &label_metrics);
                if let Some(placer) = &mut graph_label_placer {
                    let lines = caption.line_count().max(1);
                    // Match TextSink's per-glyph advances: whole-string metrics can fuse joined
                    // emoji, but the atlas emits each glyph separately. Square cells also overhang.
                    let width = caption
                        .lines()
                        .map(|line| {
                            line.chars()
                                .filter(|glyph| !glyph.is_control())
                                .map(|glyph| {
                                    let mut encoded = [0; 4];
                                    label_metrics.estimate_width(glyph.encode_utf8(&mut encoded))
                                })
                                .sum::<f32>()
                        })
                        .fold(0.0_f32, f32::max)
                        + font
                        + 8.0;
                    let height = lines as f32 * line_height + 4.0;
                    let center = placer.place(edge, width, height);
                    if opacity > 0.0 {
                        graph_label_plates.push(LayoutRect {
                            x: center.x - width / 2.0,
                            y: center.y - height / 2.0,
                            width,
                            height,
                        });
                    }
                    sink.push_edge_caption(
                        caption,
                        (center.x, center.y),
                        font,
                        line_height,
                        colour,
                        edge.edge_index,
                        &technology_face,
                    );
                } else if let Some(anchor) = edge_label_anchor(&edge.points, font_px * 0.8) {
                    sink.push_edge_caption(
                        caption,
                        anchor,
                        font,
                        line_height,
                        colour,
                        edge.edge_index,
                        &technology_face,
                    );
                }
            }

            let (source_text, target_text) = edge_cardinality_texts(ir, edge);
            if (source_text.is_some() || target_text.is_some()) && edge.points.len() >= 2 {
                let last = edge.points.len() - 1;
                let ends = [
                    (source_text, 0, 1, GpuTextSource::EdgeSourceCardinality),
                    (
                        target_text,
                        last,
                        last - 1,
                        GpuTextSource::EdgeTargetCardinality,
                    ),
                ];
                for (text, from_idx, toward_idx, source) in ends {
                    let Some(text) = text else {
                        continue;
                    };
                    let from = edge.points[from_idx];
                    let toward = edge.points[toward_idx];
                    sink.push_centred_with_font(
                        text,
                        cardinality_anchor(from, toward, font_px * 1.2),
                        font_px * 0.85,
                        colour,
                        source,
                        edge.edge_index,
                    );
                }
            }
        }

        // Mirror captions share the symbol's reserved label region and authored typography.
        for (node_box, label) in layout
            .extensions
            .sequence_mirror_headers
            .iter()
            .zip(&mirror_labels)
        {
            if node_box.bounds.width <= 0.0
                || node_box.bounds.height <= 0.0
                || ir
                    .nodes
                    .get(node_box.node_index)
                    .is_some_and(|node| node.hidden)
            {
                continue;
            }
            let face =
                GlyphFace::for_node(&node_fonts, node_box.node_index, &default_face, None, None);
            let node_metrics = ir.effective_node_font_metrics(node_box.node_index, &metrics);
            let mut sink = sink.with_face(&face, node_metrics.as_ref());
            let kind = fm_layout::shapes::sequence_participant_kind(ir, node_box.node_index);
            let center = kind.map_or_else(
                || node_box.bounds.center(),
                |kind| {
                    fm_layout::shapes::sequence_participant_geometry(node_box.bounds, kind)
                        .label_bounds
                        .center()
                },
            );
            let color = if kind.is_some() {
                let mut color = crate::renderer::resolve_node_text_color(ir, node_box.node_index)
                    .as_deref()
                    .and_then(parse_paint_rgba)
                    .unwrap_or(sequence_label_color);
                color[3] *= crate::renderer::resolve_node_opacity(ir, node_box.node_index)
                    .unwrap_or(1.0) as f32;
                color
            } else {
                sequence_label_color
            };
            sink.push_centred(
                label.as_ref(),
                (center.x, center.y),
                color,
                GpuTextSource::MirrorHeader,
                node_box.node_index,
            );
        }

        // Note bodies share the raster pass's measured lines, font scale and top-left inset.
        for (index, note) in layout.extensions.sequence_notes.iter().enumerate() {
            if note.text.is_empty() {
                continue;
            }
            sink.push_left_multiline(
                note.text.as_str(),
                (
                    note.bounds.x + fm_layout::LayoutSequenceNote::PADDING_X,
                    note.bounds.y + fm_layout::LayoutSequenceNote::PADDING_Y,
                ),
                font_px * fm_layout::LayoutSequenceNote::FONT_SCALE,
                metrics.line_height_px() * fm_layout::LayoutSequenceNote::FONT_SCALE,
                sequence_label_color,
                GpuTextSource::SequenceNote,
                index,
            );
        }

        // Keyword, condition and alternative labels were collected with their frame geometry,
        // including branches with no message from which a renderer could reconstruct a row.
        for caption in &sequence_fragment_text {
            sink.push_line(
                &caption.text,
                caption.anchor,
                caption.font_size,
                sequence_label_color,
                GpuTextSource::SequenceFragment,
                caption.fragment_index,
                caption.align,
            );
        }

        // STATE-NOTE TEXT (bd-adabx). The SVG backend and Canvas2D pass both put this at the
        // layout-reserved `(x + 10, y + 8)` inset, use 80% text, and advance one 16.8px row per
        // source line. Centring it would make an annotation look like a node label and disagree
        // with the bounds that fm-layout measured for the note.
        for (index, note) in layout.extensions.state_notes.iter().enumerate() {
            if note.bounds.width <= 0.0 || note.bounds.height <= 0.0 {
                continue;
            }
            sink.push_left_multiline(
                note.text.as_str(),
                (note.bounds.x + 10.0, note.bounds.y + 8.0),
                STATE_NOTE_FONT_SIZE_PX * font_scale,
                STATE_NOTE_LINE_HEIGHT * font_scale,
                DEFAULT_LABEL_RGBA,
                GpuTextSource::StateNote,
                index,
            );
        }

        // AXIS LABELS (bd-adabx). `draw_axis_ticks` places each label three units to the right of
        // its own tick, with shared collision-free rows for Gantt dates. Axis ticks are not nodes,
        // so their extension index is
        // preserved in the run discriminator rather than borrowing an unrelated node index.
        for (axis_index, &axis_y) in axis_rows.iter().enumerate() {
            let axis_font_px = (AXIS_TICK_FONT_SIZE_PX * font_scale).max(8.0);
            for (index, tick) in layout.extensions.axis_ticks.iter().enumerate() {
                if tick.label.is_empty() {
                    continue;
                }
                let baseline =
                    layout
                        .extensions
                        .gantt_axis_rows
                        .get(axis_index)
                        .map_or(axis_y, |axis| {
                            fm_layout::gantt_axis_label_baseline(
                                *axis,
                                axis_label_rows[index],
                                &metrics,
                            )
                        });
                let center_y = baseline - (GLYPH_BASELINE_RATIO - 0.5) * axis_font_px;
                sink.push_left(
                    tick.label.as_str(),
                    (tick.position + 3.0, center_y),
                    axis_font_px,
                    parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA),
                    GpuTextSource::AxisTick,
                    index,
                );
            }
        }

        // BAND LABELS. Repeat the raster's caption policy and alphabetic baseline, keeping
        // journey/timeline section names and sequence participant names on their own headers.
        for (index, band) in layout.extensions.bands.iter().enumerate() {
            let draw_label = !((band.kind == fm_layout::LayoutBandKind::Section
                && ir.diagram_type == fm_core::DiagramType::Timeline)
                || (band.kind == fm_layout::LayoutBandKind::Lane
                    && matches!(
                        ir.diagram_type,
                        fm_core::DiagramType::Sequence | fm_core::DiagramType::Journey
                    )));
            if !draw_label || band.label.is_empty() {
                continue;
            }
            let label_font_px = if gantt_bands {
                BAND_LABEL_FONT_SIZE_PX * font_scale
            } else {
                (font_px * 0.82).max(8.0)
            };
            let baseline = band.bounds.y + if gantt_bands { font_px * 0.9 } else { 16.0 };
            sink.push_left(
                band.label.as_str(),
                (
                    band.bounds.x + if gantt_bands { 6.0 } else { 8.0 },
                    baseline - (GLYPH_BASELINE_RATIO - 0.5) * label_font_px,
                ),
                label_font_px,
                parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA),
                GpuTextSource::Band,
                index,
            );
        }

        // PACKET FIELD CONTINUATION LABELS (bd-adabx). SVG and Canvas repeat only the first line
        // of a multi-line packet label on every continued row.
        for continuation in &layout.extensions.packet_field_continuations {
            let Some(node) = ir.nodes.get(continuation.node_index) else {
                continue;
            };
            let label = node
                .label
                .and_then(|label| ir.labels.get(label.0))
                .map_or(node.id.as_str(), |label| {
                    label.text.split('\n').next().unwrap_or_default()
                });
            if label.is_empty()
                || continuation.bounds.width <= 0.0
                || continuation.bounds.height <= 0.0
            {
                continue;
            }
            sink.push_centred(
                label,
                (
                    continuation.bounds.x + (continuation.bounds.width * 0.5),
                    continuation.bounds.y + (continuation.bounds.height * 0.5),
                ),
                DEFAULT_LABEL_RGBA,
                GpuTextSource::PacketFieldContinuation,
                continuation.node_index,
            );
        }

        let packet_bit_color = parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
        for label in &packet_bits {
            sink.push_line(
                &label.text,
                (
                    label.x,
                    label.y - (GLYPH_BASELINE_RATIO - 0.5) * label.font_size,
                ),
                label.font_size,
                packet_bit_color,
                GpuTextSource::PacketBit,
                label.node_index,
                match label.align {
                    fm_layout::TextAlign::Start => crate::TextAlign::Left,
                    fm_layout::TextAlign::Middle => crate::TextAlign::Center,
                    fm_layout::TextAlign::End => crate::TextAlign::Right,
                },
            );
        }

        let pie_text_color = parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
        for (block, source, index) in pie_text_blocks {
            let align = match block.align {
                fm_layout::TextAlign::Start => crate::TextAlign::Left,
                fm_layout::TextAlign::Middle => crate::TextAlign::Center,
                fm_layout::TextAlign::End => crate::TextAlign::Right,
            };
            for (text, point) in block.rows() {
                sink.push_line(
                    text,
                    (point.x, point.y),
                    block.font_size,
                    pie_text_color,
                    source,
                    index,
                    align,
                );
            }
        }

        if let Some(chart) = &radar_chart {
            let color = parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
            for block in &chart.text {
                let (source, index) = match block.role {
                    fm_layout::RadarTextRole::Axis(index) => (GpuTextSource::RadarAxis, index),
                    fm_layout::RadarTextRole::Legend(index) => (GpuTextSource::RadarLegend, index),
                    fm_layout::RadarTextRole::Title => (GpuTextSource::DiagramTitle, 0),
                };
                let align = match block.align {
                    fm_layout::TextAlign::Start => crate::TextAlign::Left,
                    fm_layout::TextAlign::Middle => crate::TextAlign::Center,
                    fm_layout::TextAlign::End => crate::TextAlign::Right,
                };
                for (text, point) in block.rows() {
                    sink.push_line(
                        text,
                        (point.x, point.y),
                        block.font_size,
                        color,
                        source,
                        index,
                        align,
                    );
                }
            }
        }

        if let Some(chart) = &treemap_chart {
            for block in &chart.text {
                let (source, index) = match block.role {
                    fm_layout::TreemapTextRole::Label(node) => (GpuTextSource::TreemapLabel, node),
                    fm_layout::TreemapTextRole::Value(node) => (GpuTextSource::TreemapValue, node),
                    fm_layout::TreemapTextRole::DetailPath(node) => {
                        (GpuTextSource::TreemapDetail, node)
                    }
                    fm_layout::TreemapTextRole::Reference(node) => {
                        (GpuTextSource::TreemapReference, node)
                    }
                    fm_layout::TreemapTextRole::Title => (GpuTextSource::DiagramTitle, 0),
                };
                let align = match block.align {
                    fm_layout::TextAlign::Start => crate::TextAlign::Left,
                    fm_layout::TextAlign::Middle => crate::TextAlign::Center,
                    fm_layout::TextAlign::End => crate::TextAlign::Right,
                };
                let mut color =
                    parse_paint_rgba(block.color.as_deref().unwrap_or(&config.label_color))
                        .unwrap_or(DEFAULT_LABEL_RGBA);
                color[3] *= block.opacity;
                let face = GlyphFace::from_render_font(&block.font, &default_face);
                let mut sink = sink.with_face(&face, &metrics);
                for (text, point) in block.rows() {
                    let first_quad = sink.quads.len();
                    sink.push_line(
                        text,
                        (point.x, point.y),
                        block.font_size,
                        color,
                        source,
                        index,
                        align,
                    );
                    if let Some(clip) = block.clip {
                        sink.clip_last_row(first_quad, clip);
                    }
                }
            }
        }

        let annotation_color = parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
        if let Some(version) = info_version {
            sink.push_centred_with_font(
                version,
                (100.0, 40.0),
                32.0,
                annotation_color,
                GpuTextSource::InfoVersion,
                0,
            );
        }

        let mut bounds = treemap_chart
            .as_ref()
            .map(|chart| chart.bounds)
            .or_else(|| radar_chart.as_ref().map(|chart| chart.bounds))
            .unwrap_or_else(|| {
                pie_layout.as_ref().map_or_else(
                    || {
                        graph_label_placer
                            .as_ref()
                            .map_or(layout.bounds, |placer| placer.bounds())
                    },
                    |pie| pie.bounds,
                )
            });
        include_text_quad_bounds(&mut bounds, sink.quads);

        if let Some(title) = generic_title.filter(|title| !title.is_empty()) {
            let line_height = font_px * metrics.config().line_height;
            let title_height =
                font_px + title.lines().count().saturating_sub(1) as f32 * line_height;
            sink.push_centred_with_font(
                title,
                (
                    bounds.x + bounds.width * 0.5,
                    bounds.y - font_px.max(12.0) - title_height * 0.5,
                ),
                font_px,
                annotation_color,
                GpuTextSource::DiagramTitle,
                0,
            );
            include_text_quad_bounds(&mut bounds, sink.quads);
        }

        if let Some(entries) = &c4_legend {
            // Unlike the fixed Canvas viewport overlay, this panel is part of the GPU's
            // exported diagram. Measure both columns so large configured fonts remain legible
            // and auto-fit includes the complete legend without obscuring graph content.
            let heading_size = font_px * 0.82;
            let entry_size = font_px * 0.72;
            let inset_x = (font_px * 0.5).max(14.0);
            let inset_y = (font_px * 0.4).max(12.0);
            let row_height = (entry_size * metrics.config().line_height).max(18.0);
            let column_width = entries
                .iter()
                .map(|entry| metrics.estimate_width(entry) * 0.72)
                .fold(0.0_f32, f32::max);
            let body_top = (inset_y + heading_size * metrics.config().line_height + 8.0).max(36.0);
            let panel = LayoutRect {
                x: bounds.x,
                y: bounds.y + bounds.height + font_px.max(12.0),
                width: (column_width * 2.0 + inset_x * 3.0)
                    .max(metrics.estimate_width("C4 Legend") * 0.82 + inset_x * 2.0)
                    .max(320.0),
                height: body_top + entries.len().div_ceil(2) as f32 * row_height + inset_y,
            };
            let mut fill = parse_paint_rgba(&config.node_fill).unwrap_or(DEFAULT_NODE_FILL_RGBA);
            fill[3] *= 0.96;
            node_instances.push(xy_node(
                panel,
                GpuNodeShape::Rect,
                fill,
                parse_paint_rgba(&config.cluster_stroke).unwrap_or(DEFAULT_CLUSTER_STROKE_RGBA),
                1.0,
            ));
            sink.with_face(&legend_heading_face, &metrics).push_left(
                "C4 Legend",
                (panel.x + inset_x, panel.y + inset_y + heading_size * 0.5),
                heading_size,
                annotation_color,
                GpuTextSource::C4Legend,
                0,
            );
            for (index, entry) in entries.iter().enumerate() {
                sink.push_left(
                    entry,
                    (
                        panel.x + inset_x + (index % 2) as f32 * panel.width * 0.5,
                        panel.y + body_top + (index / 2) as f32 * row_height + entry_size * 0.5,
                    ),
                    entry_size,
                    annotation_color,
                    GpuTextSource::C4Legend,
                    index + 1,
                );
            }
            bounds.width = bounds.width.max(panel.width);
            bounds.height = panel.y + panel.height - bounds.y;
        }

        // Keep existing ordinary-text offsets stable. The device submits this tail only after
        // all ordinary labels and the counter capsules, with lifecycle crosses above both.
        let sequence_number_quad_start = sink.quads.len();
        let number_text_color =
            parse_paint_rgba(config.background.as_deref().unwrap_or(&config.node_fill))
                .unwrap_or(DEFAULT_NODE_FILL_RGBA);
        for number in &sequence_numbers {
            sink.push_centred_with_font(
                &number.text,
                (number.bounds.center().x, number.bounds.center().y),
                number.font_size,
                number_text_color,
                GpuTextSource::SequenceNumber,
                number.edge_index,
            );
        }

        if !graph_label_plates.is_empty() {
            edge_segments = clip_segments_around_labels(&edge_segments, &graph_label_plates);
        }
        // Text can extend beyond the graph's geometry, especially with authored large faces
        // or chart annotations. The camera must fit the actual label quads as well as nodes.
        include_text_quad_bounds(&mut bounds, &text_quads);
        for label in &packet_bits {
            let left = bounds.x.min(label.bounds.x);
            let top = bounds.y.min(label.bounds.y);
            let right = (bounds.x + bounds.width).max(label.bounds.x + label.bounds.width);
            let bottom = (bounds.y + bounds.height).max(label.bounds.y + label.bounds.height);
            bounds = LayoutRect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            };
        }
        for number in &sequence_numbers {
            let left = bounds.x.min(number.bounds.x);
            let top = bounds.y.min(number.bounds.y);
            let right = (bounds.x + bounds.width).max(number.bounds.x + number.bounds.width);
            let bottom = (bounds.y + bounds.height).max(number.bounds.y + number.bounds.height);
            bounds = LayoutRect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            };
        }

        Self {
            bounds,
            background: config.background.as_deref().and_then(parse_paint_rgba),
            link_mode: config.link_mode,
            xy_plot_instances: Vec::new(),
            xy_axis_segments: Vec::new(),
            xy_area_triangles: radar_triangles,
            xy_bar_instances: Vec::new(),
            cluster_instances,
            cluster_border_segments,
            band_lane_segments,
            band_section_instances,
            er_marker_segments,
            treemap_tile_instances,
            radar_segments,
            band_column_segments,
            axis_tick_segments,
            cluster_divider_segments,
            state_note_leader_segments,
            state_note_instances,
            mirror_header_instances,
            packet_field_continuation_instances,
            activation_instances,
            sequence_background_instances,
            lifecycle_marker_segments,
            sequence_fragment_instances,
            sequence_fragment_border_segments,
            sequence_note_instances,
            edge_segments,
            arrowheads,
            sequence_central_connection_start,
            pie_wedges,
            node_instances,
            node_fill_triangles,
            node_border_segments,
            text_quads,
            sequence_number_instances,
            sequence_number_quad_start,
            text_runs,
            glyph_atlas,
        }
    }

    /// Build a GPU plan whose path-end markers come from the exact render scene SVG consumes.
    ///
    /// `from_layout` remains available to callers that only have layout geometry.  Browser WebGPU
    /// rendering has the shared [`RenderScene`], however, and must use this entrypoint: relation
    /// markers such as `o--`, `*--`, and `<|--` are scene primitives whose shape and endpoint
    /// tangent are not recoverable from a layout edge alone.
    #[must_use]
    pub fn from_layout_and_scene(
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        scene: &RenderScene,
        edge_stroke_width: f32,
    ) -> Self {
        Self::from_layout_and_scene_with_config(
            ir,
            layout,
            scene,
            &crate::CanvasRenderConfig {
                edge_stroke_width: f64::from(edge_stroke_width),
                ..Default::default()
            },
        )
    }

    /// Build scene markers and text using the resolved rendering configuration.
    #[must_use]
    pub fn from_layout_and_scene_with_config(
        ir: &MermaidDiagramIr,
        layout: &DiagramLayout,
        scene: &RenderScene,
        config: &crate::CanvasRenderConfig,
    ) -> Self {
        let mut plan = Self::from_layout_with_config(ir, layout, config);
        if let Some(background) = scene.background.as_deref().and_then(parse_paint_rgba) {
            plan.background = Some(background);
        }
        // A chart's connections are data series, not directed graph relationships. The
        // generic scene must not reintroduce markers after dedicated chart planning.
        if !matches!(
            ir.diagram_type,
            fm_core::DiagramType::XyChart | fm_core::DiagramType::QuadrantChart
        ) {
            plan.arrowheads = scene_marker_instances(&scene.root);
            // Scene paths supply marker geometry; the same effective paints as their connectors
            // supply color and opacity. Replacing the direct markers must not discard linkStyle,
            // theme variables, configured alpha, or a hollow marker's separate fill.
            let mut effective_config = config.clone();
            effective_config.apply_theme_overrides(&ir.meta.theme_overrides);
            plan.arrowheads.retain(|marker| {
                ir.edges.get(marker.edge_index as usize).is_none()
                    || crate::renderer::edge_stroke_visible(
                        ir,
                        marker.edge_index as usize,
                        &effective_config,
                    )
            });
            for marker in &mut plan.arrowheads {
                if ir.edges.get(marker.edge_index as usize).is_some() {
                    apply_edge_marker_paint(marker, ir, &effective_config);
                }
            }
            // Central connections are filled scene paths, not endpoint-marker attributes.
            // Rebuild them after replacing and repainting the ordinary scene markers so
            // they are neither lost nor confused with ordinary endpoint markers.
            plan.sequence_central_connection_start = append_sequence_central_markers(
                ir,
                layout,
                &effective_config,
                &effective_config.font_metrics(),
                &mut plan.arrowheads,
            );
        }
        plan
    }
}

fn append_sequence_central_markers(
    ir: &MermaidDiagramIr,
    layout: &DiagramLayout,
    config: &crate::CanvasRenderConfig,
    metrics: &fm_core::FontMetrics,
    arrowheads: &mut Vec<GpuArrowheadInstance>,
) -> Option<usize> {
    if ir.diagram_type != fm_core::DiagramType::Sequence {
        return None;
    }
    let start = arrowheads.len();
    for edge in &layout.edges {
        if !crate::renderer::edge_stroke_visible(ir, edge.edge_index, config) {
            continue;
        }
        let color = resolved_edge_color(ir, edge.edge_index, config);
        for marker in fm_layout::LayoutSequenceCentralMarker::for_edge(ir, edge, metrics) {
            arrowheads.push(GpuArrowheadInstance {
                position: [marker.center.x, marker.center.y],
                angle: 0.0,
                // The circle SDF has a radius of 0.4 in marker-local coordinates.
                size: marker.radius / 0.4,
                edge_index: edge.edge_index.try_into().unwrap_or(u32::MAX),
                kind: GpuMarkerKind::Circle as u32,
                color,
                fill: color,
            });
        }
    }
    (arrowheads.len() > start).then_some(start)
}

impl GpuRenderPlan {
    /// Quadrant coordinates describe data points, not label-sized graph nodes. Reuse the
    /// measured chart composition for the GPU's backgrounds, marker sizes, and text anchors.
    fn from_quadrant(
        ir: &MermaidDiagramIr,
        meta: &fm_core::IrQuadrantMeta,
        layout: &DiagramLayout,
        config: &crate::CanvasRenderConfig,
        metrics: &fm_core::FontMetrics,
    ) -> Self {
        let chart = fm_layout::QuadrantChartLayout::new(
            layout,
            meta,
            ir.meta.title.as_deref().or(meta.title.as_deref()),
            (0.0, 0.0),
            metrics,
            8.0,
            metrics.font_size() * 0.5,
        );
        let plot = chart.plot;
        let (left, top) = (plot.x, plot.y);
        let (right, bottom) = (left + plot.width, top + plot.height);
        let (mid_x, mid_y) = (left + plot.width / 2.0, top + plot.height / 2.0);
        let text_color = parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
        let edge_color = parse_paint_rgba(&config.edge_stroke).unwrap_or(DEFAULT_EDGE_STROKE_RGBA);
        let background = config.background.as_deref().and_then(parse_paint_rgba);
        let plate_color = background.unwrap_or([1.0, 1.0, 1.0, 1.0]);
        let mut xy_plot_instances = Vec::new();
        // The document surface is the render pass's clear color. A chart-sized duplicate
        // would composite translucent backgrounds twice and leave viewport margins different.
        for (index, (x, y)) in [(mid_x, top), (left, top), (left, mid_y), (mid_x, mid_y)]
            .into_iter()
            .enumerate()
        {
            let mut color =
                parse_paint_rgba(&config.accents[index]).unwrap_or(DEFAULT_NODE_FILL_RGBA);
            color[3] *= 0.10;
            xy_plot_instances.push(xy_node(
                LayoutRect {
                    x,
                    y,
                    width: plot.width / 2.0,
                    height: plot.height / 2.0,
                },
                GpuNodeShape::Rect,
                color,
                [0.0; 4],
                0.0,
            ));
        }
        let mut xy_axis_segments = vec![
            xy_segment([mid_x, top], [mid_x, bottom], edge_color, 1.0, [0.0; 2]),
            xy_segment([left, mid_y], [right, mid_y], edge_color, 1.0, [0.0; 2]),
        ];
        let mut grid_color = edge_color;
        grid_color[3] *= 0.3;
        for fraction in [0.25, 0.75] {
            xy_axis_segments.push(xy_segment(
                [left + plot.width * fraction, top],
                [left + plot.width * fraction, bottom],
                grid_color,
                0.5,
                [4.0, 4.0],
            ));
            xy_axis_segments.push(xy_segment(
                [left, top + plot.height * fraction],
                [right, top + plot.height * fraction],
                grid_color,
                0.5,
                [4.0, 4.0],
            ));
        }
        let mut leader_color = edge_color;
        leader_color[3] *= 0.65;
        for leader in &chart.leaders {
            xy_axis_segments.push(xy_segment(
                [leader.start.x, leader.start.y],
                [leader.end.x, leader.end.y],
                leader_color,
                0.75,
                [0.0; 2],
            ));
        }
        let mut plate_fill = plate_color;
        plate_fill[3] *= 0.92;
        let xy_bar_instances = chart
            .labels
            .iter()
            .map(|label| {
                xy_node(
                    label.bounds,
                    GpuNodeShape::RoundedRect,
                    plate_fill,
                    [0.0; 4],
                    0.0,
                )
            })
            .collect();
        let node_instances = chart
            .points
            .iter()
            .enumerate()
            .map(|(index, point)| {
                let (fill, stroke) =
                    crate::renderer::quadrant_point_colors(meta.points.get(index), index, config);
                GpuNodeInstance {
                    center: [point.center.x, point.center.y],
                    half_extent: [point.radius, point.radius],
                    fill: parse_paint_rgba(&fill).unwrap_or(DEFAULT_NODE_FILL_RGBA),
                    stroke: parse_paint_rgba(&stroke).unwrap_or(plate_color),
                    stroke_width: point.stroke_width,
                    shape: GpuNodeShape::Circle as u32,
                    node_index: u32::try_from(point.node_index).unwrap_or(u32::MAX),
                }
            })
            .collect();

        let max_font_px = chart
            .annotations
            .iter()
            .map(|text| text.font_size)
            .chain(chart.headings.iter().map(|text| text.font_size))
            .fold(chart.label_font_size, f32::max);
        let cell_px = ((DEFAULT_GLYPH_CELL_PX as f32) * (max_font_px / DEFAULT_FONT_SIZE_PX))
            .ceil()
            .clamp(DEFAULT_GLYPH_CELL_PX as f32, 256.0) as u32;
        let default_face = GlyphFace::new(&config.font_family);
        let glyph_atlas = GlyphAtlasPlan::for_styled_texts(
            chart
                .headings
                .iter()
                .flat_map(|heading| heading.lines.iter().map(String::as_str))
                .chain(
                    chart
                        .labels
                        .iter()
                        .flat_map(|label| label.lines.iter().map(String::as_str)),
                )
                .chain(
                    chart
                        .annotations
                        .iter()
                        .flat_map(|text| text.lines.iter().map(String::as_str)),
                )
                .map(|text| (default_face.clone(), text)),
            cell_px,
        );
        let mut text_quads = Vec::new();
        let mut text_runs = Vec::new();
        let mut sink = TextSink {
            atlas: &glyph_atlas,
            face_index: glyph_atlas.face_index(&default_face).unwrap_or(0),
            quads: &mut text_quads,
            runs: &mut text_runs,
            metrics,
        };
        for heading in &chart.headings {
            for (line, text) in heading.lines.iter().enumerate() {
                sink.push_left(
                    text,
                    (
                        heading.bounds.x,
                        heading.bounds.y + heading.font_size * (0.65 + line as f32 * 1.3),
                    ),
                    heading.font_size,
                    text_color,
                    GpuTextSource::QuadrantLabel,
                    heading.quadrant_index,
                );
            }
        }
        for annotation in &chart.annotations {
            let (source, index) = match annotation.role {
                fm_layout::QuadrantTextRole::XAxisLeft => (GpuTextSource::QuadrantAxis, 0),
                fm_layout::QuadrantTextRole::XAxisRight => (GpuTextSource::QuadrantAxis, 1),
                fm_layout::QuadrantTextRole::YAxisTop => (GpuTextSource::QuadrantAxis, 2),
                fm_layout::QuadrantTextRole::YAxisBottom => (GpuTextSource::QuadrantAxis, 3),
                fm_layout::QuadrantTextRole::Title => (GpuTextSource::DiagramTitle, 0),
            };
            let align = match annotation.align {
                fm_layout::TextAlign::Start => crate::TextAlign::Left,
                fm_layout::TextAlign::Middle => crate::TextAlign::Center,
                fm_layout::TextAlign::End => crate::TextAlign::Right,
            };
            for (text, position) in annotation.rows() {
                sink.push_line(
                    text,
                    (
                        position.x,
                        position.y - (GLYPH_BASELINE_RATIO - 0.5) * annotation.font_size,
                    ),
                    annotation.font_size,
                    text_color,
                    source,
                    index,
                    align,
                );
            }
        }
        for (label, point) in chart.labels.iter().zip(&chart.points) {
            for (line, text) in label.lines.iter().enumerate() {
                sink.push_left(
                    text,
                    (
                        label.bounds.x + 3.0,
                        label.bounds.y + 2.0 + chart.label_font_size * (0.65 + line as f32 * 1.3),
                    ),
                    chart.label_font_size,
                    text_color,
                    GpuTextSource::Node,
                    point.node_index,
                );
            }
        }
        let mut bounds = chart.bounds;
        include_text_quad_bounds(&mut bounds, &text_quads);
        Self {
            bounds,
            background: config.background.as_deref().and_then(parse_paint_rgba),
            link_mode: config.link_mode,
            xy_plot_instances,
            xy_axis_segments,
            xy_area_triangles: Vec::new(),
            xy_bar_instances,
            cluster_instances: Vec::new(),
            cluster_border_segments: Vec::new(),
            band_lane_segments: Vec::new(),
            band_section_instances: Vec::new(),
            band_column_segments: Vec::new(),
            treemap_tile_instances: Vec::new(),
            radar_segments: Vec::new(),
            axis_tick_segments: Vec::new(),
            cluster_divider_segments: Vec::new(),
            state_note_leader_segments: Vec::new(),
            state_note_instances: Vec::new(),
            mirror_header_instances: Vec::new(),
            packet_field_continuation_instances: Vec::new(),
            activation_instances: Vec::new(),
            sequence_background_instances: Vec::new(),
            lifecycle_marker_segments: Vec::new(),
            sequence_fragment_instances: Vec::new(),
            sequence_fragment_border_segments: Vec::new(),
            sequence_note_instances: Vec::new(),
            edge_segments: Vec::new(),
            arrowheads: Vec::new(),
            sequence_central_connection_start: None,
            er_marker_segments: Vec::new(),
            pie_wedges: Vec::new(),
            node_instances,
            node_fill_triangles: Vec::new(),
            node_border_segments: Vec::new(),
            sequence_number_instances: Vec::new(),
            sequence_number_quad_start: text_quads.len(),
            text_quads,
            text_runs,
            glyph_atlas,
        }
    }

    /// XY charts consume the same domain, category slots, and measured mark boxes as
    /// Canvas2D. Generic node labels and directed graph markers do not belong in a chart.
    fn from_xychart(
        ir: &MermaidDiagramIr,
        meta: &fm_core::IrXyChartMeta,
        layout: &DiagramLayout,
        config: &crate::CanvasRenderConfig,
        metrics: &fm_core::FontMetrics,
    ) -> Self {
        use fm_core::IrXySeriesKind;
        use fm_layout::{TextAlign, XyChartTextRole};

        let font_px = metrics.font_size();
        // The caller has already applied source theme variables, just as Canvas2D does
        // before drawing chart axes and series. Keep intrinsic paint alpha in every channel;
        // the bar and area passes apply their own coverage below.
        let label_color = parse_paint_rgba(&config.label_color).unwrap_or(DEFAULT_LABEL_RGBA);
        let edge_color = parse_paint_rgba(&config.edge_stroke).unwrap_or(DEFAULT_EDGE_STROKE_RGBA);
        let point_outline = config
            .background
            .as_deref()
            .and_then(parse_paint_rgba)
            .or_else(|| parse_paint_rgba(&config.node_fill))
            .unwrap_or(DEFAULT_NODE_FILL_RGBA);
        let plot = fm_layout::xychart_plot_bounds(meta, layout.bounds);
        let (left, top) = (plot.x, plot.y);
        let (right, bottom) = (left + plot.width, top + plot.height);
        let (min, max) = fm_layout::resolve_xychart_y_domain(meta);
        let categories = fm_layout::xychart_categories(meta);
        let mut axes = Vec::new();
        let labels = fm_layout::xychart_text_rows(ir, meta, layout, metrics);
        for value in fm_layout::xychart_y_ticks(min, max) {
            let (from, to, tick_end) = if meta.horizontal {
                let x = fm_layout::xychart_value_to_x(value, min, max, plot);
                ([x, top], [x, bottom], [x, top - 5.0])
            } else {
                let y = fm_layout::xychart_value_to_y(value, min, max, plot);
                ([left, y], [right, y], [left - 5.0, y])
            };
            axes.push(xy_segment(
                from,
                to,
                [148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.35],
                1.0,
                [4.0, 4.0],
            ));
            axes.push(xy_segment(from, tick_end, label_color, 1.0, [0.0, 0.0]));
        }
        axes.push(xy_segment(
            [left, top],
            [left, bottom],
            edge_color,
            1.5,
            [0.0, 0.0],
        ));
        let axis_y = if meta.horizontal { top } else { bottom };
        axes.push(xy_segment(
            [left, axis_y],
            [right, axis_y],
            edge_color,
            1.5,
            [0.0, 0.0],
        ));

        let band = if meta.horizontal {
            plot.height
        } else {
            plot.width
        } / categories.len().max(1) as f32;
        for index in 0..categories.len() {
            let position = band * (index as f32 + 0.5);
            let (from, to) = if meta.horizontal {
                let y = top + position;
                ([left - 5.0, y], [left, y])
            } else {
                let x = left + position;
                ([x, bottom], [x, bottom + 5.0])
            };
            axes.push(xy_segment(from, to, label_color, 1.0, [0.0, 0.0]));
        }

        let max_font_px = labels
            .iter()
            .map(|label| label.font_size)
            .fold(font_px, f32::max);
        let cell_px = ((DEFAULT_GLYPH_CELL_PX as f32) * (max_font_px / DEFAULT_FONT_SIZE_PX))
            .ceil()
            .clamp(DEFAULT_GLYPH_CELL_PX as f32, 256.0) as u32;
        let default_face = GlyphFace::new(&config.font_family);
        let title_face = GlyphFace {
            weight: "600".into(),
            ..default_face.clone()
        };
        let label_face = |role| {
            if role == XyChartTextRole::DiagramTitle {
                &title_face
            } else {
                &default_face
            }
        };
        let glyph_atlas = GlyphAtlasPlan::for_styled_texts(
            labels
                .iter()
                .map(|label| (label_face(label.role).clone(), label.text.as_str())),
            cell_px,
        );
        let mut text_quads = Vec::new();
        let mut text_runs = Vec::new();
        let mut sink = TextSink {
            atlas: &glyph_atlas,
            face_index: glyph_atlas.face_index(&default_face).unwrap_or(0),
            quads: &mut text_quads,
            runs: &mut text_runs,
            metrics,
        };
        for label in labels.into_iter().filter(|label| !label.text.is_empty()) {
            sink.face_index = glyph_atlas.face_index(label_face(label.role)).unwrap_or(0);
            let source = match label.role {
                XyChartTextRole::BarValue => GpuTextSource::Node,
                XyChartTextRole::Category => GpuTextSource::XyCategory,
                XyChartTextRole::ValueTick => GpuTextSource::XyValueTick,
                XyChartTextRole::AxisTitle => GpuTextSource::XyAxisTitle,
                XyChartTextRole::DiagramTitle => GpuTextSource::DiagramTitle,
            };
            // Canvas uses an alphabetic baseline. Glyph cells share the explicit atlas
            // baseline, so convert it to the cell-centre anchor used by TextSink.
            let anchor = (
                label.anchor.0,
                label.anchor.1 - (GLYPH_BASELINE_RATIO - 0.5) * label.font_size,
            );
            match label.align {
                TextAlign::Start => sink.push_left(
                    &label.text,
                    anchor,
                    label.font_size,
                    label_color,
                    source,
                    label.index,
                ),
                TextAlign::End => sink.push_right(
                    &label.text,
                    anchor,
                    label.font_size,
                    label_color,
                    source,
                    label.index,
                ),
                TextAlign::Middle => sink.push_centred_with_font(
                    &label.text,
                    anchor,
                    label.font_size,
                    label_color,
                    source,
                    label.index,
                ),
            }
        }

        let mut bounds = layout.bounds;
        include_text_quad_bounds(&mut bounds, &text_quads);

        let mut node_instances = Vec::new();
        let mut edge_segments = Vec::new();
        let mut xy_area_triangles = Vec::new();
        let mut xy_bar_instances = Vec::new();
        let by_index: std::collections::BTreeMap<_, _> = layout
            .nodes
            .iter()
            .map(|node| (node.node_index, node))
            .collect();
        let baseline = min.min(0.0).max(max.min(0.0));
        let baseline = if meta.horizontal {
            fm_layout::xychart_value_to_x(baseline, min, max, plot)
        } else {
            fm_layout::xychart_value_to_y(baseline, min, max, plot)
        };
        for (series_index, series) in meta.series.iter().enumerate() {
            let color = parse_paint_rgba(&config.accents[series_index % config.accents.len()])
                .unwrap_or(DEFAULT_NODE_FILL_RGBA);
            let nodes: Vec<_> = series
                .nodes
                .iter()
                .filter_map(|id| by_index.get(&id.0).copied())
                .collect();
            let is_bar = series.kind == IrXySeriesKind::Bar;
            for node in &nodes {
                let mut mark = xy_node(
                    node.bounds,
                    if is_bar {
                        GpuNodeShape::Rect
                    } else {
                        GpuNodeShape::Circle
                    },
                    color,
                    if is_bar { color } else { point_outline },
                    if is_bar { 1.0 } else { 2.0 },
                );
                mark.node_index = u32::try_from(node.node_index).unwrap_or(u32::MAX);
                if is_bar {
                    mark.fill[3] *= 0.78;
                    xy_bar_instances.push(mark);
                } else {
                    let radius = (node.bounds.width.min(node.bounds.height) / 2.0).max(3.5);
                    mark.half_extent = [radius, radius];
                    node_instances.push(mark);
                }
            }
            if is_bar {
                continue;
            }
            for pair in nodes.windows(2) {
                let first = pair[0].bounds.center();
                let last = pair[1].bounds.center();
                let first = [first.x, first.y];
                let last = [last.x, last.y];
                edge_segments.push(xy_segment(first, last, color, 3.0, [0.0, 0.0]));
                if series.kind == IrXySeriesKind::Area {
                    let fill = [color[0], color[1], color[2], color[3] * 0.16];
                    push_xy_area_strip(
                        &mut xy_area_triangles,
                        first,
                        last,
                        baseline,
                        meta.horizontal,
                        fill,
                    );
                }
            }
        }

        Self {
            bounds,
            background: config.background.as_deref().and_then(parse_paint_rgba),
            link_mode: config.link_mode,
            xy_plot_instances: vec![xy_node(
                plot,
                GpuNodeShape::Rect,
                [148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.06],
                [148.0 / 255.0, 163.0 / 255.0, 184.0 / 255.0, 0.16],
                1.0,
            )],
            xy_axis_segments: axes,
            xy_area_triangles,
            xy_bar_instances,
            cluster_instances: Vec::new(),
            cluster_border_segments: Vec::new(),
            band_lane_segments: Vec::new(),
            band_section_instances: Vec::new(),
            band_column_segments: Vec::new(),
            treemap_tile_instances: Vec::new(),
            radar_segments: Vec::new(),
            axis_tick_segments: Vec::new(),
            cluster_divider_segments: Vec::new(),
            state_note_leader_segments: Vec::new(),
            state_note_instances: Vec::new(),
            mirror_header_instances: Vec::new(),
            packet_field_continuation_instances: Vec::new(),
            activation_instances: Vec::new(),
            sequence_background_instances: Vec::new(),
            lifecycle_marker_segments: Vec::new(),
            sequence_fragment_instances: Vec::new(),
            sequence_fragment_border_segments: Vec::new(),
            sequence_note_instances: Vec::new(),
            edge_segments,
            arrowheads: Vec::new(),
            sequence_central_connection_start: None,
            er_marker_segments: Vec::new(),
            pie_wedges: Vec::new(),
            node_instances,
            node_fill_triangles: Vec::new(),
            node_border_segments: Vec::new(),
            sequence_number_instances: Vec::new(),
            sequence_number_quad_start: text_quads.len(),
            text_quads,
            text_runs,
            glyph_atlas,
        }
    }
}

fn include_text_quad_bounds(bounds: &mut LayoutRect, quads: &[GpuTextQuad]) {
    for quad in quads {
        let left = bounds.x.min(quad.center[0] - quad.half_extent[0]);
        let top = bounds.y.min(quad.center[1] - quad.half_extent[1]);
        let right = (bounds.x + bounds.width).max(quad.center[0] + quad.half_extent[0]);
        let bottom = (bounds.y + bounds.height).max(quad.center[1] + quad.half_extent[1]);
        *bounds = LayoutRect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        };
    }
}

/// Tessellate a closed, flattened path using the nonzero winding rule used by SVG and Canvas.
/// A triangle fan is incorrect for concave or self-crossing paths, including radar curves,
/// stars, lightning bolts, and hourglass nodes.
/// Horizontal slabs split at both vertices and crossings keep their interiors disjoint.
fn tessellate_nonzero_fill(
    segments: &[(LayoutPoint, LayoutPoint)],
    color: [f32; 4],
    out: &mut Vec<GpuTriangleInstance>,
) {
    let mut edges: Vec<_> = segments
        .iter()
        .copied()
        .filter(|(a, b)| finite_point(a) && finite_point(b) && a.y != b.y)
        .collect();
    // Ordering by the start of each edge's vertical span avoids testing unrelated
    // flattened curve pieces against one another on dense radar wheels.
    edges.sort_by(|(a, b), (c, d)| a.y.min(b.y).total_cmp(&c.y.min(d.y)));
    let mut levels: Vec<f64> = edges
        .iter()
        .flat_map(|(a, b)| [f64::from(a.y), f64::from(b.y)])
        .collect();
    for (index, &(a, b)) in edges.iter().enumerate() {
        for &(c, d) in &edges[index + 1..] {
            if c.y.min(d.y) >= a.y.max(b.y) {
                break;
            }
            if a.x.min(b.x) > c.x.max(d.x) || c.x.min(d.x) > a.x.max(b.x) {
                continue;
            }
            let (rx, ry) = (f64::from(b.x - a.x), f64::from(b.y - a.y));
            let (sx, sy) = (f64::from(d.x - c.x), f64::from(d.y - c.y));
            let denominator = rx * sy - ry * sx;
            if denominator == 0.0 {
                continue;
            }
            let (qx, qy) = (f64::from(c.x - a.x), f64::from(c.y - a.y));
            let t = (qx * sy - qy * sx) / denominator;
            let u = (qx * ry - qy * rx) / denominator;
            if t > 0.0 && t < 1.0 && u > 0.0 && u < 1.0 {
                levels.push(f64::from(a.y) + t * ry);
            }
        }
    }
    levels.sort_by(f64::total_cmp);
    levels.dedup();
    let mut first_pending = 0;
    let mut active = Vec::new();
    let mut spans: Vec<[[f64; 2]; 4]> = Vec::new();
    let mut last_span: std::collections::BTreeMap<(usize, usize), usize> =
        std::collections::BTreeMap::new();
    for pair in levels.windows(2) {
        let (top, bottom) = (pair[0], pair[1]);
        if bottom - top <= 1e-7 {
            continue;
        }
        let middle = f64::midpoint(top, bottom);
        while let Some(&(a, b)) = edges.get(first_pending) {
            if f64::from(a.y.min(b.y)) >= middle {
                break;
            }
            active.push((first_pending, a, b));
            first_pending += 1;
        }
        active.retain(|(_, a, b)| f64::from(a.y.max(b.y)) > middle);
        let mut crossings = Vec::new();
        for &(index, a, b) in &active {
            let x_at = |y: f64| {
                f64::from(a.x) + (y - f64::from(a.y)) * f64::from(b.x - a.x) / f64::from(b.y - a.y)
            };
            crossings.push((
                x_at(middle),
                x_at(top),
                x_at(bottom),
                if b.y > a.y { 1_i64 } else { -1_i64 },
                index,
            ));
        }
        crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut winding = 0_i64;
        let mut left = (0.0, 0.0, 0);
        for (_, at_top, at_bottom, direction, index) in crossings {
            if winding == 0 {
                left = (at_top, at_bottom, index);
            }
            winding += direction;
            if winding != 0 {
                continue;
            }
            let points = [
                [left.0, top],
                [at_top, top],
                [at_bottom, bottom],
                [left.1, bottom],
            ];
            // A vertex elsewhere on the wheel splits the sweep but does not change
            // this region. Keep one trapezoid while both boundary edges are unchanged;
            // otherwise dense wheels amplify every unrelated height into more triangles.
            let key = (left.2, index);
            if let Some(&previous) = last_span.get(&key)
                && spans[previous][2][1] == top
            {
                spans[previous][2] = points[2];
                spans[previous][3] = points[3];
            } else {
                last_span.insert(key, spans.len());
                spans.push(points);
            }
        }
    }
    for points in spans {
        let points = points.map(|point| point.map(|value| value as f32));
        for [a, b, c] in [
            [points[0], points[1], points[2]],
            [points[0], points[2], points[3]],
        ] {
            let area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
            if area.abs() > 1e-6 {
                out.push(GpuTriangleInstance { a, b, c, color });
            }
        }
    }
}

fn xy_node(
    bounds: LayoutRect,
    shape: GpuNodeShape,
    fill: [f32; 4],
    stroke: [f32; 4],
    stroke_width: f32,
) -> GpuNodeInstance {
    GpuNodeInstance {
        center: [
            bounds.x + bounds.width / 2.0,
            bounds.y + bounds.height / 2.0,
        ],
        half_extent: [bounds.width / 2.0, bounds.height / 2.0],
        fill,
        stroke,
        stroke_width,
        shape: shape as u32,
        node_index: u32::MAX,
    }
}

fn xy_segment(
    from: [f32; 2],
    to: [f32; 2],
    color: [f32; 4],
    width: f32,
    dash: [f32; 2],
) -> GpuEdgeSegment {
    GpuEdgeSegment {
        from,
        to,
        edge_index: NO_EDGE_INDEX,
        color,
        dash_phase: 0.0,
        dash,
        width,
    }
}

fn push_xy_area_strip(
    triangles: &mut Vec<GpuTriangleInstance>,
    first: [f32; 2],
    last: [f32; 2],
    baseline: f32,
    horizontal: bool,
    color: [f32; 4],
) {
    let value_axis = usize::from(!horizontal);
    let mut first_base = first;
    let mut last_base = last;
    first_base[value_axis] = baseline;
    last_base[value_axis] = baseline;
    let first_delta = first[value_axis] - baseline;
    let last_delta = last[value_axis] - baseline;
    let mut triangle = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| {
        let twice_area = (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]);
        if twice_area.is_finite() && twice_area.abs() > f32::EPSILON {
            triangles.push(GpuTriangleInstance { a, b, c, color });
        }
    };
    if (first_delta < 0.0 && last_delta > 0.0) || (first_delta > 0.0 && last_delta < 0.0) {
        // A strip crossing zero is a bow-tie, not a convex quad. Split at its
        // baseline intersection or the two triangles overlap and overstate its area.
        let t = first_delta / (first_delta - last_delta);
        let mut crossing = [
            first[0] + t * (last[0] - first[0]),
            first[1] + t * (last[1] - first[1]),
        ];
        crossing[value_axis] = baseline;
        triangle(first_base, first, crossing);
        triangle(crossing, last, last_base);
    } else {
        triangle(first_base, first, last);
        triangle(first_base, last, last_base);
    }
}

fn scene_marker_instances(group: &RenderGroup) -> Vec<GpuArrowheadInstance> {
    let mut markers = Vec::new();
    collect_scene_markers(group, &mut markers);
    markers
}

/// Emit one ER cardinality glyph as world-space line segments.
///
/// Local space is the marker rotated so +x runs along the path direction with the origin on the
/// endpoint, which is exactly what [`fm_layout::MarkerKind::er_glyph`] describes — so this is a
/// rotate-and-translate of that description and carries no geometry of its own to drift.
fn push_er_glyph_segments(
    glyph: &fm_layout::ErMarkerGlyph,
    position: [f32; 2],
    angle: f32,
    color: [f32; 4],
    edge_index: u32,
    out: &mut Vec<GpuEdgeSegment>,
) {
    let (sin, cos) = angle.sin_cos();
    let to_world = |x: f32, y: f32| {
        [
            x.mul_add(cos, -(y * sin)) + position[0],
            x.mul_add(sin, y * cos) + position[1],
        ]
    };
    let mut segment = |from: [f32; 2], to: [f32; 2]| {
        out.push(GpuEdgeSegment {
            from,
            to,
            edge_index,
            color,
            dash_phase: 0.0,
            dash: [0.0, 0.0],
            width: 1.0,
        });
    };

    if glyph.foot {
        // 12 samples per half is enough that a 36px lens has no visible facet, and it keeps the
        // segment count per marker in the tens rather than the hundreds.
        let points = fm_layout::ErMarkerGlyph::foot_polyline(12);
        for index in 0..points.len() {
            let (fx, fy) = points[index];
            let (tx, ty) = points[(index + 1) % points.len()];
            segment(to_world(fx, fy), to_world(tx, ty));
        }
    }
    for &bar_x in &glyph.bars {
        let half = fm_layout::ErMarkerGlyph::BAR_HALF_HEIGHT;
        segment(to_world(bar_x, -half), to_world(bar_x, half));
    }
    if let Some(bubble_x) = glyph.bubble {
        const BUBBLE_SAMPLES: usize = 16;
        let radius = fm_layout::ErMarkerGlyph::BUBBLE_RADIUS;
        for step in 0..BUBBLE_SAMPLES {
            #[allow(clippy::cast_precision_loss)]
            let a0 = std::f32::consts::TAU * step as f32 / BUBBLE_SAMPLES as f32;
            #[allow(clippy::cast_precision_loss)]
            let a1 = std::f32::consts::TAU * (step + 1) as f32 / BUBBLE_SAMPLES as f32;
            segment(
                to_world(radius.mul_add(a0.cos(), bubble_x), radius * a0.sin()),
                to_world(radius.mul_add(a1.cos(), bubble_x), radius * a1.sin()),
            );
        }
    }
}

fn finite_point(point: &LayoutPoint) -> bool {
    point.x.is_finite() && point.y.is_finite()
}

fn collect_scene_markers(group: &RenderGroup, markers: &mut Vec<GpuArrowheadInstance>) {
    for item in &group.children {
        match item {
            RenderItem::Group(child) => collect_scene_markers(child, markers),
            RenderItem::Path(path) => {
                let first_marker = markers.len();
                let color = path
                    .stroke
                    .as_ref()
                    .and_then(|stroke| parse_paint_rgba(&stroke.color))
                    .unwrap_or(DEFAULT_EDGE_STROKE_RGBA);
                // ER outlines keep their own segment pass. Their zero bubbles contribute only
                // background fills here, never an ordinary arrow or a second ring outline.
                if path.marker_start != MarkerKind::None
                    && let Some((position, angle)) = path_marker_start(&path.commands)
                {
                    let angle = if path.marker_start == MarkerKind::TriangleOpenStart {
                        angle + core::f32::consts::PI
                    } else {
                        crate::renderer::start_marker_angle(path.marker_start, f64::from(angle))
                            as f32
                    };
                    markers.extend(scene_marker_instance(
                        path.marker_start,
                        position,
                        angle,
                        color,
                    ));
                }
                if path.marker_end != MarkerKind::None
                    && let Some((position, angle)) = path_marker_end(&path.commands)
                {
                    let angle = if path.marker_end == MarkerKind::TriangleOpenStart {
                        angle + core::f32::consts::PI
                    } else {
                        angle
                    };
                    markers.extend(scene_marker_instance(
                        path.marker_end,
                        position,
                        angle,
                        color,
                    ));
                }
                if let fm_layout::RenderSource::Edge(index) = path.source {
                    for marker in &mut markers[first_marker..] {
                        marker.edge_index = u32::try_from(index).unwrap_or(NO_EDGE_INDEX);
                    }
                }
            }
            RenderItem::Text(_) => {}
        }
    }
}

fn scene_marker_instance(
    marker: MarkerKind,
    position: [f32; 2],
    angle: f32,
    color: [f32; 4],
) -> Option<GpuArrowheadInstance> {
    if marker == MarkerKind::None {
        return None;
    }
    if let Some(glyph) = marker.er_glyph() {
        let bubble_x = glyph.bubble?;
        let (sin, cos) = angle.sin_cos();
        return Some(GpuArrowheadInstance {
            position: [
                bubble_x.mul_add(cos, position[0]),
                bubble_x.mul_add(sin, position[1]),
            ],
            angle,
            size: fm_layout::ErMarkerGlyph::BUBBLE_RADIUS,
            edge_index: NO_EDGE_INDEX,
            kind: GpuMarkerKind::ErBubble as u32,
            color,
            fill: DEFAULT_NODE_FILL_RGBA,
        });
    }
    let fill = match marker {
        MarkerKind::DiamondOpen | MarkerKind::TriangleOpen | MarkerKind::TriangleOpenStart => {
            DEFAULT_NODE_FILL_RGBA
        }
        _ => color,
    };
    Some(GpuArrowheadInstance {
        position,
        angle,
        size: 10.0,
        edge_index: NO_EDGE_INDEX,
        kind: GpuMarkerKind::from(marker) as u32,
        color,
        fill,
    })
}

fn path_marker_start(commands: &[PathCmd]) -> Option<([f32; 2], f32)> {
    let endpoint = fm_layout::edge_paths::path_endpoints(commands)?.start;
    Some((
        [endpoint.point.x, endpoint.point.y],
        endpoint.tangent.y.atan2(endpoint.tangent.x),
    ))
}

fn path_marker_end(commands: &[PathCmd]) -> Option<([f32; 2], f32)> {
    let endpoint = fm_layout::edge_paths::path_endpoints(commands)?.end;
    Some((
        [endpoint.point.x, endpoint.point.y],
        endpoint.tangent.y.atan2(endpoint.tangent.x),
    ))
}

/// WGSL for the instanced SDF node pass (bd-2u0.2 component 4).
///
/// One draw call covers every SDF node: the vertex stage expands a unit quad to each instance's
/// half-extent, and the fragment stage evaluates a signed distance field for that instance's shape.
/// SDF rather than tessellated geometry is what keeps edges crisp at any zoom — the distance is
/// recomputed per pixel, so a diagram zoomed 50x has the same edge quality as one at 1x, which is
/// the stated benefit over Canvas2D.
///
/// The `shape` discriminators are [`GpuNodeShape`] values and MUST stay in step with that enum;
/// `wgsl_shape_constants_match_the_rust_enum` pins them.
///
/// Antialiasing uses screen-space derivatives of the distance itself, so the transition band is one
/// pixel wide at every zoom level instead of a fixed world-space fudge that blurs when magnified.
pub const NODE_SDF_WGSL: &str = r#"
struct Camera {
    // Maps layout coordinates to clip space: xy scale, zw translate.
    transform: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: Camera;

struct NodeInstance {
    @location(0) center: vec2<f32>,
    @location(1) half_extent: vec2<f32>,
    @location(2) fill: vec4<f32>,
    @location(3) stroke: vec4<f32>,
    @location(4) shape: u32,
    @location(5) node_index: u32,
    @location(6) stroke_width: f32,
};

struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) half_extent: vec2<f32>,
    @location(2) fill: vec4<f32>,
    @location(3) stroke: vec4<f32>,
    @location(4) @interpolate(flat) shape: u32,
    @location(5) @interpolate(flat) stroke_width: f32,
};

// A unit quad, expanded per instance. Two triangles, corners in [-1, 1].
var<private> QUAD: array<vec2<f32>, 6> = array<vec2<f32>, 6>(
    vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0, -1.0), vec2<f32>( 1.0,  1.0),
    vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0,  1.0), vec2<f32>(-1.0,  1.0),
);

// One pixel of slack so the stroke and the antialiased edge are not clipped by the quad itself.
const EDGE_PAD: f32 = 2.0;

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, instance: NodeInstance) -> VertexOut {
    let corner = QUAD[vertex_index];
    let padded = instance.half_extent + vec2<f32>(EDGE_PAD, EDGE_PAD);
    let world = instance.center + corner * padded;

    var out: VertexOut;
    out.clip_position = vec4<f32>(world * camera.transform.xy + camera.transform.zw, 0.0, 1.0);
    out.local = corner * padded;
    out.half_extent = instance.half_extent;
    out.fill = instance.fill;
    out.stroke = instance.stroke;
    out.stroke_width = instance.stroke_width;
    out.shape = instance.shape;
    return out;
}

fn sd_rect(p: vec2<f32>, b: vec2<f32>) -> f32 {
    let d = abs(p) - b;
    return length(max(d, vec2<f32>(0.0, 0.0))) + min(max(d.x, d.y), 0.0);
}

fn sd_rounded_rect(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    return sd_rect(p, b - vec2<f32>(r, r)) - r;
}

// Ellipse inscribed in the box. Exact ellipse SDFs are iterative; this gradient-normalised
// approximation is stable and is what the shape needs for an antialiased edge.
fn sd_ellipse(p: vec2<f32>, b: vec2<f32>) -> f32 {
    let k1 = length(p / b);
    let k2 = length(p / (b * b));
    if (k2 == 0.0) {
        return -min(b.x, b.y);
    }
    return k1 * (k1 - 1.0) / k2;
}

fn sd_diamond(p: vec2<f32>, b: vec2<f32>) -> f32 {
    let q = abs(p);
    // Distance to the line x/bx + y/by = 1, normalised by the gradient magnitude.
    return (q.x / b.x + q.y / b.y - 1.0) / length(vec2<f32>(1.0 / b.x, 1.0 / b.y));
}

// A cylinder reads as a rectangle capped by ellipses; the union is the min of the two fields.
fn sd_cylinder(p: vec2<f32>, b: vec2<f32>) -> f32 {
    let cap = min(b.y * 0.35, b.x);
    let body = sd_rect(p, vec2<f32>(b.x, b.y - cap));
    let top = sd_ellipse(p - vec2<f32>(0.0, b.y - cap), vec2<f32>(b.x, cap));
    let bottom = sd_ellipse(p + vec2<f32>(0.0, b.y - cap), vec2<f32>(b.x, cap));
    return min(body, min(top, bottom));
}

// Regular hexagon in the box: the generic stand-in for every many-sided shape.
fn sd_polygon(p: vec2<f32>, b: vec2<f32>) -> f32 {
    let q = abs(p);
    let inset = b.x * 0.25;
    let horizontal = q.x - (b.x - inset);
    let slanted = (q.x - b.x + inset) * 0.5 + q.y * (b.x / max(b.y, 0.0001)) * 0.5 - inset * 0.5;
    return max(max(horizontal, q.y - b.y), slanted);
}

fn shape_distance(shape: u32, p: vec2<f32>, b: vec2<f32>) -> f32 {
    switch shape {
        case 0u: { return sd_rect(p, b); }
        case 1u: { return sd_rounded_rect(p, b, min(6.0, min(b.x, b.y) * 0.5)); }
        case 2u: { return sd_ellipse(p, b); }
        case 3u: { return sd_diamond(p, b); }
        case 4u: { return sd_cylinder(p, b); }
        case 5u: { return sd_polygon(p, b); }
        case 6u: { return sd_rounded_rect(p, b, min(b.x, b.y)); }
        default: { return sd_rect(p, b); }
    }
}


@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let dist = shape_distance(in.shape, in.local, in.half_extent);

    // Screen-space width of one pixel in DISTANCE units. Using the derivative of the field keeps
    // the antialias band exactly one pixel at any zoom, which fixed world-space smoothing cannot.
    let aa = max(fwidth(dist), 0.0001);

    let fill_alpha = 1.0 - smoothstep(-aa, aa, dist);
    // Per-instance rather than the former global constant: a declared `stroke-width` now reaches
    // the shader (bd-lvj3). The default the plan substitutes is the same 1.5 this used to hard-code,
    // so an undeclared node is byte-identical to before.
    let half_stroke = in.stroke_width * 0.5;
    let stroke_alpha = 1.0 - smoothstep(half_stroke - aa, half_stroke + aa, abs(dist));

    // Stroke composited over fill, both premultiplied by their own coverage.
    var color = in.fill;
    color.a = color.a * fill_alpha;
    let s = in.stroke.a * stroke_alpha;
    let out_a = s + color.a * (1.0 - s);
    if (out_a <= 0.0) {
        discard;
    }
    let out_rgb = (in.stroke.rgb * s + color.rgb * color.a * (1.0 - s)) / out_a;
    return vec4<f32>(out_rgb, out_a);
}
"#;

/// Pie sectors retain their true angular extent and circular outline at every zoom level.
pub const PIE_WEDGE_WGSL: &str = r#"
struct Camera {
    transform: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: Camera;

struct PieWedge {
    @location(0) center: vec2<f32>,
    @location(1) radius: f32,
    @location(2) start_angle: f32,
    @location(3) sweep_angle: f32,
    @location(4) fill: vec4<f32>,
    @location(5) stroke: vec4<f32>,
    @location(6) stroke_width: f32,
    @location(7) slice_index: u32,
};

struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) @interpolate(flat) radius: f32,
    @location(2) @interpolate(flat) start_angle: f32,
    @location(3) @interpolate(flat) sweep_angle: f32,
    @location(4) fill: vec4<f32>,
    @location(5) stroke: vec4<f32>,
    @location(6) @interpolate(flat) stroke_width: f32,
};

var<private> QUAD: array<vec2<f32>, 6> = array<vec2<f32>, 6>(
    vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, -1.0), vec2<f32>(1.0, 1.0),
    vec2<f32>(-1.0, -1.0), vec2<f32>(1.0, 1.0), vec2<f32>(-1.0, 1.0),
);

const TAU: f32 = 6.283185307179586;

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, wedge: PieWedge) -> VertexOut {
    let corner = QUAD[vertex_index];
    let padded_radius = wedge.radius + max(wedge.stroke_width * 0.5, 0.0) + 2.0;
    let local = corner * padded_radius;
    let world = wedge.center + local;
    var out: VertexOut;
    out.clip_position = vec4<f32>(world * camera.transform.xy + camera.transform.zw, 0.0, 1.0);
    out.local = local;
    out.radius = wedge.radius;
    out.start_angle = wedge.start_angle;
    out.sweep_angle = wedge.sweep_angle;
    out.fill = wedge.fill;
    out.stroke = wedge.stroke;
    out.stroke_width = wedge.stroke_width;
    return out;
}

fn radial_distance(point: vec2<f32>, direction: vec2<f32>, radius: f32) -> f32 {
    return length(point - direction * clamp(dot(point, direction), 0.0, radius));
}

// Signed distance to the sector boundary: its circular arc and two finite radial sides.
// The angular membership test also handles sectors larger than a semicircle and wraparound.
fn sector_distance(point: vec2<f32>, radius: f32, start: f32, sweep: f32) -> f32 {
    let circle_distance = length(point) - radius;
    if (sweep >= TAU) {
        return circle_distance;
    }
    let direction_start = vec2<f32>(cos(start), sin(start));
    let direction_end = vec2<f32>(cos(start + sweep), sin(start + sweep));
    let safe_point = select(point, vec2<f32>(0.000001, 0.0), dot(point, point) < 0.000000000001);
    let angle = atan2(safe_point.y, safe_point.x) - start;
    let relative_angle = angle - TAU * floor(angle / TAU);
    let inside_angle = relative_angle <= sweep;
    let sides = min(radial_distance(point, direction_start, radius), radial_distance(point, direction_end, radius));
    let arc = select(1e20, abs(circle_distance), inside_angle);
    let distance = min(sides, arc);
    return select(distance, -distance, inside_angle && circle_distance <= 0.0);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let distance = sector_distance(in.local, max(in.radius, 0.0), in.start_angle, clamp(in.sweep_angle, 0.0, TAU));
    let aa = max(fwidth(distance), 0.0001);
    if (in.radius <= 0.0 || in.sweep_angle <= 0.0) {
        discard;
    }
    let fill_alpha = in.fill.a * (1.0 - smoothstep(-aa, aa, distance));
    let half_stroke = max(in.stroke_width * 0.5, 0.0);
    let stroke_coverage = 1.0 - smoothstep(half_stroke - aa, half_stroke + aa, abs(distance));
    let stroke_alpha = select(0.0, in.stroke.a * stroke_coverage, in.stroke_width > 0.0);
    let alpha = stroke_alpha + fill_alpha * (1.0 - stroke_alpha);
    if (alpha <= 0.0) {
        discard;
    }
    let color = (in.stroke.rgb * stroke_alpha + in.fill.rgb * fill_alpha * (1.0 - stroke_alpha)) / alpha;
    return vec4<f32>(color, alpha);
}
"#;

/// Filled quantitative area triangles. The barycentric vertex array expands one
/// instance without any per-vertex upload or a shape-specific approximation.
pub const TRIANGLE_WGSL: &str = r#"
struct Camera {
    transform: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: Camera;

struct TriangleInstance {
    @location(0) a: vec2<f32>,
    @location(1) b: vec2<f32>,
    @location(2) c: vec2<f32>,
    @location(3) color: vec4<f32>,
};

struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) color: vec4<f32>,
};

var<private> BARYCENTRIC: array<vec2<f32>, 3> = array<vec2<f32>, 3>(
    vec2<f32>(0.0, 0.0), vec2<f32>(1.0, 0.0), vec2<f32>(0.0, 1.0),
);

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, triangle: TriangleInstance) -> VertexOut {
    let weights = BARYCENTRIC[vertex_index];
    let world = triangle.a + weights.x * (triangle.b - triangle.a) + weights.y * (triangle.c - triangle.a);
    var out: VertexOut;
    out.clip_position = vec4<f32>(world * camera.transform.xy + camera.transform.zw, 0.0, 1.0);
    out.color = triangle.color;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    return in.color;
}
"#;

/// WGSL for the glyph-atlas text pass (bd-2u0.2 component 3).
///
/// Textured quads sampling the alpha of a rasterised atlas. The atlas is drawn browser-side into a
/// single texture; this pass only places and tints it, which is what keeps thousands of labels to
/// one draw call.
///
/// The sampled value is used as COVERAGE, not colour: glyphs are tinted by the per-quad colour so
/// one greyscale atlas serves every label colour in the diagram. Rasterising a coloured atlas
/// instead would need one atlas per distinct label colour.
pub const TEXT_ATLAS_WGSL: &str = r#"
struct Camera {
    transform: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: Camera;
@group(0) @binding(1) var atlas_texture: texture_2d<f32>;
@group(0) @binding(2) var atlas_sampler: sampler;

struct TextQuad {
    @location(0) center: vec2<f32>,
    @location(1) half_extent: vec2<f32>,
    @location(2) uv_min: vec2<f32>,
    @location(3) uv_max: vec2<f32>,
    @location(4) color: vec4<f32>,
    @location(5) run_index: u32,
};

struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

var<private> QUAD: array<vec2<f32>, 6> = array<vec2<f32>, 6>(
    vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0, -1.0), vec2<f32>( 1.0,  1.0),
    vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0,  1.0), vec2<f32>(-1.0,  1.0),
);

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, quad: TextQuad) -> VertexOut {
    let corner = QUAD[vertex_index];
    let world = quad.center + corner * quad.half_extent;

    // Corner in [-1,1] maps to the cell's UV rect. Y is flipped because texture space runs downward
    // while the quad's local Y runs upward.
    let t = (corner + vec2<f32>(1.0, 1.0)) * 0.5;
    let uv = vec2<f32>(
        mix(quad.uv_min.x, quad.uv_max.x, t.x),
        mix(quad.uv_max.y, quad.uv_min.y, t.y),
    );

    var out: VertexOut;
    out.clip_position = vec4<f32>(world * camera.transform.xy + camera.transform.zw, 0.0, 1.0);
    out.uv = uv;
    out.color = quad.color;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    // Coverage, not colour: the atlas is greyscale so one texture serves every label tint.
    let coverage = textureSample(atlas_texture, atlas_sampler, in.uv).r;
    if (coverage <= 0.0) {
        discard;
    }
    return vec4<f32>(in.color.rgb, in.color.a * coverage);
}
"#;

/// WGSL for the instanced edge pass (bd-2u0.2 component 2).
///
/// Each segment is expanded to a screen-aligned quad in the vertex stage: a line of finite width is
/// a rectangle, so no geometry shader and no CPU-side triangulation is needed. One instanced draw
/// covers every segment of every edge.
///
/// Dashes are evaluated from ARC LENGTH along the segment rather than from a texture, which keeps a
/// dotted edge dotted at any zoom and needs no per-pattern resources. `dash = [0, 0]` means solid,
/// and that is the common case, so the branch is cheap and predictable.
pub const EDGE_WGSL: &str = r#"
struct Camera {
    transform: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: Camera;

struct EdgeSegment {
    @location(0) from_point: vec2<f32>,
    @location(1) to_point: vec2<f32>,
    @location(2) edge_index: u32,
    @location(3) color: vec4<f32>,
    @location(4) dash: vec2<f32>,
    @location(5) width: f32,
    @location(6) dash_phase: f32,
};

struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) color: vec4<f32>,
    @location(1) @interpolate(flat) dash: vec2<f32>,
    // Distance travelled along the segment, in layout units, for dash evaluation.
    @location(2) arc_length: f32,
    // Where this segment starts along the whole edge, so the pattern continues across joins.
    @location(4) @interpolate(flat) dash_phase: f32,
    // Signed distance across the ribbon, in half-width units, for the antialiased edge.
    @location(3) across: f32,
};

// Two triangles over the segment's ribbon: (start left, start right, end right), (…, end left).
var<private> RIBBON: array<vec2<f32>, 6> = array<vec2<f32>, 6>(
    vec2<f32>(0.0, -1.0), vec2<f32>(0.0,  1.0), vec2<f32>(1.0,  1.0),
    vec2<f32>(0.0, -1.0), vec2<f32>(1.0,  1.0), vec2<f32>(1.0, -1.0),
);

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, seg: EdgeSegment) -> VertexOut {
    let corner = RIBBON[vertex_index];
    let delta = seg.to_point - seg.from_point;
    let length_units = max(length(delta), 0.0001);
    let direction = delta / length_units;
    let normal = vec2<f32>(-direction.y, direction.x);

    let half_width = max(seg.width, 0.0001) * 0.5;
    let world = seg.from_point
        + direction * (corner.x * length_units)
        + normal * (corner.y * half_width);

    var out: VertexOut;
    out.clip_position = vec4<f32>(world * camera.transform.xy + camera.transform.zw, 0.0, 1.0);
    out.color = seg.color;
    out.dash = seg.dash;
    out.arc_length = corner.x * length_units;
    out.dash_phase = seg.dash_phase;
    out.across = corner.y;
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let period = in.dash.x + in.dash.y;
    if (period > 0.0) {
        // Position within one on/off cycle. Discarding in the gap is what makes a dotted edge read
        // as dotted rather than as a lighter solid line.
        // Offset by where this segment began along the edge (bd-f7ctn), so a bend does not
        // restart the pattern.
        let along = in.arc_length + in.dash_phase;
        let phase = along - period * floor(along / period);
        if (phase >= in.dash.x) {
            discard;
        }
    }

    // One-pixel antialiased edge across the ribbon, from the derivative of the across coordinate.
    let aa = max(fwidth(in.across), 0.0001);
    let coverage = 1.0 - smoothstep(1.0 - aa, 1.0, abs(in.across));
    if (coverage <= 0.0) {
        discard;
    }
    return vec4<f32>(in.color.rgb, in.color.a * coverage);
}
"#;

/// WGSL for the instanced path-marker pass.
///
/// A marker is a small SDF-like quad rather than a hard-coded triangle: the render scene contains
/// circles, crosses, filled/hollow diamonds and hollow inheritance triangles in addition to
/// ordinary arrowheads.  It still draws after its path, before node boxes.
pub const ARROWHEAD_WGSL: &str = r#"
struct Camera {
    transform: vec4<f32>,
};

@group(0) @binding(0) var<uniform> camera: Camera;

struct Arrowhead {
    @location(0) position: vec2<f32>,
    @location(1) angle: f32,
    @location(2) size: f32,
    @location(3) edge_index: u32,
    @location(4) kind: u32,
    @location(5) color: vec4<f32>,
    @location(6) fill: vec4<f32>,
};

struct VertexOut {
    @builtin(position) clip_position: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) @interpolate(flat) kind: u32,
    @location(2) color: vec4<f32>,
    @location(3) fill: vec4<f32>,
};

// Arrow tips, circles, crosses and UML forms use the path endpoint as their local origin.
// ER bubble fills are translated to their ring centers before submission.
var<private> QUAD: array<vec2<f32>, 6> = array<vec2<f32>, 6>(
    vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0, -1.0), vec2<f32>( 1.0,  1.0),
    vec2<f32>(-1.0, -1.0), vec2<f32>( 1.0,  1.0), vec2<f32>(-1.0,  1.0),
);

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32, head: Arrowhead) -> VertexOut {
    // Leave room for the outline and its antialias band at the back of an arrow.
    let local = QUAD[vertex_index] * 1.35 * head.size;
    let c = cos(head.angle);
    let s = sin(head.angle);
    let rotated = vec2<f32>(local.x * c - local.y * s, local.x * s + local.y * c);
    let world = head.position + rotated;

    var out: VertexOut;
    out.clip_position = vec4<f32>(world * camera.transform.xy + camera.transform.zw, 0.0, 1.0);
    out.local = QUAD[vertex_index] * 1.35;
    out.kind = head.kind;
    out.color = head.color;
    out.fill = head.fill;
    return out;
}

fn marker_segment_distance(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let delta = b - a;
    return length(p - a - delta * clamp(dot(p - a, delta) / dot(delta, delta), 0.0, 1.0));
}

fn marker_cross(a: vec2<f32>, b: vec2<f32>) -> f32 {
    return a.x * b.y - a.y * b.x;
}

fn marker_triangle_distance(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>, c: vec2<f32>) -> f32 {
    let distance = min(marker_segment_distance(p, a, b),
        min(marker_segment_distance(p, b, c), marker_segment_distance(p, c, a)));
    let sides = vec3<f32>(marker_cross(b - a, p - a), marker_cross(c - b, p - b), marker_cross(a - c, p - c));
    let inside = all(sides >= vec3<f32>(0.0)) || all(sides <= vec3<f32>(0.0));
    return select(distance, -distance, inside);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let p = in.local;
    let tip = vec2<f32>(0.0, 0.0);
    let top = vec2<f32>(-1.0, -0.5);
    let bottom = vec2<f32>(-1.0, 0.5);
    let back = vec2<f32>(-1.0, 0.0);
    let triangle = marker_triangle_distance(p, tip, top, bottom);
    // All distances are in units of marker size. Derivatives keep the outline smooth at any zoom.
    let aa = max(length(fwidth(p)), 0.0001);
    var distance = triangle;
    switch in.kind {
        case 1u: { distance = length(p) - 0.4; }
        case 2u: {
            distance = min(
                marker_segment_distance(p, vec2<f32>(-0.4, -0.4), vec2<f32>(0.4, 0.4)),
                marker_segment_distance(p, vec2<f32>(-0.4, 0.4), vec2<f32>(0.4, -0.4))) - 0.1;
        }
        case 3u: { distance = (abs(p.x + 0.5) + abs(p.y) - 0.5) * 0.70710678; }
        case 4u: { distance = abs((abs(p.x + 0.5) + abs(p.y) - 0.5) * 0.70710678) - 0.05; }
        case 5u: { distance = abs(triangle) - 0.05; }
        case 6u: { distance = min(marker_segment_distance(p, top, tip), marker_segment_distance(p, bottom, tip)) - 0.06; }
        case 7u: { distance = marker_triangle_distance(p, tip, top, back); }
        case 8u: { distance = marker_triangle_distance(p, tip, back, bottom); }
        case 9u: { distance = marker_segment_distance(p, top, tip) - 0.06; }
        case 10u: { distance = marker_segment_distance(p, bottom, tip) - 0.06; }
        case 11u: { distance = abs(length(p - vec2<f32>(0.6, 0.0)) - 0.6) - 0.06; }
        case 12u: { distance = abs(length(p + vec2<f32>(0.6, 0.0)) - 0.6) - 0.06; }
        case 13u: { distance = length(p) - 1.0; }
        default: {}
    }
    let coverage = 1.0 - smoothstep(-aa, aa, distance);
    var color = in.color;
    if in.kind == 1u {
        // The terminator is round with a visible outline, including on a white canvas.
        let inner = 1.0 - smoothstep(-0.1 - aa, -0.1 + aa, distance);
        color = mix(in.color, in.fill, inner);
    }
    if in.kind == 13u {
        // The ER segment pass supplies the ring. Paint only its interior here, after the shaft.
        color = in.fill;
    }
    color.a = color.a * coverage;
    if color.a <= 0.0 { discard; }
    return color;
}
"#;

/// Distance between the actually emitted connector stroke and rounded label plate. Tests use
/// this after rendering, independently of the label placer's candidate/obstacle calculations.
#[cfg(test)]
pub(crate) fn rendered_label_gap(
    commands: &[PathCmd],
    plate: LayoutRect,
    radius: f32,
    stroke: f32,
) -> f32 {
    let radius = radius.min(plate.width / 2.0).min(plate.height / 2.0);
    let (left, right) = (plate.x + radius, plate.x + plate.width - radius);
    let (top, bottom) = (plate.y + radius, plate.y + plate.height - radius);
    let mut distance = f32::INFINITY;
    let mut current = None;
    for command in commands {
        flatten_connector_command(*command, &mut current, &mut |a, b| {
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let mut low = 0.0_f32;
            let mut high = 1.0_f32;
            for (origin, delta, min, max) in [(a.x, dx, left, right), (a.y, dy, top, bottom)] {
                if delta.abs() < f32::EPSILON {
                    if origin < min || origin > max {
                        high = -1.0;
                        break;
                    }
                } else {
                    let (first, last) = ((min - origin) / delta, (max - origin) / delta);
                    low = low.max(first.min(last));
                    high = high.min(first.max(last));
                }
            }
            if low <= high {
                distance = 0.0;
                return;
            }
            for point in [a, b] {
                distance = distance.min(
                    (point.x - point.x.clamp(left, right))
                        .hypot(point.y - point.y.clamp(top, bottom)),
                );
            }
            let length_squared = dx * dx + dy * dy;
            if length_squared > f32::EPSILON {
                for (x, y) in [(left, top), (right, top), (left, bottom), (right, bottom)] {
                    let t = (((x - a.x) * dx + (y - a.y) * dy) / length_squared).clamp(0.0, 1.0);
                    distance = distance.min((x - a.x - t * dx).hypot(y - a.y - t * dy));
                }
            }
        });
    }
    (distance - radius - stroke / 2.0).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::{GpuNodeShape, GpuRenderPlan, GpuTextSource};

    fn text_for_run(plan: &GpuRenderPlan, run: &super::GpuTextRun) -> String {
        plan.text_quads[run.first_quad as usize..][..run.quad_count as usize]
            .iter()
            .map(|quad| {
                plan.glyph_atlas
                    .cells
                    .iter()
                    .find(|cell| cell.uv_min == quad.uv_min && cell.uv_max == quad.uv_max)
                    .expect("every planned text quad has a matching atlas cell")
                    .glyph
            })
            .collect()
    }

    #[test]
    fn radar_fills_cover_concave_and_crossing_paths_without_overdraw() {
        use fm_layout::LayoutPoint;
        for (points, expected_area) in [
            (
                vec![(0.0, 0.0), (4.0, 0.0), (4.0, 4.0), (2.0, 1.0), (0.0, 4.0)],
                10.0,
            ),
            (vec![(0.0, 0.0), (4.0, 4.0), (0.0, 4.0), (4.0, 0.0)], 8.0),
        ] {
            let edges: Vec<_> = (0..points.len())
                .map(|index| {
                    let a = points[index];
                    let b = points[(index + 1) % points.len()];
                    (
                        LayoutPoint { x: a.0, y: a.1 },
                        LayoutPoint { x: b.0, y: b.1 },
                    )
                })
                .collect();
            let mut triangles = Vec::new();
            super::tessellate_nonzero_fill(&edges, [1.0, 0.0, 0.0, 0.5], &mut triangles);
            let area: f32 = triangles
                .iter()
                .map(|triangle| {
                    let (a, b, c) = (triangle.a, triangle.b, triangle.c);
                    ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() * 0.5
                })
                .sum();
            assert!(
                (area - expected_area).abs() < 0.001,
                "{area} != {expected_area}"
            );
        }
    }

    #[test]
    fn radar_fills_do_not_split_unchanged_regions_at_unrelated_vertices() {
        use fm_layout::LayoutPoint;
        let mut edges = Vec::new();
        for points in [
            vec![(0.0, 0.0), (4.0, 0.0), (4.0, 100.0), (0.0, 100.0)],
            vec![(10.0, 25.0), (12.0, 50.0), (10.0, 75.0)],
        ] {
            for index in 0..points.len() {
                let a = points[index];
                let b = points[(index + 1) % points.len()];
                edges.push((
                    LayoutPoint { x: a.0, y: a.1 },
                    LayoutPoint { x: b.0, y: b.1 },
                ));
            }
        }
        let mut triangles = Vec::new();
        super::tessellate_nonzero_fill(&edges, [1.0, 0.0, 0.0, 0.5], &mut triangles);
        assert_eq!(
            triangles.len(),
            4,
            "the rectangle must remain two triangles"
        );
        let area: f32 = triangles
            .iter()
            .map(|triangle| {
                let (a, b, c) = (triangle.a, triangle.b, triangle.c);
                ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() * 0.5
            })
            .sum();
        assert_eq!(
            area, 450.0,
            "merging must preserve the complete filled area"
        );
    }

    #[test]
    fn gpu_polygon_nodes_match_canvas_outlines_and_preserve_paint_and_dash() {
        use crate::{DrawOperation, MockCanvas2dContext};

        for alias in [
            "hex",
            "odd",
            "trap-b",
            "trap-t",
            "lean-r",
            "lean-l",
            "tri",
            "flip-tri",
            "sl-rect",
            "pentagon",
            "star",
            "notch-rect",
            "notch-pent",
            "bolt",
            "bang",
            "hourglass",
            "block-right",
            "block-left",
            "block-up",
            "block-down",
            "block-x",
            "block-y",
        ] {
            for dashed in [false, true] {
                let declaration = if let Some(direction) = alias.strip_prefix("block-") {
                    format!("block-beta\nA<[\"Distinct silhouette\"]>({direction})")
                } else {
                    format!("flowchart LR\nA@{{ shape: {alias}, label: \"Distinct silhouette\" }}")
                };
                let source = format!(
                    "{declaration}\n\
                     style A fill:#204060,stroke:#c02040,stroke-width:3,opacity:0.5{}\n",
                    if dashed { ",stroke-dasharray:6 4" } else { "" },
                );
                let ir = fm_parser::parse(&source).ir;
                assert_eq!(ir.nodes.len(), 1, "{alias}");
                let layout = fm_layout::layout_diagram(&ir);
                let bounds = layout.nodes[0].bounds;
                let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.5);
                assert!(
                    plan.node_instances.is_empty(),
                    "{alias} retained an SDF substitute"
                );
                assert!(
                    !plan.node_fill_triangles.is_empty(),
                    "{alias} lost its fill"
                );
                assert!(!plan.text_quads.is_empty(), "{alias} lost its label");
                assert_text_alpha(&plan, GpuTextSource::Node, 0, 0.5);

                // The independent Canvas2D shape implementation supplies the actual authored
                // contour. Compare every segment, not merely a vertex count or bounding box.
                let mut canvas = MockCanvas2dContext::new(1000.0, 1000.0);
                crate::shapes::draw_shape(
                    &mut canvas,
                    ir.nodes[0].shape,
                    f64::from(bounds.x),
                    f64::from(bounds.y),
                    f64::from(bounds.width),
                    f64::from(bounds.height),
                    "#204060",
                    "#c02040",
                    3.0,
                    6.0,
                );
                let mut points = Vec::new();
                for operation in canvas.operations() {
                    match *operation {
                        DrawOperation::MoveTo(x, y) | DrawOperation::LineTo(x, y) => {
                            points.push([x as f32, y as f32]);
                        }
                        DrawOperation::ClosePath => points.push(points[0]),
                        DrawOperation::Fill => break,
                        _ => {}
                    }
                }
                assert!(points.len() >= 4, "{alias} reference contour missing");
                assert_eq!(plan.node_border_segments.len(), points.len() - 1, "{alias}");
                let mut phase = 0.0;
                for (border, reference) in plan.node_border_segments.iter().zip(points.windows(2)) {
                    for (actual, expected) in border
                        .from
                        .into_iter()
                        .zip(reference[0])
                        .chain(border.to.into_iter().zip(reference[1]))
                    {
                        assert!(
                            (actual - expected).abs() < 0.001,
                            "{alias}: {actual} != {expected}"
                        );
                    }
                    assert_eq!(
                        border.color,
                        [192.0 / 255.0, 32.0 / 255.0, 64.0 / 255.0, 0.5]
                    );
                    assert_eq!(border.width, 3.0);
                    assert_eq!(border.dash, if dashed { [6.0, 4.0] } else { [0.0; 2] });
                    assert!((border.dash_phase - phase).abs() < 0.001);
                    phase += (border.to[0] - border.from[0]).hypot(border.to[1] - border.from[1]);
                }
                let area: f32 = plan
                    .node_fill_triangles
                    .iter()
                    .map(|triangle| {
                        assert_eq!(
                            triangle.color,
                            [32.0 / 255.0, 64.0 / 255.0, 96.0 / 255.0, 0.5]
                        );
                        let (a, b, c) = (triangle.a, triangle.b, triangle.c);
                        ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() * 0.5
                    })
                    .sum();
                let expected_area = if alias == "hourglass" {
                    bounds.width * bounds.height * 0.5
                } else {
                    points
                        .windows(2)
                        .map(|pair| pair[0][0] * pair[1][1] - pair[1][0] * pair[0][1])
                        .sum::<f32>()
                        .abs()
                        * 0.5
                };
                assert!(
                    (area - expected_area).abs() <= expected_area * 0.0001,
                    "{alias}: filled {area}, expected {expected_area}"
                );
            }
        }
    }

    fn gpu_shape_fixture(
        alias: &str,
        style: &str,
    ) -> (fm_layout::DiagramLayout, super::GpuRenderPlan) {
        let ir = fm_parser::parse(&format!(
            "flowchart LR\nA@{{ shape: {alias}, label: \"Visible label\" }}\nstyle A {style}\n"
        ))
        .ir;
        assert_eq!(ir.nodes.len(), 1);
        let layout = fm_layout::layout_diagram(&ir);
        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.5);
        (layout, plan)
    }

    fn gpu_fill_contains(plan: &super::GpuRenderPlan, point: [f32; 2]) -> bool {
        let cross = |a: [f32; 2], b: [f32; 2]| {
            (b[0] - a[0]) * (point[1] - a[1]) - (b[1] - a[1]) * (point[0] - a[0])
        };
        plan.node_fill_triangles.iter().any(|triangle| {
            let signs = [
                cross(triangle.a, triangle.b),
                cross(triangle.b, triangle.c),
                cross(triangle.c, triangle.a),
            ];
            signs.iter().all(|value| *value >= -0.001) || signs.iter().all(|value| *value <= 0.001)
        })
    }

    #[test]
    fn gpu_braces_preserve_open_strokes_without_filling_the_label_box() {
        for alias in ["brace", "brace-r", "braces"] {
            let (layout, plan) = gpu_shape_fixture(
                alias,
                "fill:#ff0000,stroke:#2468ac,stroke-width:3,opacity:0.5,stroke-dasharray:6 4",
            );
            let bounds = layout.nodes[0].bounds;
            assert!(plan.node_instances.is_empty(), "{alias} retained a box");
            assert!(
                plan.node_fill_triangles.is_empty(),
                "{alias} filled its interior"
            );
            assert!(!plan.text_quads.is_empty(), "{alias} lost its label");
            assert!(
                plan.node_border_segments.len() > 6,
                "{alias} lost its curves"
            );
            let middle = bounds.x + bounds.width * 0.5;
            for border in &plan.node_border_segments {
                assert_eq!(border.width, 3.0);
                assert_eq!(border.dash, [6.0, 4.0]);
                assert_eq!(
                    border.color,
                    [36.0 / 255.0, 104.0 / 255.0, 172.0 / 255.0, 0.5]
                );
                assert!(
                    (border.from[0] <= middle && border.to[0] <= middle)
                        || (border.from[0] >= middle && border.to[0] >= middle),
                    "{alias} drew a line across the label"
                );
            }
            for (needed, x) in [
                (alias != "brace-r", bounds.x),
                (alias != "brace", bounds.x + bounds.width),
            ] {
                let reaches_spur = plan.node_border_segments.iter().any(|border| {
                    [border.from, border.to].iter().any(|point| {
                        (point[0] - x).abs() < 0.001 && (point[1] - bounds.center().y).abs() < 0.001
                    })
                });
                assert_eq!(
                    reaches_spur, needed,
                    "{alias} has the wrong brace orientation"
                );
            }
        }
    }

    #[test]
    fn gpu_open_data_store_has_a_body_and_only_two_horizontal_borders() {
        let (layout, plan) = gpu_shape_fixture(
            "datastore",
            "fill:#204060,stroke:#c02040,stroke-width:3,opacity:0.5",
        );
        let bounds = layout.nodes[0].bounds;
        assert!(plan.node_instances.is_empty());
        assert_eq!(plan.node_border_segments.len(), 2);
        for (border, y) in plan
            .node_border_segments
            .iter()
            .zip([bounds.y, bounds.y + bounds.height])
        {
            assert_eq!(border.from, [bounds.x, y]);
            assert_eq!(border.to, [bounds.x + bounds.width, y]);
            assert_eq!(border.width, 3.0);
            assert_eq!(border.color[3], 0.5);
        }
        assert!(gpu_fill_contains(
            &plan,
            [bounds.center().x, bounds.center().y]
        ));
        let filled_area: f32 = plan
            .node_fill_triangles
            .iter()
            .map(|triangle| {
                assert_eq!(
                    triangle.color,
                    [32.0 / 255.0, 64.0 / 255.0, 96.0 / 255.0, 0.5]
                );
                let (a, b, c) = (triangle.a, triangle.b, triangle.c);
                ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs() * 0.5
            })
            .sum();
        assert!((filled_area - bounds.width * bounds.height).abs() < 0.1);
    }

    #[test]
    fn gpu_cylinders_and_delay_preserve_curved_silhouettes_and_rims() {
        for alias in ["cyl", "lin-cyl", "h-cyl", "delay"] {
            let (layout, plan) = gpu_shape_fixture(alias, "fill:#204060,stroke:#c02040");
            let bounds = layout.nodes[0].bounds;
            assert!(
                plan.node_instances.is_empty(),
                "{alias} retained an SDF substitute"
            );
            assert!(gpu_fill_contains(
                &plan,
                [bounds.center().x, bounds.center().y]
            ));
            assert!(
                !gpu_fill_contains(
                    &plan,
                    [
                        bounds.x + bounds.width * 0.99,
                        bounds.y + bounds.height * 0.01,
                    ]
                ),
                "{alias} filled the empty corner outside its curved end"
            );
            let expected = match alias {
                "cyl" => Some([bounds.center().x, bounds.y + bounds.height * 0.2]),
                "lin-cyl" => Some([bounds.center().x, bounds.y + bounds.height * 0.3]),
                "h-cyl" => Some([bounds.x + bounds.width * 0.2, bounds.center().y]),
                _ => None,
            };
            if let Some(rim) = expected {
                assert!(
                    plan.node_border_segments.iter().any(|border| {
                        [border.from, border.to].iter().any(|point| {
                            (point[0] - rim[0]).abs() < 0.01 && (point[1] - rim[1]).abs() < 0.01
                        })
                    }),
                    "{alias} lost the interior rim"
                );
            } else {
                assert!(
                    gpu_fill_contains(
                        &plan,
                        [
                            bounds.x + bounds.width * 0.01,
                            bounds.y + bounds.height * 0.01,
                        ]
                    ),
                    "a delay has square left corners"
                );
            }
        }
    }

    #[test]
    fn gpu_node_compartments_and_folds_retain_their_interior_strokes() {
        for alias in [
            "lin-rect", "div-rect", "win-pane", "tag-rect", "note", "lin-doc", "tag-doc",
        ] {
            let (layout, plan) = if alias == "note" {
                // Note is a DOT/typed-IR shape, not a Mermaid metadata alias.
                let ir = fm_parser::parse(
                    r##"digraph G { A [shape=note, label="Visible label", fillcolor="#204060", color="#c02040"]; }"##,
                )
                .ir;
                assert_eq!(ir.nodes.len(), 1);
                assert_eq!(ir.nodes[0].shape, fm_core::NodeShape::Note);
                let layout = fm_layout::layout_diagram(&ir);
                let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.5);
                (layout, plan)
            } else {
                gpu_shape_fixture(alias, "fill:#204060,stroke:#c02040")
            };
            let bounds = layout.nodes[0].bounds;
            let (x, y, w, h) = (bounds.x, bounds.y, bounds.width, bounds.height);
            assert!(
                plan.node_instances.is_empty(),
                "{alias} retained a plain box"
            );
            assert!(
                !plan.node_fill_triangles.is_empty(),
                "{alias} lost its body"
            );
            let (from, to) = match alias {
                "lin-rect" => {
                    let rule = x + (w * 0.14).min(16.0);
                    ([rule, y], [rule, y + h])
                }
                "div-rect" => {
                    let band = y + h * fm_core::DIVIDED_RECT_HEADER_RATIO;
                    ([x, band], [x + w, band])
                }
                "win-pane" => {
                    let band = y + fm_core::WINDOW_PANE_INSET.min(h * 0.4);
                    ([x, band], [x + w, band])
                }
                "tag-rect" => {
                    let fold = h * fm_core::TAGGED_RECT_FOLD_RATIO;
                    ([x + w, y + h - fold], [x + w - fold, y + h])
                }
                "note" => {
                    let fold = 10.0_f32.min(w * 0.4);
                    ([x + w - fold, y + fold], [x + w, y + fold])
                }
                "lin-doc" => ([x + w * 0.045, y], [x + w * 0.045, y + h * 0.94]),
                "tag-doc" => ([x + w * 0.818, y + h * 0.8384], [x + w, y + h * 0.58]),
                _ => unreachable!(),
            };
            assert!(
                plan.node_border_segments.iter().any(|border| {
                    (0..2).all(|axis| {
                        (border.from[axis] - from[axis]).abs() < 0.001
                            && (border.to[axis] - to[axis]).abs() < 0.001
                    })
                }),
                "{alias} lost the interior rule or fold"
            );
        }
    }

    #[test]
    fn gpu_node_paint_opacity_uses_css_percentages_and_clamping() {
        for alias in ["rect", "cyl"] {
            for (overall, fill, stroke, expected_fill, expected_stroke) in [
                ("50%", "25%", "50%", 128.0 / 255.0 * 0.125, 0.125),
                ("150%", "200%", "125%", 128.0 / 255.0, 0.5),
            ] {
                let (_, plan) = gpu_shape_fixture(
                    alias,
                    &format!(
                        "fill:#20406080,stroke:rgba(192,32,64,0.5),opacity:{overall},fill-opacity:{fill},stroke-opacity:{stroke}"
                    ),
                );
                let fill_alphas: Vec<_> = plan
                    .node_instances
                    .iter()
                    .map(|instance| instance.fill[3])
                    .chain(
                        plan.node_fill_triangles
                            .iter()
                            .map(|triangle| triangle.color[3]),
                    )
                    .collect();
                let stroke_alphas: Vec<_> = plan
                    .node_instances
                    .iter()
                    .map(|instance| instance.stroke[3])
                    .chain(
                        plan.node_border_segments
                            .iter()
                            .map(|segment| segment.color[3]),
                    )
                    .collect();
                assert!(
                    !fill_alphas.is_empty() && !stroke_alphas.is_empty(),
                    "{alias}"
                );
                for alpha in fill_alphas {
                    assert!(
                        (alpha - expected_fill).abs() < 0.000_001,
                        "{alias}: {alpha}"
                    );
                }
                for alpha in stroke_alphas {
                    assert!(
                        (alpha - expected_stroke).abs() < 0.000_001,
                        "{alias}: {alpha}"
                    );
                }
            }
        }
    }

    #[test]
    fn gpu_shared_shape_paints_keep_channel_opacity_and_explicit_absence() {
        for fill in ["#204060", "rgb(32,64,96)", "red", "#20406080"] {
            let (_, plan) = gpu_shape_fixture(
                "cyl",
                &format!(
                    "fill:{fill},stroke:#c02040,opacity:0.5,fill-opacity:0.25,stroke-opacity:0.5"
                ),
            );
            let expected_alpha = if fill.ends_with("80") {
                128.0 / 255.0 * 0.125
            } else {
                0.125
            };
            let expected_rgb = if fill == "red" {
                [1.0, 0.0, 0.0]
            } else {
                [32.0 / 255.0, 64.0 / 255.0, 96.0 / 255.0]
            };
            assert!(!plan.node_fill_triangles.is_empty());
            assert!(!plan.node_border_segments.is_empty());
            for triangle in &plan.node_fill_triangles {
                for (actual, expected) in triangle.color[..3].iter().zip(expected_rgb) {
                    assert!((*actual - expected).abs() < 0.000_001, "{fill}");
                }
                assert!(
                    (triangle.color[3] - expected_alpha).abs() < 0.000_001,
                    "{fill}"
                );
            }
            for border in &plan.node_border_segments {
                assert_eq!(border.color[3], 0.25, "{fill}");
            }
        }
        let (_, default_fill) = gpu_shape_fixture("cyl", "fill-opacity:0.25,opacity:0.5");
        assert!(!default_fill.node_fill_triangles.is_empty());
        assert!(
            default_fill
                .node_fill_triangles
                .iter()
                .all(|triangle| { (triangle.color[3] - 0.125).abs() < 0.000_001 })
        );

        for (style, filled, stroked) in [
            ("fill:none,stroke:#123456", false, true),
            ("fill:#123456,stroke:none", true, false),
            ("fill:#123456,stroke-width:0px", true, false),
            ("fill:#123456,fill-opacity:0", false, true),
            ("fill:#123456,stroke-opacity:0", true, false),
            ("fill:#123456,opacity:0", false, false),
        ] {
            let (_, plan) = gpu_shape_fixture("cyl", style);
            assert_eq!(!plan.node_fill_triangles.is_empty(), filled, "{style}");
            assert_eq!(!plan.node_border_segments.is_empty(), stroked, "{style}");
        }
    }

    #[test]
    fn gpu_composite_nodes_preserve_rings_crosses_subroutine_rules_and_text_only_nodes() {
        use fm_core::NodeShape;
        for (alias, shape, instances, borders) in [
            ("subroutine", NodeShape::Subroutine, 1, 2),
            ("cross-circ", NodeShape::CrossedCircle, 1, 2),
            ("double-circle", NodeShape::DoubleCircle, 2, 0),
            ("sm-circ", NodeShape::SmallCircle, 1, 0),
            ("fr-circ", NodeShape::FramedCircle, 2, 0),
            ("text", NodeShape::TextBlock, 0, 0),
        ] {
            let ir = fm_parser::parse(&format!(
                "flowchart LR\nA@{{ shape: {alias}, label: \"Visible label\" }}\n"
            ))
            .ir;
            assert_eq!(ir.nodes[0].shape, shape);
            let layout = fm_layout::layout_diagram(&ir);
            let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.5);
            assert_eq!(plan.node_instances.len(), instances, "{alias}");
            assert_eq!(plan.node_border_segments.len(), borders, "{alias}");
            assert!(plan.node_fill_triangles.is_empty());
            assert!(!plan.text_quads.is_empty(), "{alias} must retain its text");
            if matches!(shape, NodeShape::SmallCircle | NodeShape::FramedCircle) {
                assert_eq!(
                    plan.node_instances[0].half_extent,
                    [fm_core::SMALL_CIRCLE_RADIUS; 2]
                );
            }
            if matches!(shape, NodeShape::CrossedCircle | NodeShape::DoubleCircle) {
                let node = plan.node_instances[0];
                assert_eq!(
                    node.half_extent[0], node.half_extent[1],
                    "a circle must not become an ellipse"
                );
            }
            if shape == NodeShape::DoubleCircle {
                assert_eq!(
                    plan.node_instances[1].fill[3], 0.0,
                    "an ordinary double ring is hollow"
                );
                assert!(
                    plan.node_instances[1].half_extent[0] < plan.node_instances[0].half_extent[0]
                );
            }
        }
    }

    #[test]
    fn gpu_state_start_and_final_nodes_have_their_semantic_solid_discs() {
        let ir = fm_parser::parse("stateDiagram-v2\n[*] --> Active\nActive --> [*]\n").ir;
        let layout = fm_layout::layout_diagram(&ir);
        let config = crate::CanvasRenderConfig {
            edge_stroke: "#123456".into(),
            ..Default::default()
        };
        let plan = super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        let color = [18.0 / 255.0, 52.0 / 255.0, 86.0 / 255.0, 1.0];
        let mut ornaments = 0;
        for (index, node) in ir.nodes.iter().enumerate() {
            let instances: Vec<_> = plan
                .node_instances
                .iter()
                .filter(|instance| instance.node_index as usize == index)
                .collect();
            match node.shape {
                fm_core::NodeShape::FilledCircle => {
                    assert_eq!(instances.len(), 1);
                    assert_eq!(instances[0].fill, color);
                    ornaments += 1;
                }
                fm_core::NodeShape::DoubleCircle => {
                    assert_eq!(instances.len(), 2);
                    assert_ne!(
                        instances[0].fill, color,
                        "the final ring must remain distinct"
                    );
                    assert_eq!(instances[1].fill, color);
                    assert!(instances[1].half_extent[0] < instances[0].half_extent[0]);
                    ornaments += 1;
                }
                _ => {}
            }
        }
        assert_eq!(ornaments, 2);
    }

    #[test]
    fn gpu_parsed_edge_markers_preserve_shape_endpoint_and_stroke() {
        use super::GpuMarkerKind as K;
        let cases = [
            ("flowchart LR\nA --- B", vec![], false, false),
            ("flowchart LR\nA -.- B", vec![], true, false),
            ("flowchart LR\nA === B", vec![], false, true),
            (
                "flowchart LR\nA <==> B",
                vec![(K::Arrow, true), (K::Arrow, false)],
                false,
                true,
            ),
            (
                "flowchart LR\nA <-.-> B",
                vec![(K::Arrow, true), (K::Arrow, false)],
                true,
                false,
            ),
            (
                "flowchart LR\nA o--o B",
                vec![(K::Circle, true), (K::Circle, false)],
                false,
                false,
            ),
            (
                "flowchart LR\nA x--x B",
                vec![(K::Cross, true), (K::Cross, false)],
                false,
                false,
            ),
            (
                "flowchart LR\nA o-.-o B",
                vec![(K::Circle, true), (K::Circle, false)],
                true,
                false,
            ),
            (
                "classDiagram\nA o-- B",
                vec![(K::DiamondOpen, true)],
                false,
                false,
            ),
            (
                "classDiagram\nA --|> B",
                vec![(K::TriangleOpen, false)],
                false,
                false,
            ),
            (
                "classDiagram\nA ()-- B",
                vec![(K::LollipopStart, true)],
                false,
                false,
            ),
            (
                "classDiagram\nA --() B",
                vec![(K::Lollipop, false)],
                false,
                false,
            ),
            (
                "sequenceDiagram\nA-)B: async",
                vec![(K::Open, false)],
                false,
                false,
            ),
            (
                "sequenceDiagram\nA-|\\B: half",
                vec![(K::HalfArrowTop, false)],
                false,
                false,
            ),
            (
                "sequenceDiagram\nA/|--B: reverse",
                vec![(K::HalfArrowBottom, true)],
                true,
                false,
            ),
            (
                "sequenceDiagram\nA--//B: stick",
                vec![(K::StickArrowBottom, false)],
                true,
                false,
            ),
        ];
        for (source, expected, dashed, thick) in cases {
            let ir = fm_parser::parse(source).ir;
            assert_eq!(ir.edges.len(), 1, "{source}");
            let layout = fm_layout::layout_diagram(&ir);
            let edge = &layout.edges[0];
            let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.25);
            assert_eq!(plan.arrowheads.len(), expected.len(), "{source}");
            for (marker, (kind, at_start)) in plan.arrowheads.iter().zip(&expected) {
                assert_eq!(marker.kind, *kind as u32, "{source}");
                assert_eq!(
                    marker.edge_index, 0,
                    "markers must retain their source edge"
                );
                let endpoint = if *at_start {
                    edge.points.first()
                } else {
                    edge.points.last()
                }
                .unwrap();
                assert_eq!(marker.position, [endpoint.x, endpoint.y], "{source}");
            }
            assert!(!plan.edge_segments.is_empty(), "{source}");
            assert!(
                plan.edge_segments
                    .iter()
                    .all(|segment| (segment.dash[0] > 0.0) == dashed),
                "{source}"
            );
            assert!(
                plan.edge_segments
                    .iter()
                    .all(|segment| (segment.width == 2.5) == thick),
                "{source}"
            );

            let scene = fm_layout::build_render_scene(&ir, &layout);
            let scene_plan = GpuRenderPlan::from_layout_and_scene(&ir, &layout, &scene, 1.25);
            let marker_identity = |plan: &GpuRenderPlan| {
                plan.arrowheads
                    .iter()
                    .map(|head| (head.kind, head.position, head.edge_index))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                marker_identity(&scene_plan),
                marker_identity(&plan),
                "{source}"
            );
        }
    }

    /// Midpoint of a run's ADVANCE SPAN — what "centred" means now that advances are proportional.
    ///
    /// The mean of glyph CENTRES used to serve, and stopped when text stopped being monospaced
    /// (bd-2u0.2): the mean is only the run's midpoint when every advance is equal. "Zephyr" centred
    /// on x=50 now has a centre-mean of 51.28, because its wide letters outnumber its narrow ones on
    /// one side. The span midpoint is the quantity that was always meant, and it is exact.
    fn run_span_midpoint(quads: &[super::GpuTextQuad], text: &str, font_px: f32) -> f32 {
        let inked: Vec<char> = text.chars().filter(|c| !c.is_control()).collect();
        let first = *inked.first().expect("run has no glyphs");
        let last = *inked.last().expect("run has no glyphs");
        let left = quads[0].center[0] - (super::glyph_advance(first, font_px) * 0.5);
        let right = quads[quads.len() - 1].center[0] + (super::glyph_advance(last, font_px) * 0.5);
        (left + right) * 0.5
    }
    use fm_core::{DiagramType, IrNode, MermaidDiagramIr, NodeShape, Span};
    use fm_layout::{
        DiagramLayout, EdgePoints, LayoutEdgePath, LayoutExtensions, LayoutNodeBox, LayoutPoint,
        LayoutRect, LayoutStats,
    };

    /// An IR whose edge sits at index 7, matching `test_layout()`'s `edge_index`.
    ///
    /// The shared fixture uses 7 deliberately — it proves the index is carried through rather than
    /// assumed to be 0. My first version of these tests put the edge at index 0, so the arrow lookup
    /// missed and every edge silently fell back to `ArrowType::Arrow` at the default width. The
    /// tests failed loudly, which is the only reason the mismatch did not become the "expected"
    /// values baked into an assertion.
    fn ir_with_edge_at_fixture_index(arrow: fm_core::ArrowType) -> MermaidDiagramIr {
        let mut ir = MermaidDiagramIr::empty(fm_core::DiagramType::Flowchart);
        for _ in 0..7 {
            ir.edges.push(fm_core::IrEdge::default());
        }
        ir.edges.push(fm_core::IrEdge {
            from: fm_core::IrEndpoint::Node(fm_core::IrNodeId(0)),
            to: fm_core::IrEndpoint::Node(fm_core::IrNodeId(1)),
            arrow,
            ..fm_core::IrEdge::default()
        });
        ir
    }

    fn test_layout() -> DiagramLayout {
        DiagramLayout {
            nodes: vec![
                LayoutNodeBox {
                    node_index: 0,
                    node_id: String::from("a"),
                    rank: 0,
                    order: 0,
                    span: Span::default(),
                    bounds: LayoutRect {
                        x: 10.0,
                        y: 20.0,
                        width: 40.0,
                        height: 30.0,
                    },
                },
                LayoutNodeBox {
                    node_index: 1,
                    node_id: String::from("b"),
                    rank: 1,
                    order: 0,
                    span: Span::default(),
                    bounds: LayoutRect {
                        x: 90.0,
                        y: 20.0,
                        width: 20.0,
                        height: 20.0,
                    },
                },
            ],
            clusters: Vec::new(),
            cycle_clusters: Vec::new(),
            edges: vec![
                LayoutEdgePath {
                    edge_index: 7,
                    span: Span::default(),
                    points: EdgePoints::from_vec(vec![
                        LayoutPoint { x: 50.0, y: 35.0 },
                        LayoutPoint { x: 70.0, y: 35.0 },
                        LayoutPoint { x: 90.0, y: 30.0 },
                    ]),
                    reversed: false,
                    is_self_loop: false,
                    parallel_offset: 0.0,
                    bundle_count: 1,
                    bundled: false,
                },
                LayoutEdgePath {
                    edge_index: 8,
                    span: Span::default(),
                    points: EdgePoints::from_vec(vec![
                        LayoutPoint { x: 0.0, y: 0.0 },
                        LayoutPoint { x: 1.0, y: 1.0 },
                    ]),
                    reversed: false,
                    is_self_loop: false,
                    parallel_offset: 0.0,
                    bundle_count: 2,
                    bundled: true,
                },
            ],
            bounds: LayoutRect {
                x: 10.0,
                y: 20.0,
                width: 100.0,
                height: 40.0,
            },
            stats: LayoutStats::default(),
            extensions: LayoutExtensions::default(),
            dirty_regions: Vec::new(),
        }
    }

    #[test]
    fn plan_preserves_node_geometry_and_shape_discriminators() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes = vec![
            IrNode {
                id: String::from("a"),
                shape: NodeShape::Rounded,
                ..IrNode::default()
            },
            IrNode {
                id: String::from("b"),
                shape: NodeShape::Cylinder,
                ..IrNode::default()
            },
        ];

        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);

        assert_eq!(plan.node_instances.len(), 1);
        assert_eq!(plan.node_instances[0].center, [30.0, 35.0]);
        assert_eq!(plan.node_instances[0].half_extent, [20.0, 15.0]);
        assert_eq!(
            plan.node_instances[0].shape,
            GpuNodeShape::RoundedRect as u32
        );
        assert!(gpu_fill_contains(&plan, [100.0, 30.0]));
        assert!(!gpu_fill_contains(&plan, [109.8, 20.2]));
        assert!(plan.node_border_segments.iter().all(|border| {
            border.edge_index == 1
                && [border.from, border.to].iter().all(|point| {
                    (89.999..=110.001).contains(&point[0]) && (19.999..=40.001).contains(&point[1])
                })
        }));
        assert!(
            plan.node_border_segments.iter().any(|border| {
                [border.from, border.to].iter().any(|point| {
                    (point[0] - 100.0).abs() < 0.001 && (point[1] - 24.0).abs() < 0.001
                })
            }),
            "the database must retain its interior rim"
        );
    }

    #[test]
    fn plan_expands_only_visible_edge_paths_into_connected_segments() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);

        assert!(
            plan.edge_segments.len() > 2,
            "the bent graph path must be sampled as a curve"
        );
        assert_eq!(plan.edge_segments[0].from, [50.0, 35.0]);
        assert_eq!(plan.edge_segments.last().unwrap().to, [90.0, 30.0]);
        assert!(
            plan.edge_segments
                .iter()
                .all(|segment| segment.edge_index == 7)
        );
        assert!(
            plan.edge_segments
                .windows(2)
                .all(|pair| pair[0].to == pair[1].from)
        );
        assert!(
            plan.edge_segments
                .iter()
                .all(|segment| segment.from != segment.to)
        );
    }

    #[test]
    fn sampled_graph_connectors_follow_scene_curves_with_bounded_error() {
        fn scene_edge(group: &super::RenderGroup) -> Option<&[super::PathCmd]> {
            group.children.iter().find_map(|item| match item {
                super::RenderItem::Group(child) => scene_edge(child),
                super::RenderItem::Path(path)
                    if path.source == fm_layout::RenderSource::Edge(0) =>
                {
                    Some(path.commands.as_slice())
                }
                _ => None,
            })
        }
        fn distance_to_segment(point: [f32; 2], segment: &super::GpuEdgeSegment) -> f32 {
            let dx = segment.to[0] - segment.from[0];
            let dy = segment.to[1] - segment.from[1];
            let t = (((point[0] - segment.from[0]) * dx + (point[1] - segment.from[1]) * dy)
                / (dx * dx + dy * dy))
                .clamp(0.0, 1.0);
            (point[0] - (segment.from[0] + dx * t)).hypot(point[1] - (segment.from[1] + dy * t))
        }
        let ir = fm_parser::parse("flowchart LR\nA -.-> B").ir;
        for points in [
            vec![(0.0, 0.0), (40.0, 0.0), (40.0, 80.0), (120.0, 80.0)],
            vec![(10.0, 20.0), (30.0, 60.0), (70.0, 60.0), (90.0, 20.0)],
        ] {
            let mut layout = fm_layout::layout_diagram(&ir);
            layout.edges[0].points = points.iter().map(|&(x, y)| LayoutPoint { x, y }).collect();
            let scene = fm_layout::build_render_scene(&ir, &layout);
            let commands = scene_edge(&scene.root).expect("scene must draw the real parsed edge");
            assert!(commands.iter().any(|command| matches!(
                command,
                super::PathCmd::QuadTo { .. } | super::PathCmd::CubicTo { .. }
            )));
            let plan = GpuRenderPlan::from_layout_and_scene(&ir, &layout, &scene, 1.5);
            let segments = &plan.edge_segments;
            assert!(
                segments.len() > points.len() - 1,
                "GPU must sample the actual curved route"
            );
            assert_eq!(segments[0].from, [points[0].0, points[0].1]);
            let last = points.last().unwrap();
            assert_eq!(segments.last().unwrap().to, [last.0, last.1]);
            assert!(segments.windows(2).all(|pair| pair[0].to == pair[1].from));

            // Evaluate the scene with the independent Bernstein formula, not the subdivision
            // helper under test. Every sample must lie within the GPU's stated flatness bound.
            let mut current = [0.0, 0.0];
            for command in commands {
                let mut samples = Vec::new();
                match *command {
                    super::PathCmd::MoveTo { x, y } | super::PathCmd::LineTo { x, y } => {
                        current = [x, y]
                    }
                    super::PathCmd::QuadTo { cx, cy, x, y } => {
                        for step in 0..=64 {
                            let t = step as f32 / 64.0;
                            let u = 1.0 - t;
                            samples.push([
                                u * u * current[0] + 2.0 * u * t * cx + t * t * x,
                                u * u * current[1] + 2.0 * u * t * cy + t * t * y,
                            ]);
                        }
                        current = [x, y];
                    }
                    super::PathCmd::CubicTo {
                        c1x,
                        c1y,
                        c2x,
                        c2y,
                        x,
                        y,
                    } => {
                        for step in 0..=64 {
                            let t = step as f32 / 64.0;
                            let u = 1.0 - t;
                            samples.push([
                                u.powi(3) * current[0]
                                    + 3.0 * u * u * t * c1x
                                    + 3.0 * u * t * t * c2x
                                    + t.powi(3) * x,
                                u.powi(3) * current[1]
                                    + 3.0 * u * u * t * c1y
                                    + 3.0 * u * t * t * c2y
                                    + t.powi(3) * y,
                            ]);
                        }
                        current = [x, y];
                    }
                    super::PathCmd::Close => panic!("connector must remain open"),
                }
                for sample in samples {
                    let error = segments
                        .iter()
                        .map(|segment| distance_to_segment(sample, segment))
                        .fold(f32::INFINITY, f32::min);
                    assert!(
                        error <= 0.051,
                        "GPU curve missed scene sample {sample:?} by {error}"
                    );
                }
            }
            let mut distance = 0.0;
            for segment in segments {
                assert_eq!(segment.dash, [5.0, 5.0]);
                assert!((segment.dash_phase - distance).abs() < 1e-4);
                distance +=
                    (segment.to[0] - segment.from[0]).hypot(segment.to[1] - segment.from[1]);
            }
        }
    }

    #[test]
    fn gpu_connectors_preserve_sequence_routes_and_omit_invisible_geometry() {
        let ir = fm_parser::parse("sequenceDiagram\nA->>A: retry").ir;
        let layout = fm_layout::layout_diagram(&ir);
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.5);
        let points = &layout.edges[0].points;
        assert!(points.len() > 2);
        assert_eq!(plan.edge_segments.len(), points.len() - 1);
        for (segment, pair) in plan.edge_segments.iter().zip(points.windows(2)) {
            assert_eq!(segment.from, [pair[0].x, pair[0].y]);
            assert_eq!(segment.to, [pair[1].x, pair[1].y]);
        }

        let invisible = ir_with_edge_at_fixture_index(fm_core::ArrowType::Invisible);
        let plan = GpuRenderPlan::from_layout(&invisible, &test_layout(), 1.5);
        assert!(plan.edge_segments.is_empty());
        assert!(plan.arrowheads.is_empty());
        assert!(plan.er_marker_segments.is_empty());
    }

    #[test]
    fn gpu_scene_markers_follow_curves_after_repeated_terminal_points() {
        let ir = fm_parser::parse("flowchart LR\nA <--> B").ir;
        let mut layout = fm_layout::layout_diagram(&ir);
        layout.edges[0].points = [
            (0.0, 0.0),
            (0.0, 0.0),
            (40.0, 80.0),
            (120.0, 80.0),
            (120.0, 80.0),
        ]
        .into_iter()
        .map(|(x, y)| LayoutPoint { x, y })
        .collect();
        let scene = fm_layout::build_render_scene(&ir, &layout);
        for plan in [
            GpuRenderPlan::from_layout(&ir, &layout, 1.5),
            GpuRenderPlan::from_layout_and_scene(&ir, &layout, &scene, 1.5),
        ] {
            assert!(plan.edge_segments.len() > 2, "fixture must remain curved");
            assert_eq!(plan.arrowheads.len(), 2);
            for (position, expected) in [([0.0, 0.0], (-2.0_f32).atan2(-1.0)), ([120.0, 80.0], 0.0)]
            {
                let marker = plan
                    .arrowheads
                    .iter()
                    .find(|marker| marker.position == position)
                    .unwrap();
                assert!((marker.angle - expected).sin().abs() < 1e-6);
                assert!((marker.angle - expected).cos() > 0.99999);
            }
        }
    }

    #[test]
    fn gpu_marker_tangents_follow_collapsed_routes_with_repeated_endpoints() {
        let ir = fm_parser::parse("flowchart LR\nA <--> B").ir;
        let mut layout = fm_layout::layout_diagram(&ir);
        layout.edges[0].points = [
            (0.0, 0.0),
            (0.0, 0.0),
            (40.0, 0.0),
            (40.0, 1.0),
            (120.0, 1.0),
            (120.0, 1.0),
        ]
        .into_iter()
        .map(|(x, y)| LayoutPoint { x, y })
        .collect();
        let scene = fm_layout::build_render_scene(&ir, &layout);
        let direct = GpuRenderPlan::from_layout(&ir, &layout, 1.5);
        let with_scene = GpuRenderPlan::from_layout_and_scene(&ir, &layout, &scene, 1.5);
        for plan in [direct, with_scene] {
            assert_eq!(plan.edge_segments.len(), 1);
            assert_eq!(plan.arrowheads.len(), 2);
            for (position, expected) in [
                ([0.0, 0.0], (-1.0_f32).atan2(-120.0)),
                ([120.0, 1.0], 1.0_f32.atan2(120.0)),
            ] {
                let marker = plan
                    .arrowheads
                    .iter()
                    .find(|marker| marker.position == position)
                    .unwrap();
                // Start-marker helpers may represent the same angle modulo one turn.
                assert!((marker.angle - expected).sin().abs() < 1e-6);
                assert!((marker.angle - expected).cos() > 0.99999);
            }
        }
        layout.edges[0].points = [LayoutPoint { x: 5.0, y: 9.0 }; 4].into_iter().collect();
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.5);
        assert!(plan.edge_segments.is_empty());
        assert!(plan.arrowheads.is_empty());
    }

    /// A labelled edge reaches the GPU plan WITH its label (bd-qj46q).
    ///
    /// `draw_edges` emits one `fill_text` per labelled edge. The plan's text pass covered nodes and
    /// cluster titles only, so `A -->|yes| B` planned the line and silently dropped the word on it.
    /// The anchor is checked, not just the run's existence: a run placed somewhere the raster pass
    /// never draws is still a wrong picture, and the point-count rule is the part most likely to be
    /// "simplified" into a plain polyline midpoint by a later reader.
    #[test]
    fn a_labelled_edge_reaches_the_gpu_plan_with_its_text() {
        let mut ir = ir_with_edge_at_fixture_index(fm_core::ArrowType::Arrow);
        ir.labels.push(fm_core::IrLabel {
            text: "yes".to_string(),
            span: Default::default(),
        });
        ir.edges[7].label = Some(fm_core::IrLabelId(0));

        let plan = super::GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);

        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == super::GpuTextSource::Edge)
            .collect();
        assert_eq!(runs.len(), 1, "one labelled, unbundled edge means one run");
        assert_eq!(runs[0].node_index, 7, "the run must index ir.edges");
        assert_eq!(runs[0].quad_count, 3, "three inked glyphs in \"yes\"");

        let quads = &plan.text_quads[runs[0].first_quad as usize..][..runs[0].quad_count as usize];
        for quad in quads {
            let left = quad.center[0] - quad.half_extent[0];
            let right = quad.center[0] + quad.half_extent[0];
            let top = quad.center[1] - quad.half_extent[1];
            let bottom = quad.center[1] + quad.half_extent[1];
            assert!(left >= plan.bounds.x && right <= plan.bounds.x + plan.bounds.width);
            assert!(top >= plan.bounds.y && bottom <= plan.bounds.y + plan.bounds.height);
            for node in &test_layout().nodes {
                let bounds = node.bounds;
                assert!(
                    right <= bounds.x
                        || left >= bounds.x + bounds.width
                        || bottom <= bounds.y
                        || top >= bounds.y + bounds.height
                );
            }
        }
    }

    #[test]
    fn gpu_multiline_edge_text_keeps_its_rows_clear_and_inside_the_frame() {
        let ir = fm_parser::parse(concat!(
            "flowchart LR\nA -->|a much longer route 👩‍👩‍👧‍👦 label<br/>second row| B\n",
            "B -->|return to origin| A\nA -->|parallel route| B\nlinkStyle 0 font-size:30px",
        ))
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        for config in [
            crate::CanvasRenderConfig::default(),
            crate::CanvasRenderConfig {
                font_family: "monospace".to_owned(),
                font_size: 24.0,
                line_height: 1.8,
                ..Default::default()
            },
        ] {
            let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            assert_eq!(
                plan,
                GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
            );
            let mut boxes: Vec<LayoutRect> = Vec::new();
            for run in plan
                .text_runs
                .iter()
                .filter(|run| run.source == super::GpuTextSource::Edge)
            {
                let quads = &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize];
                let font = if run.node_index == 0 {
                    30.0
                } else {
                    config.font_size as f32 * 0.85
                };
                assert!(
                    quads
                        .iter()
                        .all(|quad| (quad.half_extent[1] * 2.0 - font).abs() < 0.001)
                );
                let left = quads
                    .iter()
                    .map(|q| q.center[0] - q.half_extent[0])
                    .fold(f32::INFINITY, f32::min);
                let right = quads
                    .iter()
                    .map(|q| q.center[0] + q.half_extent[0])
                    .fold(f32::NEG_INFINITY, f32::max);
                let top = quads
                    .iter()
                    .map(|q| q.center[1] - q.half_extent[1])
                    .fold(f32::INFINITY, f32::min);
                let bottom = quads
                    .iter()
                    .map(|q| q.center[1] + q.half_extent[1])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(left >= plan.bounds.x && right <= plan.bounds.x + plan.bounds.width);
                assert!(top >= plan.bounds.y && bottom <= plan.bounds.y + plan.bounds.height);
                for bounds in boxes
                    .iter()
                    .chain(layout.nodes.iter().map(|node| &node.bounds))
                {
                    assert!(
                        right <= bounds.x
                            || left >= bounds.x + bounds.width
                            || bottom <= bounds.y
                            || top >= bounds.y + bounds.height
                    );
                }
                for segment in &plan.edge_segments {
                    for step in 0..=16 {
                        let t = step as f32 / 16.0;
                        let x = segment.from[0] + (segment.to[0] - segment.from[0]) * t;
                        let y = segment.from[1] + (segment.to[1] - segment.from[1]) * t;
                        assert!(
                            x <= left || x >= right || y <= top || y >= bottom,
                            "connector {} passes through label {}",
                            segment.edge_index,
                            run.node_index
                        );
                    }
                }
                boxes.push(LayoutRect {
                    x: left,
                    y: top,
                    width: right - left,
                    height: bottom - top,
                });
            }
            assert_eq!(
                boxes.len(),
                4,
                "both rows and both other captions must survive"
            );
        }
    }

    #[test]
    fn gpu_c4_captions_keep_ordinals_technology_and_every_row_inside_the_frame() {
        for header in [
            "C4Context",
            "C4Container",
            "C4Component",
            "C4Dynamic",
            "C4Deployment",
        ] {
            let source = format!(
                "{header}\nPerson(a, \"A\")\nSystem(b, \"B\")\n\
                 Rel(a, b, \"sends<br/>confirmation\", \"HTTPS<br/>TLS with certificate pinning\")\n\
                 Rel(b, a, \"returns\", \"gRPC\")"
            );
            let mut ir = fm_parser::parse(&source).ir;
            assert_eq!(ir.edges.len(), 2, "{header}");
            ir.edges[0].inline_style = Some(Box::new(fm_core::IrInlineStyle::from_pairs([(
                "font-size".to_owned(),
                "32px".to_owned(),
            )])));
            let layout = fm_layout::layout_diagram(&ir);
            let config = crate::CanvasRenderConfig::default();
            let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            assert_eq!(
                plan,
                GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
            );
            let runs: Vec<_> = plan
                .text_runs
                .iter()
                .filter(|run| run.source == GpuTextSource::Edge)
                .collect();
            let expected = if header == "C4Dynamic" {
                [
                    "1: sends",
                    "confirmation",
                    "[HTTPS",
                    "TLS with certificate pinning]",
                    "2: returns",
                    "[gRPC]",
                ]
            } else {
                [
                    "sends",
                    "confirmation",
                    "[HTTPS",
                    "TLS with certificate pinning]",
                    "returns",
                    "[gRPC]",
                ]
            };
            assert_eq!(runs.len(), expected.len(), "{header}: missing caption rows");
            let mut boxes: Vec<LayoutRect> = Vec::new();
            for (run, expected) in runs.iter().zip(expected) {
                let quads = &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize];
                let text: String = quads
                    .iter()
                    .map(|quad| {
                        plan.glyph_atlas
                            .cells
                            .iter()
                            .find(|cell| cell.uv_min == quad.uv_min && cell.uv_max == quad.uv_max)
                            .expect("every caption glyph must be in the atlas")
                            .glyph
                    })
                    .collect();
                assert_eq!(text, expected, "{header}");
                let font = if run.node_index == 0 {
                    32.0
                } else {
                    config.font_size as f32 * 0.85
                };
                assert!(
                    quads
                        .iter()
                        .all(|quad| (quad.half_extent[1] * 2.0 - font).abs() < 0.001)
                );
                let left = quads
                    .iter()
                    .map(|q| q.center[0] - q.half_extent[0])
                    .fold(f32::INFINITY, f32::min);
                let right = quads
                    .iter()
                    .map(|q| q.center[0] + q.half_extent[0])
                    .fold(f32::NEG_INFINITY, f32::max);
                let top = quads
                    .iter()
                    .map(|q| q.center[1] - q.half_extent[1])
                    .fold(f32::INFINITY, f32::min);
                let bottom = quads
                    .iter()
                    .map(|q| q.center[1] + q.half_extent[1])
                    .fold(f32::NEG_INFINITY, f32::max);
                assert!(left >= plan.bounds.x && right <= plan.bounds.x + plan.bounds.width);
                assert!(top >= plan.bounds.y && bottom <= plan.bounds.y + plan.bounds.height);
                for bounds in boxes
                    .iter()
                    .chain(layout.nodes.iter().map(|node| &node.bounds))
                {
                    assert!(
                        right <= bounds.x
                            || left >= bounds.x + bounds.width
                            || bottom <= bounds.y
                            || top >= bounds.y + bounds.height,
                        "{header}: caption row overlaps a node or another caption"
                    );
                }
                for segment in &plan.edge_segments {
                    for step in 0..=16 {
                        let t = step as f32 / 16.0;
                        let x = segment.from[0] + (segment.to[0] - segment.from[0]) * t;
                        let y = segment.from[1] + (segment.to[1] - segment.from[1]) * t;
                        assert!(
                            x <= left || x >= right || y <= top || y >= bottom,
                            "{header}: connector passes through a caption row"
                        );
                    }
                }
                boxes.push(LayoutRect {
                    x: left,
                    y: top,
                    width: right - left,
                    height: bottom - top,
                });
            }
        }
    }

    #[test]
    fn gpu_c4_technology_only_captions_survive_without_showing_hidden_edges() {
        let mut ir = fm_parser::parse(
            "C4Context\nPerson(a, \"A\")\nSystem(b, \"B\")\nRel(a, b, \"\", \"gRPC\")",
        )
        .ir;
        ir.edges[0].label = None;
        let mut layout = fm_layout::layout_diagram(&ir);
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.5);
        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == GpuTextSource::Edge)
            .collect();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].quad_count, "[gRPC]".len() as u32);
        for bundled in [true, false] {
            layout.edges[0].bundled = bundled;
            ir.edges[0].arrow = if bundled {
                fm_core::ArrowType::Arrow
            } else {
                fm_core::ArrowType::Invisible
            };
            let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.5);
            assert!(
                !plan
                    .text_runs
                    .iter()
                    .any(|run| run.source == GpuTextSource::Edge)
            );
        }
    }

    #[test]
    fn gpu_label_cutouts_preserve_dash_phase_across_hidden_strokes() {
        let segment = super::GpuEdgeSegment {
            from: [0.0, 10.0],
            to: [100.0, 10.0],
            edge_index: 7,
            color: [0.0, 0.0, 0.0, 1.0],
            dash_phase: 13.0,
            dash: [5.0, 3.0],
            width: 2.0,
        };
        let plates = [LayoutRect {
            x: 30.0,
            y: 0.0,
            width: 20.0,
            height: 20.0,
        }];
        let visible = super::clip_segments_around_labels(&[segment], &plates);
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].from, segment.from);
        assert_eq!(visible[1].to, segment.to);
        assert!((visible[0].to[0] - 29.0).abs() < 0.001);
        assert!((visible[1].from[0] - 51.0).abs() < 0.001);
        assert!((visible[1].dash_phase - 64.0).abs() < 0.001);
        assert!(
            visible
                .iter()
                .all(|piece| piece.edge_index == 7 && piece.dash == segment.dash)
        );
    }

    /// The anchor follows POINT COUNT, the way `draw_edges` does (bd-qj46q).
    #[test]
    fn the_edge_label_anchor_follows_the_raster_point_count_rule() {
        let p = |x: f32, y: f32| super::LayoutPoint { x, y };

        assert_eq!(super::edge_label_anchor(&[], 0.0), None);
        assert_eq!(super::edge_label_anchor(&[p(1.0, 1.0)], 0.0), None);

        // Two points: the middle of the whole span.
        assert_eq!(
            super::edge_label_anchor(&[p(0.0, 0.0), p(10.0, 20.0)], 0.0),
            Some((5.0, 10.0))
        );
        // Four points: the middle of the INTERIOR pair, which is not the middle of the span.
        assert_eq!(
            super::edge_label_anchor(&[p(0.0, 0.0), p(2.0, 4.0), p(6.0, 8.0), p(100.0, 0.0)], 0.0),
            Some((4.0, 6.0))
        );
        // Anything else: the middle POINT itself.
        assert_eq!(
            super::edge_label_anchor(&[p(0.0, 0.0), p(3.0, 7.0), p(50.0, 50.0)], 0.0),
            Some((3.0, 7.0))
        );
        // The lift applies to every branch.
        assert_eq!(
            super::edge_label_anchor(&[p(0.0, 0.0), p(10.0, 20.0)], 4.0),
            Some((5.0, 6.0))
        );
    }

    /// Class multiplicities reach the GPU plan at THEIR OWN ends (bd-2ogh5, the GPU twin of the raster bead bd-rk14).
    ///
    /// `"1" --> "many"` lives in `IrEdgeExtras`, not `edge.label`, so the edge-label pass does not
    /// see it and a class diagram planned its relationship lines with no numbers at either end.
    /// The two ends are checked separately and against independently computed anchors: a run that
    /// exists but sits at the wrong end inverts the meaning of the diagram, which is a worse
    /// failure than drawing nothing.
    #[test]
    fn edge_cardinalities_reach_the_gpu_plan_at_both_ends() {
        let mut ir = ir_with_edge_at_fixture_index(fm_core::ArrowType::Arrow);
        ir.edges[7].extras = Some(Box::new(fm_core::IrEdgeExtras {
            source_cardinality: Some("1".into()),
            target_cardinality: Some("many".into()),
            ..Default::default()
        }));

        // The fixture runs (50,35) -> (70,35) -> (90,30). Canvas insets each cardinality
        // by 1.2 times the configured font size along its own endpoint tangent and draws it
        // at 85% size. These independent coordinates use unit tangents (1,0) and
        // (-20,5)/sqrt(425), not cardinality_anchor or the evolving default font size.
        for (font_size, label_font_px, source_x, target) in [
            (14.0, 11.9, 66.8, (73.702, 34.075)),
            (20.0, 17.0, 74.0, (66.717, 35.821)),
        ] {
            let config = crate::CanvasRenderConfig {
                font_size,
                font_family: "sans-serif".into(),
                edge_stroke_width: 1.25,
                ..Default::default()
            };
            let plan = super::GpuRenderPlan::from_layout_with_config(&ir, &test_layout(), &config);
            let run_at = |source: super::GpuTextSource| {
                plan.text_runs
                    .iter()
                    .find(|run| run.source == source)
                    .copied()
                    .unwrap_or_else(|| panic!("no run for {source:?}"))
            };

            let source_run = run_at(super::GpuTextSource::EdgeSourceCardinality);
            let target_run = run_at(super::GpuTextSource::EdgeTargetCardinality);
            assert_eq!(source_run.quad_count, 1, "\"1\" is one glyph");
            assert_eq!(target_run.quad_count, 4, "\"many\" is four glyphs");
            assert_eq!(source_run.node_index, 7);
            assert_eq!(target_run.node_index, 7);

            // Measure the advance-span midpoint, not the mean of proportional glyph centres.
            let centre_of = |run: super::GpuTextRun, text: &str| {
                let quads = &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize];
                for quad in quads {
                    assert!(
                        (quad.half_extent[1] * 2.0 - label_font_px).abs() < 0.01,
                        "cardinality font did not follow the configured {font_size}px size"
                    );
                }
                (
                    run_span_midpoint(quads, text, label_font_px),
                    quads[0].center[1],
                )
            };
            let (sx, sy) = centre_of(source_run, "1");
            assert!(
                (sx - source_x).abs() < 0.01 && (sy - 35.0).abs() < 0.01,
                "{font_size}px source at ({sx}, {sy})"
            );
            let (tx, ty) = centre_of(target_run, "many");
            assert!(
                (tx - target.0).abs() < 0.01 && (ty - target.1).abs() < 0.01,
                "{font_size}px target at ({tx}, {ty})"
            );
        }
    }

    /// A degenerate first segment must not push the text to NaN (bd-2ogh5, the GPU twin of the raster bead bd-rk14).
    #[test]
    fn a_zero_length_segment_anchors_a_cardinality_on_the_point() {
        let p = |x: f32, y: f32| super::LayoutPoint { x, y };
        let (x, y) = super::cardinality_anchor(p(12.0, 8.0), p(12.0, 8.0), 16.8);
        assert!(
            x.is_finite() && y.is_finite(),
            "a zero-length segment divided by zero"
        );
        assert_eq!((x, y), (12.0, 8.0));

        // And a normal segment insets along it, so the guard did not flatten the real case.
        let (x, y) = super::cardinality_anchor(p(0.0, 0.0), p(10.0, 0.0), 4.0);
        assert_eq!((x, y), (4.0, 0.0));
    }

    /// A dash pattern runs along the WHOLE edge, not restarting at every bend (bd-f7ctn).
    ///
    /// A routed edge is emitted as one segment per point pair, and the fragment shader derives its
    /// dash phase from the distance along the segment it is in. With no carried offset, every
    /// segment restarted the pattern at zero, so a dotted edge with bends showed the dashes
    /// snapping back at each vertex while SVG and Canvas2D draw one continuous `stroke-dasharray`
    /// through the corners. The shader arithmetic cannot be executed here (no device, no naga), but
    /// the data it reads can: each segment must carry the summed length of the segments before it.
    ///
    /// The multi-segment assertion is not decoration. The accumulator is trivially "correct" on an
    /// edge with one segment — every phase is 0.0 — so a fixture that never bends would pass this
    /// test with the field deleted.
    #[test]
    fn a_bent_edge_carries_its_dash_phase_across_the_joins() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);

        assert!(
            plan.edge_segments.len() >= 2,
            "fixture must produce a BENT edge or this test proves nothing"
        );

        let mut expected = 0.0f32;
        for (index, segment) in plan.edge_segments.iter().enumerate() {
            assert!(
                (segment.dash_phase - expected).abs() < 1e-3,
                "segment {index} starts at {} along the edge, expected {expected}",
                segment.dash_phase
            );
            let dx = segment.to[0] - segment.from[0];
            let dy = segment.to[1] - segment.from[1];
            expected += (dx * dx + dy * dy).sqrt();
        }

        assert!(
            plan.edge_segments[1].dash_phase > 0.0,
            "the second segment must begin PAST the start of the edge"
        );
    }

    /// Edge width comes from the SAME rule the raster pass strokes with (bd-2u0.2).
    ///
    /// bd-2u0.2 asks for "instanced line strips with VARIABLE WIDTH". A plan that assumed one width
    /// could not draw a `==>` thick edge or a dotted one correctly. The widths are not hard-coded
    /// here — they are compared against `legacy_edge_stroke`, which is what `draw_edges` calls, so
    /// this fails if the two ever diverge instead of quietly drifting.
    #[test]
    fn edge_segment_width_matches_the_raster_stroke_rule() {
        const DEFAULT_WIDTH: f32 = 1.25;
        for arrow in [
            fm_core::ArrowType::Arrow,
            fm_core::ArrowType::ThickArrow,
            fm_core::ArrowType::DottedArrow,
        ] {
            let ir = ir_with_edge_at_fixture_index(arrow);
            let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), DEFAULT_WIDTH);
            let (expected, _dash) =
                crate::renderer::legacy_edge_stroke(arrow, f64::from(DEFAULT_WIDTH));

            assert!(
                !plan.edge_segments.is_empty(),
                "{arrow:?}: no segments, so the width assertion would be vacuous"
            );
            for segment in &plan.edge_segments {
                assert!(
                    (f64::from(segment.width) - expected).abs() < 1e-6,
                    "{arrow:?}: plan width {} does not match the raster rule {expected}",
                    segment.width
                );
            }
        }
    }

    /// A directed edge gets ONE head; a bidirectional edge gets TWO; an undirected line gets NONE.
    ///
    /// The last is the point of the `arrow_has_end_head` rule: giving `---` a head would assert a
    /// direction the author never wrote, which is exactly the ER-notation defect bd-m0a9 fixed in
    /// the SVG renderer.
    #[test]
    fn arrowhead_count_follows_the_arrow_type() {
        for (arrow, expected) in [
            (fm_core::ArrowType::Arrow, 1_usize),
            (fm_core::ArrowType::DoubleArrow, 2),
            (fm_core::ArrowType::Line, 0),
            (fm_core::ArrowType::DottedLine, 0),
        ] {
            let ir = ir_with_edge_at_fixture_index(arrow);
            let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);
            assert_eq!(
                plan.arrowheads.len(),
                expected,
                "{arrow:?} should produce {expected} arrowhead(s), got {:?}",
                plan.arrowheads
            );
        }
    }

    /// The head sits on the edge's LAST point, angled along its final segment.
    ///
    /// Position and angle are compared against the layout's own points rather than to constants, so
    /// the assertion still means something if the fixture's geometry changes.
    #[test]
    fn arrowhead_geometry_matches_the_final_segment() {
        let ir = ir_with_edge_at_fixture_index(fm_core::ArrowType::Arrow);
        let layout = test_layout();
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.25);
        let head = plan
            .arrowheads
            .first()
            .expect("a directed edge must have a head");

        let points = &layout.edges[0].points;
        let last = points[points.len() - 1];
        let prev = points[points.len() - 2];

        assert!(
            (head.position[0] - last.x).abs() < 1e-6 && (head.position[1] - last.y).abs() < 1e-6,
            "the head is not on the edge's last point: {head:?} vs ({}, {})",
            last.x,
            last.y
        );
        let expected_angle = (last.y - prev.y).atan2(last.x - prev.x);
        assert!(
            (head.angle - expected_angle).abs() < 1e-6,
            "the head angle {} does not follow the final segment {expected_angle}",
            head.angle
        );
    }

    /// The GPU theme constants must equal the Canvas2D config defaults.
    ///
    /// Promised by the doc on `DEFAULT_NODE_FILL_RGBA`. Two renderers that disagree about the
    /// DEFAULT colour repaint every UNSTYLED diagram, which is the largest possible blast radius and
    /// the least likely to be noticed — nobody inspects the colour of a diagram they never styled.
    #[test]
    fn gpu_theme_defaults_match_the_canvas_config() {
        let config = crate::CanvasRenderConfig::default();
        let fill = super::parse_paint_rgba(&config.node_fill).expect("config fill must parse");
        let stroke =
            super::parse_paint_rgba(&config.node_stroke).expect("config stroke must parse");

        for (got, want) in fill.iter().zip(super::DEFAULT_NODE_FILL_RGBA.iter()) {
            assert!(
                (got - want).abs() < 1e-4,
                "fill {fill:?} drifted from the config default"
            );
        }
        for (got, want) in stroke.iter().zip(super::DEFAULT_NODE_STROKE_RGBA.iter()) {
            assert!(
                (got - want).abs() < 1e-4,
                "stroke {stroke:?} drifted from the config default"
            );
        }
    }

    /// The WGSL shape switch must cover exactly the Rust enum.
    ///
    /// Promised by the doc on `NODE_SDF_WGSL`. A shader and an enum drifting apart is silent: the
    /// `default:` arm keeps compiling and every unmatched shape renders as a rectangle, so a new
    /// diamond would simply come out square with nothing failing.
    #[test]
    fn wgsl_shape_constants_match_the_rust_enum() {
        let wgsl = super::NODE_SDF_WGSL;
        for shape in [
            GpuNodeShape::Rect,
            GpuNodeShape::RoundedRect,
            GpuNodeShape::Circle,
            GpuNodeShape::Diamond,
            GpuNodeShape::Cylinder,
            GpuNodeShape::Polygon,
            GpuNodeShape::Capsule,
        ] {
            let arm = format!("case {}u:", shape as u32);
            assert!(
                wgsl.contains(&arm),
                "the shader has no arm for {shape:?} ({arm})"
            );
        }
        // And no arm beyond the enum, which would mean the shader outlived a removed variant.
        assert!(
            !wgsl.contains("case 7u:"),
            "the shader switches on a shape the Rust enum does not define"
        );
        assert!(
            wgsl.contains("@location(2) fill") && wgsl.contains("@location(3) stroke"),
            "the vertex attributes do not match GpuNodeInstance's field order"
        );
    }

    #[test]
    fn paint_parsing_accepts_the_forms_a_diagram_writes() {
        let cases: &[(&str, [f32; 4])] = &[
            ("#ff0000", [1.0, 0.0, 0.0, 1.0]),
            ("#F00", [1.0, 0.0, 0.0, 1.0]),
            ("#ff000080", [1.0, 0.0, 0.0, 0.501_960_8]),
            ("rgb(255,0,0)", [1.0, 0.0, 0.0, 1.0]),
            ("rgba(255, 0, 0, 0.5)", [1.0, 0.0, 0.0, 0.5]),
            ("red", [1.0, 0.0, 0.0, 1.0]),
            ("transparent", [0.0, 0.0, 0.0, 0.0]),
            ("none", [0.0, 0.0, 0.0, 0.0]),
            ("navy", [0.0, 0.0, 128.0 / 255.0, 1.0]),
            (" RebeccaPurple ", [0.4, 0.2, 0.6, 1.0]),
            ("rgb(100% 0% 50% / 25%)", [1.0, 0.0, 0.5, 0.25]),
            ("rgba(255 50% 0 / .75)", [1.0, 0.5, 0.0, 0.75]),
            ("rgba(2.55e2, +0, -10, 125%)", [1.0, 0.0, 0.0, 1.0]),
            ("rgb(1e300 -1e300 127.5 / 1e300)", [1.0, 0.0, 0.5, 1.0]),
            ("hsl(0,100%,50%)", [1.0, 0.0, 0.0, 1.0]),
            ("hsla(120,100%,25%,50%)", [0.0, 0.5, 0.0, 0.5]),
            ("HSL(240DEG 100% 50% / .125)", [0.0, 0.0, 1.0, 0.125]),
            ("hsl(-120deg 100% 50%)", [0.0, 0.0, 1.0, 1.0]),
            ("hsl(.5turn 100% 50%)", [0.0, 1.0, 1.0, 1.0]),
            ("hsl(200grad 100% 50%)", [0.0, 1.0, 1.0, 1.0]),
            ("hsl(3.141592653589793rad 100% 50%)", [0.0, 1.0, 1.0, 1.0]),
            ("hsl(780 100 50 / 25%)", [1.0, 1.0, 0.0, 0.25]),
            ("hsl(120,-20%,50%)", [0.5, 0.5, 0.5, 1.0]),
            ("hsl(120 200% 25%)", [0.0, 0.75, 0.0, 1.0]),
            ("hsl(10 0% 200%)", [1.0, 1.0, 1.0, 1.0]),
            ("hsla(240 100% -20% / -5%)", [0.0, 0.0, 0.0, 0.0]),
        ];
        for (input, want) in cases {
            let got =
                super::parse_paint_rgba(input).unwrap_or_else(|| panic!("{input} should parse"));
            for (g, w) in got.iter().zip(want.iter()) {
                assert!(
                    (g - w).abs() < 1e-3,
                    "{input} parsed as {got:?}, wanted {want:?}"
                );
            }
        }
    }

    /// CONTROL: junk is REFUSED, never guessed.
    ///
    /// A shader reads whatever is in the buffer, so a parser that fell back to zeroes would paint
    /// transparent-black rather than the theme colour — invisible nodes from a typo.
    #[test]
    fn paint_parsing_refuses_what_it_cannot_honour() {
        for input in [
            "",
            "not a colour",
            "#12345",
            "#gg0000",
            "rgb(255,0)",
            "rgb(255,0,0",
            "rgb(100%,0,0)",
            "rgb(255,0,0 / 0.5)",
            "rgb(255 0 0,0.5)",
            "rgb(255 0 0 0.5)",
            "rgb(255 0 0 /)",
            "rgb(255 0 0 / .5 / .25)",
            "rgb(255.,0,0)",
            "rgb(100 %,0%,0%)",
            "rgb(1e+,0,0)",
            "rgba(255,0,0,NaN)",
            "rgb(inf,0,0)",
            "hsl(0,100,50)",
            "hsl(0% 100% 50%)",
            "hsl(0 deg 100% 50%)",
            "hsla(0,100%,50%,)",
            "hsl(NaN 100% 50%)",
            "hsl(0,100%,50% / 1)",
            "hsl(0 100% 50% / 1,0)",
            "hsl(0 100% 50%) trailing",
            "rgb(calc(255) 0 0)",
            "var(--paint)",
            "currentColor",
            "url(#x)",
        ] {
            assert!(
                super::parse_paint_rgba(input).is_none(),
                "{input} should have been refused"
            );
        }
    }

    fn assert_paint_rgba_eq(actual: [f32; 4], expected: [f32; 4]) {
        assert!(
            actual
                .iter()
                .zip(expected)
                .all(|(actual, expected)| (actual - expected).abs() < 1e-5),
            "paint {actual:?} should be {expected:?}"
        );
    }

    #[test]
    fn authored_css_paints_reach_gpu_shapes_edges_and_text_without_losing_alpha() {
        let ir = fm_parser::parse(
            "flowchart LR\nsubgraph group[Workspace]\nA[Start] -->|continue| B[Finish]\nend\n\
             classDef default fill:navy,stroke:rgb(0 50% 100% / 75%),color:rebeccapurple\n\
             style A fill:hsla(120,100%,25%,50%),opacity:0.5,fill-opacity:0.4,stroke-opacity:0.8\n\
             style group fill:aliceblue,stroke:hsl(240 100% 50% / 50%),color:darkslategray\n\
             linkStyle 0 stroke:rebeccapurple,color:hsl(60 100% 25% / 40%),opacity:0.5,stroke-opacity:0.4\n",
        )
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.5);
        let first = ir.nodes.iter().position(|node| node.id == "A").unwrap();
        let second = ir.nodes.iter().position(|node| node.id == "B").unwrap();
        let node = |index: usize| {
            plan.node_instances
                .iter()
                .find(|node| node.node_index as usize == index)
                .unwrap()
        };
        assert_paint_rgba_eq(node(first).fill, [0.0, 0.5, 0.0, 0.1]);
        assert_paint_rgba_eq(node(first).stroke, [0.0, 0.5, 1.0, 0.3]);
        assert_paint_rgba_eq(node(second).fill, [0.0, 0.0, 128.0 / 255.0, 1.0]);
        assert_paint_rgba_eq(node(second).stroke, [0.0, 0.5, 1.0, 0.75]);
        assert_eq!(plan.cluster_instances.len(), 1);
        assert_paint_rgba_eq(
            plan.cluster_instances[0].fill,
            [240.0 / 255.0, 248.0 / 255.0, 1.0, 1.0],
        );
        assert_paint_rgba_eq(plan.cluster_instances[0].stroke, [0.0, 0.0, 1.0, 0.5]);
        assert!(!plan.edge_segments.is_empty());
        for segment in &plan.edge_segments {
            assert_paint_rgba_eq(segment.color, [0.4, 0.2, 0.6, 0.2]);
        }
        assert!(!plan.arrowheads.is_empty());
        for marker in &plan.arrowheads {
            assert_paint_rgba_eq(marker.color, [0.4, 0.2, 0.6, 0.2]);
            assert_paint_rgba_eq(marker.fill, [0.4, 0.2, 0.6, 0.2]);
        }
        for (source, index, expected) in [
            (GpuTextSource::Node, first, [0.4, 0.2, 0.6, 0.5]),
            (GpuTextSource::Node, second, [0.4, 0.2, 0.6, 1.0]),
            (GpuTextSource::Edge, 0, [0.5, 0.5, 0.0, 0.2]),
            (
                GpuTextSource::Cluster,
                0,
                [47.0 / 255.0, 79.0 / 255.0, 79.0 / 255.0, 1.0],
            ),
        ] {
            let quads: Vec<_> = plan
                .text_quads
                .iter()
                .filter(|quad| {
                    let run = &plan.text_runs[quad.run_index as usize];
                    run.source == source && run.node_index as usize == index
                })
                .collect();
            assert!(!quads.is_empty(), "missing {source:?} {index} text");
            for quad in quads {
                assert_paint_rgba_eq(quad.color, expected);
            }
        }
        assert_eq!(plan, GpuRenderPlan::from_layout(&ir, &layout, 1.5));
    }

    #[test]
    fn authored_css_sequence_regions_keep_gpu_colors_and_paint_order() {
        let ir = fm_parser::parse(
            "sequenceDiagram\nbox hsl(240,100%,50%) Participants\nparticipant A\nparticipant B\nend\n\
             rect hsla(210,50%,40%,0.25)\nrect rebeccapurple\nA->>B: ping\nend\nend\n\
             rect rgb(25% 50% 75% / 40%)\nB-->>A: pong\nend\n\
             rect url(https://example.invalid/paint)\nA->>B: unsafe paint\nend\n",
        )
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.5);
        assert_eq!(plan.cluster_instances.len(), 1);
        assert_paint_rgba_eq(plan.cluster_instances[0].fill, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(plan.sequence_background_instances.len(), 3);
        for (region, expected) in plan.sequence_background_instances.iter().zip([
            [0.2, 0.4, 0.6, 0.25],
            [0.4, 0.2, 0.6, 1.0],
            [0.25, 0.5, 0.75, 0.4],
        ]) {
            assert_paint_rgba_eq(region.fill, expected);
            assert_eq!(region.stroke, [0.0; 4]);
            assert!(region.half_extent.iter().all(|extent| *extent > 0.0));
        }
        let parent = plan.sequence_background_instances[0];
        let child = plan.sequence_background_instances[1];
        for axis in 0..2 {
            assert!(
                parent.center[axis] - parent.half_extent[axis]
                    <= child.center[axis] - child.half_extent[axis]
            );
            assert!(
                parent.center[axis] + parent.half_extent[axis]
                    >= child.center[axis] + child.half_extent[axis]
            );
        }
        assert_eq!(plan, GpuRenderPlan::from_layout(&ir, &layout, 1.5));
    }

    /// A declared fill reaches the GPU instance, through the SAME resolver the raster pass uses.
    #[test]
    fn typed_sequence_headers_use_paths_and_keep_captions_below_top_and_mirror_symbols() {
        for kind in [
            "actor",
            "boundary",
            "control",
            "entity",
            "database",
            "collections",
            "queue",
        ] {
            let declaration = if kind == "actor" {
                String::from("actor T as Typed")
            } else {
                format!("participant T@{{ \"type\": \"{kind}\" }} as Typed")
            };
            let parsed = fm_parser::parse(&format!(
                "sequenceDiagram\n{declaration}\nparticipant P as Plain\nT->>P: hello\n"
            ));
            assert!(parsed.warnings.is_empty(), "{kind}: {:?}", parsed.warnings);
            let mut ir = parsed.ir;
            ir.meta.init.config.sequence_mirror_actors = Some(true);
            let index = ir.nodes.iter().position(|node| node.id == "T").unwrap();
            ir.nodes[index].inline_style = Some(Box::new(fm_core::parse_style_string(
                "fill:#204060;stroke:#c02040;color:#080808;opacity:0.5",
            )));
            let config = crate::CanvasRenderConfig::default();
            let layout = fm_layout::layout_diagram_with_config(
                &ir,
                fm_layout::LayoutConfig {
                    font_metrics: Some(config.font_metrics()),
                    ..Default::default()
                },
            );
            let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            assert_eq!(
                plan.node_instances.len(),
                1,
                "{kind}: only Plain uses an SDF box"
            );
            assert_eq!(
                plan.mirror_header_instances.len(),
                1,
                "{kind}: only Plain has a mirrored box"
            );
            assert!(
                plan.node_instances
                    .iter()
                    .all(|node| node.node_index as usize != index)
            );
            assert!(
                !plan.node_fill_triangles.is_empty(),
                "{kind}: symbol fill missing"
            );
            assert!(
                !plan.node_border_segments.is_empty(),
                "{kind}: symbol outline missing"
            );
            assert!(plan.node_fill_triangles.iter().all(|triangle| {
                (triangle.color[0] - 32.0 / 255.0).abs() < 1e-6 && triangle.color[3] == 0.5
            }));
            assert!(plan.node_border_segments.iter().all(|segment| {
                (segment.color[0] - 192.0 / 255.0).abs() < 1e-6 && segment.color[3] == 0.5
            }));
            for (source, headers) in [
                (GpuTextSource::Node, layout.nodes.as_slice()),
                (
                    GpuTextSource::MirrorHeader,
                    layout.extensions.sequence_mirror_headers.as_slice(),
                ),
            ] {
                let header = headers
                    .iter()
                    .find(|node| node.node_index == index)
                    .unwrap();
                let kind = fm_layout::shapes::sequence_participant_kind(&ir, index).unwrap();
                let geometry =
                    fm_layout::shapes::sequence_participant_geometry(header.bounds, kind);
                let run = plan
                    .text_runs
                    .iter()
                    .find(|run| run.source == source && run.node_index as usize == index)
                    .expect("each header keeps its caption");
                assert_eq!(run.quad_count, 5, "Typed has five glyphs");
                let quads = &plan.text_quads
                    [run.first_quad as usize..(run.first_quad + run.quad_count) as usize];
                for quad in quads {
                    assert!(
                        quad.center[1] > geometry.symbol_bounds.y + geometry.symbol_bounds.height
                    );
                    assert!((quad.center[1] - geometry.label_bounds.center().y).abs() < 0.01);
                    assert!((quad.color[0] - 8.0 / 255.0).abs() < 1e-6 && quad.color[3] == 0.5);
                }
            }
        }
    }

    #[test]
    fn a_declared_fill_reaches_the_node_instance() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            inline_style: Some(Box::new(fm_core::parse_style_string("fill:#ff0000"))),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode::default());

        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.5);
        let styled = plan.node_instances.first().expect("a node instance");

        assert!(
            (styled.fill[0] - 1.0).abs() < 1e-4
                && styled.fill[1].abs() < 1e-4
                && styled.fill[2].abs() < 1e-4,
            "the declared fill never reached the instance: {:?}",
            styled.fill
        );
    }

    /// CONTROL: an unstyled node keeps the theme default, and the styling does not leak.
    #[test]
    fn an_unstyled_node_keeps_the_theme_default() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode {
            inline_style: Some(Box::new(fm_core::parse_style_string("fill:#ff0000"))),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode::default());

        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.5);
        let plain = plan.node_instances.get(1).expect("a second node instance");

        assert_eq!(
            plain.fill,
            super::DEFAULT_NODE_FILL_RGBA,
            "an unstyled node did not keep the theme fill"
        );
        assert_eq!(
            plain.stroke,
            super::DEFAULT_NODE_STROKE_RGBA,
            "an unstyled node did not keep the theme stroke"
        );
    }

    /// The atlas must be deterministic for a given diagram.
    ///
    /// UVs that reshuffle between two renders of the same document would make every golden or
    /// cross-render comparison meaningless, and the reshuffle would be invisible in a screenshot.
    #[test]
    fn the_glyph_atlas_is_deterministic_and_deduplicated() {
        let first = super::GlyphAtlasPlan::for_texts(["Alpha", "Beta"], 32);
        let second = super::GlyphAtlasPlan::for_texts(["Alpha", "Beta"], 32);
        assert_eq!(
            first, second,
            "the same input produced two different atlases"
        );

        // 'a' appears in both words and twice in "Alpha"; the atlas carries one cell for it.
        let distinct: std::collections::BTreeSet<char> =
            "AlphaBeta".chars().filter(|c| !c.is_control()).collect();
        assert_eq!(
            first.cells.len(),
            distinct.len(),
            "the atlas did not deduplicate glyphs: {:?}",
            first.cells
        );

        // Sorted, so `cell()` may binary search.
        let mut sorted = first.cells.clone();
        sorted.sort_by_key(|cell| cell.glyph);
        assert_eq!(first.cells, sorted, "cells are not sorted by glyph");
    }

    #[test]
    fn glyph_atlas_deduplicates_face_glyph_pairs_without_cross_product_cells() {
        let normal = super::GlyphFace::new("serif");
        let italic = super::GlyphFace {
            family: "monospace".into(),
            weight: "700".into(),
            style: "italic".into(),
        };
        let atlas = super::GlyphAtlasPlan::for_styled_texts(
            [
                (normal.clone(), "aa\n"),
                (italic.clone(), "a界"),
                (italic.clone(), "界"),
            ],
            32,
        );
        let reordered = super::GlyphAtlasPlan::for_styled_texts(
            [(italic.clone(), "界a"), (normal.clone(), "a")],
            32,
        );
        assert_eq!(atlas, reordered);
        assert_eq!(atlas.faces.len(), 2);
        assert_eq!(
            atlas.cells.len(),
            3,
            "only requested pairs consume atlas space"
        );
        let normal_id = atlas.face_index(&normal).unwrap();
        let italic_id = atlas.face_index(&italic).unwrap();
        assert_ne!(normal_id, italic_id);
        let normal_a = atlas.cell_for_face(normal_id, 'a').unwrap();
        let italic_a = atlas.cell_for_face(italic_id, 'a').unwrap();
        assert_ne!(normal_a.uv_min, italic_a.uv_min);
        assert!(atlas.cell_for_face(normal_id, '界').is_none());
        assert!(atlas.cell_for_face(italic_id, '界').is_some());
        assert!(atlas.cell_for_face(u32::MAX, 'a').is_none());
    }

    /// Every cell must be inside the texture and non-degenerate.
    #[test]
    fn glyph_cells_stay_inside_the_texture() {
        let atlas = super::GlyphAtlasPlan::for_texts(["Gamma", "Delta", "Epsilon"], 32);
        assert!(!atlas.cells.is_empty(), "no cells, so this proves nothing");
        for cell in &atlas.cells {
            assert!(
                cell.uv_min[0] >= 0.0
                    && cell.uv_min[1] >= 0.0
                    && cell.uv_max[0] <= 1.0 + 1e-6
                    && cell.uv_max[1] <= 1.0 + 1e-6,
                "cell for {:?} leaves the texture: {cell:?}",
                cell.glyph
            );
            assert!(
                cell.uv_max[0] > cell.uv_min[0] && cell.uv_max[1] > cell.uv_min[1],
                "cell for {:?} is degenerate: {cell:?}",
                cell.glyph
            );
        }
    }

    /// CONTROL: an empty diagram produces an empty atlas rather than a 1x1 texture of nothing.
    #[test]
    fn an_atlas_with_no_glyphs_is_empty() {
        let atlas = super::GlyphAtlasPlan::for_texts(std::iter::empty(), 32);
        assert!(atlas.cells.is_empty());
        assert_eq!(atlas.texture_px, [0, 0]);
        assert!(atlas.cell('a').is_none());
    }

    /// A label becomes one run whose quads carry that label's glyphs.
    #[test]
    fn a_node_label_becomes_one_run_of_glyph_quads() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.labels.push(fm_core::IrLabel {
            text: String::from("Alpha"),
            span: Span::default(),
        });
        ir.nodes.push(IrNode {
            label: Some(fm_core::IrLabelId(0)),
            ..IrNode::default()
        });
        ir.nodes.push(IrNode::default());

        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.5);

        assert_eq!(plan.text_runs.len(), 1, "one label should give one run");
        let run = plan.text_runs[0];
        assert_eq!(
            run.quad_count, 5,
            "Alpha has five glyphs; got {} quads",
            run.quad_count
        );
        assert_eq!(
            plan.text_quads.len(),
            usize::try_from(run.quad_count).unwrap_or(0),
            "quad buffer and run range disagree"
        );

        // Every quad's UV must be a real atlas cell, not a zeroed default.
        for quad in &plan.text_quads {
            assert!(
                quad.uv_max[0] > quad.uv_min[0],
                "a quad carries a degenerate UV: {quad:?}"
            );
        }

        // Centred on the node: the run's midpoint should sit at the node centre.
        let first = plan.text_quads.first().expect("a quad");
        let last = plan.text_quads.last().expect("a quad");
        let midpoint = (first.center[0] + last.center[0]) * 0.5;
        let node_center = 10.0 + (40.0 * 0.5);
        assert!(
            (midpoint - node_center).abs() < 1e-3,
            "the run is not centred on its node: midpoint {midpoint} vs {node_center}"
        );
    }

    /// CONTROL: an unlabelled node contributes no run.
    #[test]
    fn an_unlabelled_node_contributes_no_text() {
        let mut ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        ir.nodes.push(IrNode::default());
        ir.nodes.push(IrNode::default());

        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.5);

        assert!(
            plan.text_runs.is_empty() && plan.text_quads.is_empty(),
            "an unlabelled diagram produced text"
        );
    }

    /// A dotted arrow must carry its dash to the GPU.
    ///
    /// `-.->` and `-->` mean different things to a reader, so a dash dropped in the plan is a
    /// semantic loss, not a cosmetic one — the GPU would draw a solid line asserting a relationship
    /// the author did not write.
    #[test]
    fn a_dotted_arrow_carries_its_dash_pattern() {
        let ir = ir_with_edge_at_fixture_index(fm_core::ArrowType::DottedArrow);
        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);

        let segment = plan.edge_segments.first().expect("a segment");
        assert!(
            segment.dash[0] > 0.0 && segment.dash[1] > 0.0,
            "the dotted arrow reached the plan solid: {:?}",
            segment.dash
        );
    }

    /// CONTROL: a solid arrow carries NO dash.
    ///
    /// Without this, a bug that stamped the dotted pattern on everything would satisfy the test
    /// above and dot the entire diagram.
    #[test]
    fn a_solid_arrow_carries_no_dash() {
        let ir = ir_with_edge_at_fixture_index(fm_core::ArrowType::Arrow);
        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);

        let segment = plan.edge_segments.first().expect("a segment");
        assert_eq!(
            segment.dash,
            [0.0, 0.0],
            "a solid arrow acquired a dash pattern"
        );
    }

    #[test]
    fn gpu_declared_dashes_override_arrow_defaults_without_leaking() {
        for (declaration, expected) in [
            ("7 3", [7.0, 3.0]),
            ("3", [3.0, 3.0]),
            ("none", [0.0, 0.0]),
            ("0 0", [0.0, 0.0]),
            ("", [5.0, 5.0]),
            ("bad", [5.0, 5.0]),
            ("-3 2", [5.0, 5.0]),
            ("NaN 2", [5.0, 5.0]),
            ("Infinity 2", [5.0, 5.0]),
        ] {
            let ir = fm_parser::parse(&format!(
                "flowchart LR\n a -.-> b\n b -.-> c\n\
                 linkStyle 0 stroke-dasharray:{declaration}\n"
            ))
            .ir;
            assert_eq!(ir.edges.len(), 2);
            let plan = GpuRenderPlan::from_layout(&ir, &fm_layout::layout_diagram(&ir), 1.0);
            for (index, expected) in [(0, expected), (1, [5.0, 5.0])] {
                let segments: Vec<_> = plan
                    .edge_segments
                    .iter()
                    .filter(|segment| segment.edge_index == index)
                    .collect();
                assert!(!segments.is_empty());
                assert!(
                    segments.iter().all(|segment| segment.dash == expected),
                    "{declaration:?}: edge {index} lost its resolved dash {expected:?}"
                );
            }
        }
    }

    #[test]
    fn gpu_dash_masks_preserve_complete_patterns_through_curves_and_zero_intervals() {
        for pattern in [
            vec![4.0, 2.0, 1.0, 3.0],
            vec![4.0, 2.0, 1.0],
            vec![4.0, 0.0, 2.0, 3.0],
            vec![0.0, 2.0, 3.0, 1.0],
        ] {
            let declaration = pattern
                .iter()
                .map(f64::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let ir = fm_parser::parse(&format!(
                "flowchart LR\n a --> b\n linkStyle default stroke-dasharray:{declaration}\n"
            ))
            .ir;
            let mut layout = fm_layout::layout_diagram(&ir);
            layout.edges[0].points = [(0.0, 0.0), (40.0, 0.0), (40.0, 40.0), (100.0, 40.0)]
                .into_iter()
                .map(|(x, y)| LayoutPoint { x, y })
                .collect();
            let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
            let mut repeated = pattern.clone();
            if pattern.len() % 2 == 1 {
                repeated.extend_from_slice(&pattern);
            }
            let mask_count = repeated
                .iter()
                .step_by(2)
                .filter(|&&length| length > 0.0)
                .count();
            let period: f64 = repeated.iter().sum();
            assert!(
                plan.edge_segments.len() > mask_count,
                "fixture must cross a bend"
            );
            assert_eq!(plan.edge_segments.len() % mask_count, 0);
            let mut distance = 0.0_f64;
            for masks in plan.edge_segments.chunks_exact(mask_count) {
                let first = masks[0];
                assert!(
                    masks
                        .iter()
                        .all(|mask| mask.from == first.from && mask.to == first.to)
                );
                let length =
                    f64::from((first.to[0] - first.from[0]).hypot(first.to[1] - first.from[1]));
                for fraction in [0.13, 0.37, 0.61, 0.89] {
                    let local = length * fraction;
                    let mut phase = (distance + local).rem_euclid(period);
                    let mut expected = false;
                    for (index, &interval) in repeated.iter().enumerate() {
                        if phase < interval {
                            expected = index % 2 == 0;
                            break;
                        }
                        phase -= interval;
                    }
                    let visible_masks = masks
                        .iter()
                        .filter(|mask| {
                            let period = mask.dash[0] + mask.dash[1];
                            let phase = (local as f32 + mask.dash_phase).rem_euclid(period);
                            phase < mask.dash[0]
                        })
                        .count();
                    assert_eq!(
                        visible_masks,
                        usize::from(expected),
                        "{declaration}: phase {} painted {visible_masks} masks",
                        distance + local
                    );
                }
                distance += length;
            }
        }
    }

    #[test]
    fn gpu_zero_on_intervals_hide_only_the_line_and_tiny_dashes_have_bounded_geometry() {
        for declaration in ["0 4", "0 4 0 2"] {
            let ir = fm_parser::parse(&format!(
                "flowchart LR\n a --> b\n linkStyle 0 stroke-dasharray:{declaration}\n"
            ))
            .ir;
            let plan = GpuRenderPlan::from_layout(&ir, &fm_layout::layout_diagram(&ir), 1.0);
            assert!(plan.edge_segments.is_empty());
            assert_eq!(
                plan.arrowheads.len(),
                1,
                "markers stay solid even on dashed lines"
            );
        }
        let ir = fm_parser::parse(
            "flowchart LR\n a --> b\n\
             linkStyle 0 stroke-dasharray:0.000001 0 0.000002 0.000003\n",
        )
        .ir;
        let mut layout = fm_layout::layout_diagram(&ir);
        layout.edges[0].points = [
            LayoutPoint { x: 0.0, y: 0.0 },
            LayoutPoint { x: 1e6, y: 0.0 },
        ]
        .into_iter()
        .collect();
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(
            plan.edge_segments.len(),
            2,
            "geometry depends on intervals, not dash cycles"
        );
        assert!(plan.edge_segments.iter().all(|segment| {
            segment.dash.iter().all(|value| value.is_finite()) && segment.dash_phase.is_finite()
        }));
    }

    /// A declared `linkStyle` colour reaches both the segment AND its arrowhead.
    #[test]
    fn a_declared_link_colour_reaches_the_segment_and_its_head() {
        let mut ir = ir_with_edge_at_fixture_index(fm_core::ArrowType::Arrow);
        ir.style_refs.push(fm_core::IrStyleRef {
            target: fm_core::IrStyleTarget::Link(7),
            style: String::from("stroke:#ff0000"),
            span: Span::default(),
        });

        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);
        let segment = plan.edge_segments.first().expect("a segment");

        assert!(
            (segment.color[0] - 1.0).abs() < 1e-4
                && segment.color[1].abs() < 1e-4
                && segment.color[2].abs() < 1e-4,
            "the declared link colour never reached the segment: {:?}",
            segment.color
        );

        if let Some(head) = plan.arrowheads.first() {
            assert_eq!(
                head.color, segment.color,
                "the arrowhead kept a different colour from the line it terminates"
            );
        }
    }

    /// CONTROL: an unstyled edge keeps the theme stroke.
    #[test]
    fn an_unstyled_edge_keeps_the_theme_stroke() {
        let ir = ir_with_edge_at_fixture_index(fm_core::ArrowType::Arrow);
        let plan = GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);

        let segment = plan.edge_segments.first().expect("a segment");
        assert_eq!(
            segment.color,
            super::DEFAULT_EDGE_STROKE_RGBA,
            "an unstyled edge did not keep the theme stroke"
        );
    }

    /// Every shader the plan ships must declare attributes matching its instance struct.
    ///
    /// Same silent-drift risk as the shape switch: a WGSL location that does not match the Rust
    /// field order still compiles and simply reads the wrong bytes, so the picture is wrong rather
    /// than the build being broken.
    #[test]
    fn the_edge_shaders_declare_the_fields_the_buffers_carry() {
        assert!(
            super::EDGE_WGSL.contains("@location(3) color")
                && super::EDGE_WGSL.contains("@location(4) dash")
                && super::EDGE_WGSL.contains("@location(5) width"),
            "the edge shader attributes do not match GpuEdgeSegment's field order"
        );
        assert!(
            super::ARROWHEAD_WGSL.contains("@location(4) kind")
                && super::ARROWHEAD_WGSL.contains("@location(5) color")
                && super::ARROWHEAD_WGSL.contains("@location(6) fill"),
            "the marker shader does not read the kind and paints the instance carries"
        );
        assert!(
            super::EDGE_WGSL.contains("discard"),
            "the edge shader never discards, so the dash gap would render as a solid line"
        );
    }

    /// A declared `stroke-width` reaches the GPU instance, and an undeclared one gets the default.
    ///
    /// The ABI guard in `gpu_layout` proves the struct, the attribute table and the WGSL agree about
    /// where this field IS. It says nothing about whether anything ever puts a value there, which is
    /// the difference between a wired feature and a field of zeroes the shader faithfully reads.
    ///
    /// Parses REAL mermaid source rather than hand-building IR, for the reason this crate's
    /// dev-dependency note records: a hand-built fixture is how a kanban fix came to pass its own
    /// tests while being unreachable from parser output.
    #[test]
    fn a_declared_stroke_width_reaches_the_gpu_instance() {
        let declared = fm_parser::parse(
            "flowchart TD\n  a[A]\n  classDef thick stroke-width:6\n  class a thick\n",
        )
        .ir;
        let layout = fm_layout::layout_diagram(&declared);
        let plan = GpuRenderPlan::from_layout(&declared, &layout, 1.0);
        assert!(
            !plan.node_instances.is_empty(),
            "no instances, so this proves nothing"
        );
        assert!(
            plan.node_instances
                .iter()
                .any(|i| (i.stroke_width - 6.0).abs() < f32::EPSILON),
            "the declared width never reached an instance: {:?}",
            plan.node_instances
                .iter()
                .map(|i| i.stroke_width)
                .collect::<Vec<_>>()
        );

        // CONTROL: without a declaration the instance carries the theme default, NOT zero. A zero
        // would make the shader's smoothstep band collapse and the border vanish, which is the
        // silent-wrong-output failure this whole bead family is about.
        let plain = fm_parser::parse("flowchart TD\n  a[A]\n").ir;
        let plain_layout = fm_layout::layout_diagram(&plain);
        let plain_plan = GpuRenderPlan::from_layout(&plain, &plain_layout, 1.0);
        assert!(
            plain_plan
                .node_instances
                .iter()
                .all(|i| (i.stroke_width - super::DEFAULT_NODE_STROKE_WIDTH).abs() < f32::EPSILON),
            "an undeclared node did not get the default width: {:?}",
            plain_plan
                .node_instances
                .iter()
                .map(|i| i.stroke_width)
                .collect::<Vec<_>>()
        );
    }

    /// A declared label colour reaches the GPU text quads (bd-lvj3).
    ///
    /// `GpuTextQuad::color` existed and was filled with `DEFAULT_LABEL_RGBA` for every glyph, so the
    /// field looked wired from every angle an ABI or struct check can see. Only a test that asks
    /// what VALUE arrives can tell a resolved colour from a constant.
    #[test]
    fn a_declared_label_colour_reaches_the_gpu_text_quads() {
        let declared = fm_parser::parse("flowchart TD\n  a[Alpha]\n  style a color:#ff0000\n").ir;
        let layout = fm_layout::layout_diagram(&declared);
        let plan = GpuRenderPlan::from_layout(&declared, &layout, 1.0);

        assert!(
            !plan.text_quads.is_empty(),
            "no glyphs, so this proves nothing"
        );
        assert!(
            plan.text_quads
                .iter()
                .any(|q| q.color[0] > 0.9 && q.color[1] < 0.1 && q.color[2] < 0.1),
            "no glyph carries the declared red: {:?}",
            plan.text_quads
                .iter()
                .map(|q| q.color)
                .take(4)
                .collect::<Vec<_>>()
        );

        // CONTROL: an undeclared label keeps the theme default. Without this, returning red for
        // everything would satisfy the assertion above while repainting every label in every
        // diagram -- the same shape as the malformed-colour controls on the raster path.
        let plain = fm_parser::parse("flowchart TD\n  a[Alpha]\n").ir;
        let plain_layout = fm_layout::layout_diagram(&plain);
        let plain_plan = GpuRenderPlan::from_layout(&plain, &plain_layout, 1.0);
        assert!(
            plain_plan
                .text_quads
                .iter()
                .all(|q| q.color == super::DEFAULT_LABEL_RGBA),
            "an undeclared label did not keep the theme colour: {:?}",
            plain_plan
                .text_quads
                .iter()
                .map(|q| q.color)
                .take(4)
                .collect::<Vec<_>>()
        );
    }

    /// A declared `opacity` reaches the GPU instance alphas (bd-lvj3, bd-2u0.2).
    ///
    /// The alpha channel was never missing -- it arrived on the colour -- so the field looked
    /// populated. What was dropped is the separate `opacity` DECLARATION, which the Canvas2D pass
    /// applies with `globalAlpha` and the GPU pass ignored entirely.
    #[test]
    fn a_declared_opacity_reaches_the_gpu_instance() {
        let declared = fm_parser::parse("flowchart TD\n  a[A]\n  style a opacity:0.5\n").ir;
        let layout = fm_layout::layout_diagram(&declared);
        let plan = GpuRenderPlan::from_layout(&declared, &layout, 1.0);
        assert!(
            !plan.node_instances.is_empty(),
            "no instances, so this proves nothing"
        );
        assert!(
            plan.node_instances
                .iter()
                .any(|i| (i.fill[3] - 0.5).abs() < 0.01 && (i.stroke[3] - 0.5).abs() < 0.01),
            "the declared opacity reached neither alpha: {:?}",
            plan.node_instances
                .iter()
                .map(|i| (i.fill[3], i.stroke[3]))
                .collect::<Vec<_>>()
        );

        // CONTROL: an undeclared node stays fully opaque. Without this, multiplying by a stray 0.5
        // everywhere would satisfy the assertion above while fading every diagram -- and a uniform
        // fade is exactly the kind of wrong that looks like a theme choice rather than a defect.
        let plain = fm_parser::parse("flowchart TD\n  a[A]\n").ir;
        let plain_layout = fm_layout::layout_diagram(&plain);
        let plain_plan = GpuRenderPlan::from_layout(&plain, &plain_layout, 1.0);
        assert!(
            plain_plan
                .node_instances
                .iter()
                .all(|i| (i.fill[3] - 1.0).abs() < f32::EPSILON),
            "an undeclared node was faded: {:?}",
            plain_plan
                .node_instances
                .iter()
                .map(|i| i.fill[3])
                .collect::<Vec<_>>()
        );
    }

    fn assert_text_alpha(plan: &GpuRenderPlan, source: GpuTextSource, index: usize, expected: f32) {
        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == source && run.node_index as usize == index)
            .collect();
        assert!(!runs.is_empty(), "missing {source:?} text for {index}");
        for run in runs {
            let quads = &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize];
            assert!(!quads.is_empty());
            assert!(
                quads
                    .iter()
                    .all(|quad| (quad.color[3] - expected).abs() < 1e-6),
                "{source:?} {index}: expected alpha {expected}, got {:?}",
                quads.iter().map(|quad| quad.color[3]).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn gpu_authored_opacity_multiplies_paint_alpha_across_shapes_text_and_markers() {
        let ir = fm_parser::parse(
            "flowchart LR\n\
             subgraph faded[Faded group]\n a[Alpha]\n end\n\
             subgraph plain[Plain group]\n b[Beta]\n end\n\
             a -->|Faded edge| b\n\
             b --o|Circle edge| c[Gamma]\n\
             c -->|Hidden edge| d[Delta]\n\
             d -->|Plain edge| e[Epsilon]\n\
             classDef muted color:#ff000080,opacity:0.5\n class a muted\n\
             style faded color:#00ff0080,opacity:0.25\n\
             linkStyle default stroke:#11223380,color:#44556680\n\
             linkStyle 0 opacity:0.5,stroke-opacity:40%\n\
             linkStyle 1 opacity:0.25,stroke-opacity:0.5\n\
             linkStyle 2 opacity:0\n",
        )
        .ir;
        assert_eq!(ir.edges.len(), 4);
        let layout = fm_layout::layout_diagram(&ir);
        let scene = fm_layout::build_render_scene(&ir, &layout);
        let config = crate::CanvasRenderConfig {
            node_fill: "#77889980".to_owned(),
            label_color: "#55667780".to_owned(),
            ..Default::default()
        };
        let paint_alpha = 128.0 / 255.0;
        let node = |id: &str| ir.nodes.iter().position(|node| node.id == id).unwrap();
        let cluster = |id: &str| {
            ir.graph
                .subgraphs
                .iter()
                .find(|subgraph| subgraph.key == id)
                .unwrap()
                .cluster
                .unwrap()
                .0
        };
        for plan in [
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
        ] {
            assert_text_alpha(&plan, GpuTextSource::Node, node("a"), paint_alpha * 0.5);
            assert_text_alpha(&plan, GpuTextSource::Node, node("b"), paint_alpha);
            assert_text_alpha(
                &plan,
                GpuTextSource::Cluster,
                cluster("faded"),
                paint_alpha * 0.25,
            );
            assert_text_alpha(&plan, GpuTextSource::Cluster, cluster("plain"), paint_alpha);
            for (index, (opacity, stroke_opacity)) in
                [(0.5, 0.4), (0.25, 0.5), (0.0, 1.0), (1.0, 1.0)]
                    .into_iter()
                    .enumerate()
            {
                assert_text_alpha(&plan, GpuTextSource::Edge, index, paint_alpha * opacity);
                let expected = paint_alpha * opacity * stroke_opacity;
                let segments: Vec<_> = plan
                    .edge_segments
                    .iter()
                    .filter(|segment| segment.edge_index as usize == index)
                    .collect();
                assert!(!segments.is_empty(), "missing edge {index}");
                assert!(segments.iter().all(|segment| {
                    (segment.color[3] - expected).abs() < 1e-6
                        && (segment.color[0] - 17.0 / 255.0).abs() < 1e-6
                }));
                let markers: Vec<_> = plan
                    .arrowheads
                    .iter()
                    .filter(|marker| marker.edge_index as usize == index)
                    .collect();
                assert!(!markers.is_empty(), "missing marker {index}");
                for marker in markers {
                    assert!((marker.color[3] - expected).abs() < 1e-6);
                    assert!((marker.color[0] - 17.0 / 255.0).abs() < 1e-6);
                    assert!((marker.fill[3] - expected).abs() < 1e-6);
                    if index == 1 {
                        assert_eq!(marker.kind, super::GpuMarkerKind::Circle as u32);
                        assert_eq!(marker.fill, marker.color, "circle terminators are filled");
                    }
                }
            }
        }
    }

    #[test]
    fn gpu_css_opacity_keeps_node_and_cluster_text_in_sync() {
        for (declared, expected) in [
            ("0", 0.0),
            ("25%", 0.25),
            ("-0.5", 0.0),
            ("-25%", 0.0),
            ("2", 1.0),
            ("150%", 1.0),
            ("bad", 1.0),
            ("NaN", 1.0),
            ("inf", 1.0),
        ] {
            let ir = fm_parser::parse(&format!(
                "flowchart TD\n subgraph group[Group]\n a[Alpha]\n end\n\
                 style a opacity:{declared}\n style group opacity:{declared}\n"
            ))
            .ir;
            let plan = GpuRenderPlan::from_layout(&ir, &fm_layout::layout_diagram(&ir), 1.0);
            assert_text_alpha(&plan, GpuTextSource::Node, 0, expected);
            assert_text_alpha(&plan, GpuTextSource::Cluster, 0, expected);
            assert!((plan.node_instances[0].fill[3] - expected).abs() < 1e-6);
            assert!((plan.cluster_instances[0].fill[3] - expected).abs() < 1e-6);
        }
    }

    #[test]
    fn gpu_cardinality_labels_and_er_glyphs_inherit_their_edge_paint_and_opacity() {
        for source in [
            "classDiagram\n A \"1\" --> \"many\" B : owns\n",
            "erDiagram\n CUSTOMER ||--o{ ORDER : places\n",
        ] {
            let ir = fm_parser::parse(&format!(
                "{source}linkStyle 0 stroke:#ff000080,color:#0000ff80,opacity:0.25,stroke-opacity:50%\n"
            ))
            .ir;
            assert_eq!(ir.edges.len(), 1);
            let layout = fm_layout::layout_diagram(&ir);
            let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
            let alpha = (128.0 / 255.0) * 0.25;
            assert_text_alpha(&plan, GpuTextSource::Edge, 0, alpha);
            if ir.diagram_type == fm_core::DiagramType::Class {
                assert_text_alpha(&plan, GpuTextSource::EdgeSourceCardinality, 0, alpha);
                assert_text_alpha(&plan, GpuTextSource::EdgeTargetCardinality, 0, alpha);
            }
            let stroke_alpha = alpha * 0.5;
            assert!(!plan.edge_segments.is_empty());
            assert!(
                plan.edge_segments
                    .iter()
                    .all(|segment| segment.color == [1.0, 0.0, 0.0, stroke_alpha])
            );
            if ir.diagram_type == fm_core::DiagramType::Er {
                assert!(!plan.er_marker_segments.is_empty());
                assert!(plan.er_marker_segments.iter().all(|segment| {
                    segment.edge_index == 0
                        && segment.color == [1.0, 0.0, 0.0, stroke_alpha]
                        && segment.dash == [0.0, 0.0]
                }));
            }
        }
    }

    /// A declared font size sizes the GPU quads AND the glyph atlas (bd-eudpo).
    ///
    /// Resolved from the NODE, not from the layout text primitive: every `font_size` in
    /// `build_render_scene` is a hardcoded 14.0 or 12.0, so routing through the scene -- which is
    /// what this bead originally recommended -- would have delivered nothing at all.
    #[test]
    fn a_declared_font_size_sizes_the_quads_and_the_atlas() {
        let big = fm_parser::parse("flowchart TD\n  a[Alpha]\n  style a font-size:32px\n").ir;
        let big_plan = GpuRenderPlan::from_layout(&big, &fm_layout::layout_diagram(&big), 1.0);
        let plain = fm_parser::parse("flowchart TD\n  a[Alpha]\n").ir;
        let plain_plan =
            GpuRenderPlan::from_layout(&plain, &fm_layout::layout_diagram(&plain), 1.0);

        let big_h = big_plan
            .text_quads
            .first()
            .map(|q| q.half_extent[1])
            .unwrap_or(0.0);
        let plain_h = plain_plan
            .text_quads
            .first()
            .map(|q| q.half_extent[1])
            .unwrap_or(0.0);
        assert!(
            big_h > 0.0 && plain_h > 0.0,
            "no glyphs, so this proves nothing"
        );
        assert!(
            big_h > plain_h * 1.5,
            "a 32px declaration did not enlarge the quad: {big_h} vs default {plain_h}"
        );

        // ⚠️ THE GEOMETRY ALONE IS NOT THE FIX. Enlarged quads sampling a 32px cell would render
        // blurry -- right shape, soft raster, and it survives review because nothing is misplaced.
        // The atlas has to grow with the largest label.
        assert!(
            big_plan.glyph_atlas.cell_px > plain_plan.glyph_atlas.cell_px,
            "the atlas cell did not grow with the label: {} vs {}",
            big_plan.glyph_atlas.cell_px,
            plain_plan.glyph_atlas.cell_px
        );

        // CONTROL: an undeclared diagram keeps the default cell, so the atlas is not enlarged for
        // every diagram on the strength of one styled node.
        assert_eq!(plain_plan.glyph_atlas.cell_px, super::DEFAULT_GLYPH_CELL_PX);
    }

    /// Every per-node style resolver the raster path has must be CONSUMED by the GPU plan.
    ///
    /// This gate exists because the same defect happened five times, and each one was found by
    /// hand, months apart, by noticing a neighbouring field:
    ///
    ///   stroke width  a3157251   label colour  58564713   opacity  a2b268c5
    ///   font size     54d5f637   border dash   bd-l3nsf (open)
    ///
    /// Every one had the same shape: a resolver existed for the Canvas2D pass, `node_index` was
    /// already in scope where the GPU plan is built, and nothing called it. The field was often
    /// present and populated with a CONSTANT, so struct checks, the ABI guard and the compiler all
    /// passed. Only a test that asks what value ARRIVES catches it — and only per channel, which is
    /// why five separate tests exist and did not prevent the sixth.
    ///
    /// So this asks the structural question instead: does the GPU plan MENTION every resolver? It
    /// is a weaker claim than "uses it correctly" — mention is not use — but it is the claim that
    /// scales, and it fails the moment someone adds a sixth channel to the raster path alone.
    ///
    /// KNOWN GAPS ARE NAMED, NOT SILENT. `resolve_node_stroke_dasharray` is exempt with its bead
    /// id, because a dashed SDF border needs perimeter arc length the shader does not have. An
    /// Sequence activation bars reach the plan as rects (bd-adabx).
    ///
    /// First of the sixteen unplanned raster draw sources to be closed. A bar is a filled, stroked
    /// rect on a participant's lifeline, so it needs no new instance type and no new shader -- the
    /// same reuse the cluster containers made.
    ///
    /// The degenerate case is pinned alongside the real one because `draw_activation_bars` skips a
    /// zero-area bar, and a plan that emitted it would hand a consumer a rect that rasterises to
    /// nothing while still counting as an instance.
    #[test]
    fn activation_bars_reach_the_gpu_plan_as_rects() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut layout = test_layout();
        layout.extensions.activation_bars = vec![
            fm_layout::LayoutActivationBar {
                participant_index: 1,
                depth: 0,
                bounds: LayoutRect {
                    x: 40.0,
                    y: 10.0,
                    width: 8.0,
                    height: 60.0,
                },
            },
            // Zero height: drawn by nobody, so planned by nobody.
            fm_layout::LayoutActivationBar {
                participant_index: 1,
                depth: 1,
                bounds: LayoutRect {
                    x: 40.0,
                    y: 90.0,
                    width: 8.0,
                    height: 0.0,
                },
            },
        ];

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.25);

        assert_eq!(
            plan.activation_instances.len(),
            1,
            "the zero-height bar must be skipped the way the raster pass skips it"
        );
        let bar = plan.activation_instances[0];
        assert_eq!(bar.center, [44.0, 40.0], "centre of x40..48, y10..70");
        assert_eq!(bar.half_extent, [4.0, 30.0]);
        assert_eq!(bar.shape, super::GpuNodeShape::Rect as u32);
        assert_eq!(
            bar.node_index, 1,
            "node_index on a bar is the PARTICIPANT node it sits on"
        );
        assert_eq!(bar.fill, super::DEFAULT_NODE_FILL_RGBA);
        assert_eq!(bar.stroke, super::DEFAULT_NODE_STROKE_RGBA);
        assert_eq!(bar.stroke_width, super::DEFAULT_NODE_STROKE_WIDTH);

        // A diagram with no bars must not gain any: the plan is shared by every diagram type.
        let empty = super::GpuRenderPlan::from_layout(&ir, &test_layout(), 1.25);
        assert!(empty.activation_instances.is_empty());
    }

    /// A sequence foot row reaches the plan as a box AND a name (bd-adabx).
    ///
    /// The label is the half that can vanish silently, so it is asserted by CONTENT: the run must
    /// carry as many quads as the mirrored participant's label has glyphs, which fails both if the
    /// text never reached the atlas and if the wrong source was resolved. A foot row naming the
    /// wrong participant, or naming nothing, is a different diagram.
    #[test]
    fn a_sequence_foot_row_reaches_the_plan_as_a_box_and_a_name() {
        // THE PARTICIPANT MUST NOT BE ONE OF THE LAID-OUT NODES, or this test cannot see the
        // atlas half at all. The foot row resolves its name from the SAME ir node the node-label
        // pass draws, so a mirrored participant that is also a drawn node has its glyphs in the
        // atlas via that pass -- and the first version of this test passed with the foot-row atlas
        // feed DELETED. Node index 2 is referenced only by the header, so "Zephyr" reaches the
        // atlas only if this source feeds it.
        let mut ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        for id in ["a", "b"] {
            ir.nodes.push(fm_core::IrNode {
                id: id.into(),
                ..fm_core::IrNode::default()
            });
        }
        ir.nodes.push(fm_core::IrNode {
            id: "zeph".into(),
            ..fm_core::IrNode::default()
        });
        ir.labels.push(fm_core::IrLabel {
            text: "Zephyr".to_string(),
            span: Default::default(),
        });
        ir.nodes[2].label = Some(fm_core::IrLabelId(0));

        let mut layout = test_layout();
        layout.extensions.sequence_mirror_headers = vec![LayoutNodeBox {
            node_index: 2,
            node_id: String::from("zeph"),
            rank: 0,
            order: 0,
            span: Span::default(),
            bounds: LayoutRect {
                x: 20.0,
                y: 200.0,
                width: 60.0,
                height: 30.0,
            },
        }];

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.25);

        assert_eq!(plan.mirror_header_instances.len(), 1);
        let box_instance = plan.mirror_header_instances[0];
        assert_eq!(box_instance.center, [50.0, 215.0]);
        assert_eq!(box_instance.half_extent, [30.0, 15.0]);
        assert_eq!(box_instance.node_index, 2);

        let run = plan
            .text_runs
            .iter()
            .find(|run| run.source == super::GpuTextSource::MirrorHeader)
            .expect("the foot row must carry the participant's name");
        assert_eq!(
            run.quad_count, 6,
            "\"Zephyr\" is six glyphs -- a smaller count means the atlas never saw them"
        );
        assert_eq!(run.node_index, 2, "the run indexes the participant node");

        // Centred in the box, like the raster pass centres it. Measured as the ADVANCE SPAN's
        // midpoint rather than the mean of glyph centres -- see `run_span_midpoint`.
        let quads = &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize];
        let midpoint = run_span_midpoint(quads, "Zephyr", super::DEFAULT_FONT_SIZE_PX);
        assert!(
            (midpoint - 50.0).abs() < 0.01,
            "name not centred: {midpoint}"
        );
        assert!((quads[0].center[1] - 215.0).abs() < 0.01);
    }

    /// Sequence notes reach the plan as a box and a body (bd-adabx).
    ///
    /// Two details are pinned because both are easy to "improve" into a disagreement with the
    /// canvas: the border is 1.0 wide, NOT the node stroke width, and a zero-area note is still
    /// planned because `draw_sequence_notes` still draws one. The empty-TEXT note is the only case
    /// that pass skips, so it is the only case skipped here.
    ///
    /// The body text uses glyphs no other label in the fixture carries, so the atlas feed for this
    /// source is the only path to them -- the foot-row test taught that a shared path makes this
    /// assertion vacuous.
    #[test]
    fn sequence_notes_reach_the_plan_as_a_box_and_a_body() {
        let ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        let mut layout = test_layout();
        layout.extensions.sequence_notes = vec![
            fm_layout::LayoutSequenceNote {
                position: fm_core::NotePosition::Over,
                text: "Wq\nkj".to_string(),
                bounds: LayoutRect {
                    x: 100.0,
                    y: 50.0,
                    width: 80.0,
                    height: 40.0,
                },
            },
            fm_layout::LayoutSequenceNote {
                position: fm_core::NotePosition::Over,
                text: String::new(),
                bounds: LayoutRect {
                    x: 100.0,
                    y: 120.0,
                    width: 0.0,
                    height: 0.0,
                },
            },
        ];

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.25);

        assert_eq!(
            plan.sequence_note_instances.len(),
            2,
            "the zero-area note is still drawn by the raster pass, so it is still planned"
        );
        let note = plan.sequence_note_instances[0];
        assert_eq!(note.center, [140.0, 70.0]);
        assert_eq!(note.half_extent, [40.0, 20.0]);
        assert_eq!(
            note.stroke_width,
            super::SEQUENCE_NOTE_STROKE_WIDTH,
            "a note border is 1.0, not the node stroke width"
        );
        assert!(
            (note.stroke_width - super::DEFAULT_NODE_STROKE_WIDTH).abs() > f32::EPSILON,
            "this assertion is pointless if the two widths are ever made equal"
        );

        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == super::GpuTextSource::SequenceNote)
            .collect();
        assert_eq!(
            runs.len(),
            2,
            "each source line has a run; the empty note has none"
        );
        for (row, (run, first_glyph)) in runs.iter().zip(['W', 'k']).enumerate() {
            assert_eq!(run.quad_count, 2);
            assert_eq!(run.node_index, 0, "node_index indexes the notes");
            let first = &plan.text_quads[run.first_quad as usize];
            let left = first.center[0] - super::glyph_advance(first_glyph, 12.0) * 0.5;
            assert!((left - 112.0).abs() < 0.01);
            assert!((first.center[1] - (66.0 + row as f32 * 18.0)).abs() < 0.01);
            assert_eq!(first.half_extent, [6.0, 6.0]);
        }
    }

    /// Interaction interiors remain transparent; only their keyword tab is filled. Conditions
    /// and alternative captions retain separate rows and every divider keeps its layout position.
    #[test]
    fn sequence_fragments_reach_the_gpu_plan_as_dashed_frames_with_captions() {
        let source = "sequenceDiagram\n  Alice->>Bob: request\n  alt approved\n    Bob-->>Alice: yes\n  else rejected\n    Bob-->>Alice: no\n  end\n";
        let ir = fm_parser::parse(source).ir;
        let layout = fm_layout::layout_diagram(&ir);
        let fragment = layout
            .extensions
            .sequence_fragments
            .first()
            .expect("CONTROL FAILED: parsed alt fixture produced no interaction fragment");
        assert!(
            ir.sequence_meta
                .as_ref()
                .is_some_and(|meta| !meta.fragments[0].alternatives.is_empty()),
            "CONTROL FAILED: parsed alt fixture produced no alternative branch"
        );

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(plan.sequence_fragment_instances.len(), 1);
        let frame = plan.sequence_fragment_instances[0];
        let tab_width = 3.0 * super::DEFAULT_FONT_SIZE_PX * 0.5 + 12.0;
        let tab_height = super::DEFAULT_FONT_SIZE_PX + 8.0;
        assert_eq!(
            frame.center,
            [
                fragment.bounds.x + tab_width * 0.5,
                fragment.bounds.y + tab_height * 0.5,
            ]
        );
        assert_eq!(frame.half_extent, [tab_width * 0.5, tab_height * 0.5]);
        assert_eq!(frame.fill, super::DEFAULT_CLUSTER_FILL_RGBA);
        assert_eq!(frame.stroke, super::DEFAULT_NODE_STROKE_RGBA);
        assert_eq!(frame.stroke_width, super::SEQUENCE_FRAGMENT_STROKE_WIDTH);

        assert!(
            plan.sequence_fragment_border_segments.len() >= 5,
            "expected four perimeter sides plus an else divider, got {} segments",
            plan.sequence_fragment_border_segments.len()
        );
        for segment in &plan.sequence_fragment_border_segments {
            assert_eq!(segment.edge_index, super::NO_EDGE_INDEX);
            assert_eq!(segment.dash, super::SEQUENCE_FRAGMENT_BORDER_DASH);
            assert_eq!(segment.width, super::SEQUENCE_FRAGMENT_STROKE_WIDTH);
        }
        assert_eq!(
            plan.sequence_fragment_border_segments[0].from,
            [fragment.bounds.x, fragment.bounds.y]
        );
        assert_eq!(
            plan.sequence_fragment_border_segments[3].to,
            [fragment.bounds.x, fragment.bounds.y]
        );

        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == super::GpuTextSource::SequenceFragment)
            .collect();
        assert_eq!(
            runs.iter()
                .map(|run| text_for_run(&plan, run))
                .collect::<Vec<_>>(),
            ["alt", "[approved]", "[rejected]"]
        );
        assert!(runs.iter().all(|run| run.node_index == 0));
        let divider = plan.sequence_fragment_border_segments.last().unwrap();
        assert_eq!(divider.from[1], fragment.branch_tops[0]);
        assert_eq!(divider.to[1], fragment.branch_tops[0]);
        assert!(
            plan.glyph_atlas.cells.iter().any(|cell| cell.glyph == '['),
            "the fragment-only bracket never reached the atlas"
        );
    }

    #[test]
    fn sequence_gpu_wrapped_conditions_keep_every_measured_glyph_row() {
        let ir = fm_parser::parse(
            "sequenceDiagram\nparticipant A\nparticipant B\n\
             alt Continue processing every queued request until all observers have acknowledged the completed transaction and its durable retry history\n\
             Note left of A: Retain this annotation\n\
             else Preserve the full pending request while waiting for the remote participant to become available for another transaction attempt\n\
             end\nA->>B: Finished\n",
        ).ir;
        let config = crate::CanvasRenderConfig {
            font_size: 28.0,
            line_height: 1.6,
            ..Default::default()
        };
        let layout = fm_layout::layout_diagram_with_config(
            &ir,
            fm_layout::LayoutConfig {
                font_metrics: Some(config.font_metrics()),
                ..Default::default()
            },
        );
        let fragment = &layout.extensions.sequence_fragments[0];
        assert_eq!(fragment.captions.len(), 2);
        assert!(
            fragment
                .captions
                .iter()
                .all(|caption| caption.lines().count() > 1)
        );
        let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == GpuTextSource::SequenceFragment)
            .collect();
        assert_eq!(
            runs.len(),
            1 + fragment
                .captions
                .iter()
                .map(|caption| caption.lines().count())
                .sum::<usize>()
        );
        for caption in &fragment.captions {
            for (line, y) in caption.lines() {
                let matching: Vec<_> = runs
                    .iter()
                    .filter(|run| text_for_run(&plan, run) == line)
                    .collect();
                assert_eq!(matching.len(), 1, "missing or duplicated GPU row {line:?}");
                let run = matching[0];
                for quad in &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize] {
                    assert!((quad.center[1] - y).abs() < 0.01);
                    assert!((quad.half_extent[1] * 2.0 - caption.font_size).abs() < 0.01);
                    assert!(quad.center[1] - quad.half_extent[1] >= caption.bounds.y - 0.01);
                    assert!(
                        quad.center[1] + quad.half_extent[1]
                            <= caption.bounds.y + caption.bounds.height + 0.01
                    );
                }
            }
        }
        assert_eq!(
            plan.sequence_fragment_border_segments.last().unwrap().from[1],
            fragment.branch_tops[0]
        );
        let note = &layout.extensions.sequence_notes[0];
        assert!(
            fragment.bounds.x < note.bounds.x
                && fragment.bounds.x + fragment.bounds.width > note.bounds.x + note.bounds.width
        );
    }

    #[test]
    fn sequence_gpu_preserves_empty_branch_rows_captions_and_configured_furniture() {
        let config = crate::CanvasRenderConfig {
            font_size: 28.0,
            node_fill: "#102030".into(),
            node_stroke: "#405060".into(),
            cluster_fill: "#708090".into(),
            label_color: "#f0e0d0".into(),
            ..Default::default()
        };
        let metrics = config.font_metrics();
        for (keyword, alternative) in [("alt", "else"), ("par", "and"), ("critical", "option")] {
            let ir = fm_parser::parse(&format!(
                "sequenceDiagram\nparticipant A\nparticipant B\n{keyword} pending Ω\nNote over A,B: waiting\n{alternative} empty Ж\nend\n"
            ))
            .ir;
            let layout = fm_layout::layout_diagram_with_config(
                &ir,
                fm_layout::LayoutConfig {
                    font_metrics: Some(metrics.clone()),
                    ..Default::default()
                },
            );
            assert!(layout.edges.is_empty());
            let fragment = &layout.extensions.sequence_fragments[0];
            assert_eq!(fragment.branch_tops.len(), 1);
            let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            let runs: Vec<_> = plan
                .text_runs
                .iter()
                .filter(|run| run.source == GpuTextSource::SequenceFragment)
                .collect();
            assert_eq!(
                runs.iter()
                    .map(|run| text_for_run(&plan, run))
                    .collect::<Vec<_>>(),
                [keyword, "[pending Ω]", "[empty Ж]"]
            );
            assert_eq!(plan.sequence_fragment_border_segments.len(), 5);
            let divider = plan.sequence_fragment_border_segments.last().unwrap();
            assert_eq!(divider.from, [fragment.bounds.x, fragment.branch_tops[0]]);
            assert_eq!(
                divider.to,
                [
                    fragment.bounds.x + fragment.bounds.width,
                    fragment.branch_tops[0]
                ]
            );
            let alternative_quad = &plan.text_quads[runs[2].first_quad as usize];
            assert!(
                (alternative_quad.center[1] + alternative_quad.half_extent[1]
                    - (fragment.branch_tops[0] - 3.0))
                    .abs()
                    < 0.001,
                "alternative captions sit above their own reserved divider"
            );
            assert_eq!(
                plan.sequence_fragment_instances[0].fill,
                super::parse_paint_rgba(&config.cluster_fill).unwrap()
            );
            assert_eq!(
                plan.sequence_note_instances[0].fill,
                super::parse_paint_rgba(&config.node_fill).unwrap()
            );
            for run in runs {
                for quad in &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize] {
                    assert_eq!(
                        quad.color,
                        super::parse_paint_rgba(&config.label_color).unwrap()
                    );
                }
            }
        }
    }

    #[test]
    fn sequence_central_connections_keep_filled_geometry_paint_and_primary_arrows() {
        let mut ir = fm_parser::parse(
            "sequenceDiagram\nA()->>B: source\nB-->>()A: target\n\
             A()->>()B: both\nB()->>()B: self\n",
        )
        .ir;
        assert_eq!(ir.edges.len(), 4);
        for edge in &mut ir.edges {
            edge.inline_style = Some(Box::new(fm_core::IrInlineStyle::from_pairs([
                ("stroke".to_string(), "#264a6c80".to_string()),
                ("opacity".to_string(), "0.5".to_string()),
                ("stroke-opacity".to_string(), "40%".to_string()),
            ])));
        }
        let config = crate::CanvasRenderConfig {
            node_fill: "#ffffff".to_string(),
            ..Default::default()
        };
        let layout = fm_layout::layout_diagram(&ir);
        let scene = fm_layout::build_render_scene(&ir, &layout);
        let direct = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        let from_scene =
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config);
        assert_eq!(direct.arrowheads, from_scene.arrowheads);
        assert_eq!(
            direct.sequence_central_connection_start,
            from_scene.sequence_central_connection_start
        );

        let mut ordinary_ir = ir.clone();
        for edge in &mut ordinary_ir.edges {
            edge.extras_mut().sequence_central_connection = None;
        }
        let ordinary = GpuRenderPlan::from_layout_with_config(&ordinary_ir, &layout, &config);
        assert!(ordinary.sequence_central_connection_start.is_none());
        assert_eq!(ordinary.arrowheads.len(), 4);
        let start = direct.sequence_central_connection_start.unwrap();
        assert_eq!(start, ordinary.arrowheads.len());
        assert_eq!(&direct.arrowheads[..start], ordinary.arrowheads.as_slice());

        let edge = |index| {
            layout
                .edges
                .iter()
                .find(|edge| edge.edge_index == index)
                .unwrap()
        };
        let expected = [
            (0, edge(0).points[0]),
            (1, *edge(1).points.last().unwrap()),
            (2, edge(2).points[0]),
            (2, *edge(2).points.last().unwrap()),
            (3, edge(3).points[0]),
            (3, *edge(3).points.last().unwrap()),
        ];
        assert_eq!(direct.arrowheads.len() - start, expected.len());
        for (marker, (edge_index, point)) in direct.arrowheads[start..].iter().zip(expected) {
            assert_eq!(marker.kind, super::GpuMarkerKind::Circle as u32);
            assert_eq!(marker.edge_index, edge_index);
            assert_eq!(marker.position, [point.x, point.y]);
            assert_eq!(marker.size * 0.4, 5.0);
            assert_eq!(marker.fill, marker.color, "central connections are filled");
            for (actual, expected) in marker.color.iter().zip([
                38.0 / 255.0,
                74.0 / 255.0,
                108.0 / 255.0,
                (128.0 / 255.0) * 0.5 * 0.4,
            ]) {
                assert!((*actual - expected).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn sequence_central_connections_clear_numbers_and_skip_hidden_messages() {
        let mut ir = fm_parser::parse(
            "sequenceDiagram\nautonumber 4294967295 4294967295\n\
             A()->>()B: first\nB()->>()B: self\n",
        )
        .ir;
        let config = crate::CanvasRenderConfig {
            font_size: 42.0,
            font_family: "monospace".to_string(),
            ..Default::default()
        };
        let metrics = config.font_metrics();
        let mut layout = fm_layout::layout_diagram_with_config(
            &ir,
            fm_layout::LayoutConfig {
                font_metrics: Some(metrics.clone()),
                ..Default::default()
            },
        );
        let scene = fm_layout::build_render_scene_with_metrics(&ir, &layout, &metrics);
        for plan in [
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
        ] {
            let start = plan.sequence_central_connection_start.unwrap();
            assert_eq!(start, 2);
            assert_eq!(plan.arrowheads.len() - start, 4);
            assert_eq!(plan.sequence_number_instances.len(), 2);
            for (index, edge) in layout.edges.iter().enumerate() {
                let source = &plan.arrowheads[start + index * 2];
                let target = &plan.arrowheads[start + index * 2 + 1];
                let badge = plan
                    .sequence_number_instances
                    .iter()
                    .find(|badge| badge.node_index as usize == edge.edge_index)
                    .unwrap();
                let radius = source.size * 0.4;
                assert!(
                    source.position[0] - radius >= badge.center[0] + badge.half_extent[0] + 2.99
                );
                assert!(
                    source.position[0] + radius <= edge.points[1].x + 0.01,
                    "the source connection remains on the extended self-message shaft"
                );
                let endpoint = edge.points.last().unwrap();
                assert_eq!(target.position, [endpoint.x, endpoint.y]);
            }
            let numbers: Vec<_> = plan
                .text_runs
                .iter()
                .filter(|run| run.source == GpuTextSource::SequenceNumber)
                .map(|run| text_for_run(&plan, run))
                .collect();
            assert_eq!(numbers, ["4294967295", "8589934590"]);
        }

        ir.edges[1].arrow = fm_core::ArrowType::Invisible;
        layout
            .edges
            .iter_mut()
            .find(|edge| edge.edge_index == 0)
            .unwrap()
            .bundled = true;
        let scene = fm_layout::build_render_scene_with_metrics(&ir, &layout, &metrics);
        for plan in [
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config),
            GpuRenderPlan::from_layout_and_scene_with_config(&ir, &layout, &scene, &config),
        ] {
            assert!(plan.sequence_central_connection_start.is_none());
            assert!(plan.arrowheads.is_empty());
            assert!(plan.sequence_number_instances.is_empty());
        }
    }

    #[test]
    fn sequence_gpu_numbers_keep_exact_values_badges_and_existing_text_indices() {
        let ir = fm_parser::parse(
            "sequenceDiagram\nautonumber 10 5\nA->>B: first\nB->>B: self\n\
             autonumber off\nB-->>A: skipped\nautonumber 4294967295 4294967295\n\
             A->>B:\nB-->>A: last\n",
        )
        .ir;
        assert_eq!(ir.edges.len(), 5);
        let config = crate::CanvasRenderConfig {
            font_size: 42.0,
            font_family: "monospace".into(),
            edge_stroke: "#102030".into(),
            background: Some("#ffffff".into()),
            ..Default::default()
        };
        let metrics = config.font_metrics();
        let layout = fm_layout::layout_diagram_with_config(
            &ir,
            fm_layout::LayoutConfig {
                font_metrics: Some(metrics.clone()),
                ..Default::default()
            },
        );
        let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        assert_eq!(
            plan,
            GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
        );
        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == GpuTextSource::SequenceNumber)
            .collect();
        let expected = [(0, "10"), (1, "15"), (3, "4294967295"), (4, "8589934590")];
        assert_eq!(runs.len(), expected.len());
        assert_eq!(plan.sequence_number_instances.len(), expected.len());
        for ((run, badge), (edge_index, text)) in runs
            .iter()
            .zip(&plan.sequence_number_instances)
            .zip(expected)
        {
            assert_eq!(run.node_index as usize, edge_index);
            assert_eq!(text_for_run(&plan, run), text);
            assert!(run.first_quad as usize >= plan.sequence_number_quad_start);
            let edge = layout
                .edges
                .iter()
                .find(|edge| edge.edge_index == edge_index)
                .unwrap();
            let measured = fm_layout::LayoutSequenceNumber::for_edge(&ir, edge, &metrics).unwrap();
            assert!((badge.center[0] - edge.points[0].x).abs() < 0.001);
            assert!((badge.center[1] - edge.points[0].y).abs() < 0.001);
            assert_eq!(
                badge.half_extent,
                [measured.bounds.width * 0.5, measured.bounds.height * 0.5]
            );
            assert_eq!(badge.shape, GpuNodeShape::Capsule as u32);
            assert_eq!(
                badge.fill,
                super::parse_paint_rgba(&config.edge_stroke).unwrap()
            );
            assert_eq!(badge.node_index as usize, edge_index);
            assert!(badge.center[0] - badge.half_extent[0] >= plan.bounds.x - 0.001);
            assert!(
                badge.center[0] + badge.half_extent[0] <= plan.bounds.x + plan.bounds.width + 0.001
            );
            for quad in &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize] {
                assert_eq!(quad.color, [1.0; 4]);
                assert!((quad.center[1] - edge.points[0].y).abs() < 0.001);
                assert_eq!(quad.half_extent[1] * 2.0, measured.font_size);
            }
        }

        let mut unnumbered = ir.clone();
        let meta = unnumbered.sequence_meta.as_mut().unwrap();
        meta.autonumber = false;
        meta.autonumber_ranges.clear();
        let plain = GpuRenderPlan::from_layout_with_config(&unnumbered, &layout, &config);
        assert!(plain.sequence_number_instances.is_empty());
        assert_eq!(plain.sequence_number_quad_start, plain.text_quads.len());
        assert_eq!(plan.sequence_number_quad_start, plain.text_quads.len());
        assert_eq!(&plan.text_runs[..plain.text_runs.len()], plain.text_runs);
        for (actual, ordinary) in plan.text_quads.iter().zip(&plain.text_quads) {
            assert_eq!(actual.center, ordinary.center);
            assert_eq!(actual.half_extent, ordinary.half_extent);
            assert_eq!(actual.color, ordinary.color);
            assert_eq!(actual.run_index, ordinary.run_index);
        }
        for (actual, ordinary) in plan.text_runs.iter().zip(&plain.text_runs) {
            assert_eq!(text_for_run(&plan, actual), text_for_run(&plain, ordinary));
        }

        let mut hidden_ir = ir.clone();
        hidden_ir.edges[1].arrow = fm_core::ArrowType::Invisible;
        let mut hidden_layout = layout.clone();
        hidden_layout
            .edges
            .iter_mut()
            .find(|edge| edge.edge_index == 0)
            .unwrap()
            .bundled = true;
        let hidden = GpuRenderPlan::from_layout_with_config(&hidden_ir, &hidden_layout, &config);
        assert_eq!(
            hidden
                .sequence_number_instances
                .iter()
                .map(|badge| badge.node_index)
                .collect::<Vec<_>>(),
            [3, 4],
            "invisible or bundled messages must not leave orphan number badges"
        );
    }

    #[test]
    fn sequence_gpu_branch_dividers_support_external_layouts_without_reserved_rows() {
        let ir = fm_parser::parse(
            "sequenceDiagram\nalt accepted\nA->>B: yes\nelse rejected\nB-->>A: no\nend\n",
        )
        .ir;
        let mut layout = fm_layout::layout_diagram(&ir);
        layout.extensions.sequence_fragments[0].branch_tops.clear();
        let fragment = &layout.extensions.sequence_fragments[0];
        let first_y = layout
            .edges
            .iter()
            .find(|edge| edge.edge_index == 0)
            .unwrap()
            .points[0]
            .y;
        let next_y = layout
            .edges
            .iter()
            .find(|edge| edge.edge_index == 1)
            .unwrap()
            .points[0]
            .y;
        let expected_y = next_y - (first_y - fragment.bounds.y);
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        let divider = plan.sequence_fragment_border_segments.last().unwrap();
        assert_eq!(divider.from[1], expected_y);
        assert_eq!(divider.to[1], expected_y);
        assert!(plan.text_runs.iter().any(|run| {
            run.source == GpuTextSource::SequenceFragment
                && text_for_run(&plan, run) == "[rejected]"
        }));
    }

    /// Negative arm for fragment planning: an ordinary sequence must not acquire a synthetic
    /// frame, border batch, or caption. This fails a naive implementation that emits a default
    /// rectangle for every sequence diagram rather than only parsed fragment geometry.
    #[test]
    fn plain_sequences_do_not_gain_synthetic_gpu_fragment_geometry() {
        let ir = fm_parser::parse("sequenceDiagram\n  Alice->>Bob: request\n").ir;
        let layout = fm_layout::layout_diagram(&ir);
        assert!(
            layout.extensions.sequence_fragments.is_empty(),
            "CONTROL FAILED: the plain sequence unexpectedly has a fragment"
        );

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert!(plan.sequence_fragment_instances.is_empty());
        assert!(plan.sequence_fragment_border_segments.is_empty());
        assert!(
            !plan
                .text_runs
                .iter()
                .any(|run| run.source == super::GpuTextSource::SequenceFragment),
            "a plain sequence gained a synthetic fragment caption"
        );
    }

    /// State notes reach the GPU plan with the same source, bounds, leader and text the SVG
    /// backend renders (bd-adabx).
    ///
    /// This is deliberately a parsed multi-line state diagram, not a hand-built extension. The
    /// state-note source was parsed and rendered by SVG before the GPU plan existed; a synthetic
    /// layout could prove a buffer accepts data while missing the public path that supplies it.
    #[test]
    fn state_note_gpu_plan_matches_svg_backend_for_the_same_ir() {
        let source = "stateDiagram-v2\n  [*] --> Idle\n  Idle --> Running\n  note right of Idle\n    Zephyr line\n    Quokka line\n  end note\n";
        let ir = fm_parser::parse(source).ir;
        let layout = fm_layout::layout_diagram(&ir);
        let note = layout
            .extensions
            .state_notes
            .first()
            .expect("CONTROL FAILED: the parsed fixture produced no state note");
        assert!(
            note.text.contains('\n'),
            "CONTROL FAILED: expected a multi-line note"
        );

        // Golden reference from the SVG backend, over the exact same parsed IR and layout. These
        // classes identify the three state-note draw products rather than matching an incidental
        // SVG byte count, and both source lines prove SVG did not collapse the note to one line.
        let svg = fm_render_svg::render_svg_with_layout(
            &ir,
            &layout,
            &fm_render_svg::SvgRenderConfig::default(),
        );
        for expected in [
            "fm-state-note-leader",
            "fm-state-note\"",
            "fm-state-note-text",
            "Zephyr line",
            "Quokka line",
        ] {
            assert!(
                svg.contains(expected),
                "SVG golden reference omitted {expected:?}:\n{svg}"
            );
        }

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(plan.state_note_leader_segments.len(), 1);
        assert_eq!(plan.state_note_instances.len(), 1);

        let leader = plan.state_note_leader_segments[0];
        assert_eq!(leader.from, [note.leader_start.x, note.leader_start.y]);
        assert_eq!(leader.to, [note.leader_end.x, note.leader_end.y]);
        assert_eq!(leader.edge_index, super::NO_EDGE_INDEX);
        assert_eq!(leader.color, super::DEFAULT_EDGE_STROKE_RGBA);
        assert_eq!(leader.width, super::STATE_NOTE_STROKE_WIDTH);

        let note_instance = plan.state_note_instances[0];
        assert_eq!(
            note_instance.center,
            [
                note.bounds.x + (note.bounds.width * 0.5),
                note.bounds.y + (note.bounds.height * 0.5),
            ]
        );
        assert_eq!(
            note_instance.half_extent,
            [note.bounds.width * 0.5, note.bounds.height * 0.5]
        );
        assert_eq!(
            note_instance.node_index, 0,
            "index must identify the note, not Idle"
        );
        assert_eq!(note_instance.stroke_width, super::STATE_NOTE_STROKE_WIDTH);

        let runs: Vec<_> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == super::GpuTextSource::StateNote)
            .collect();
        assert_eq!(runs.len(), 2, "each SVG line needs its own GPU text run");
        assert!(runs.iter().all(|run| run.node_index == 0));
        assert_eq!(
            runs[0].quad_count, 11,
            "Zephyr line is eleven visible glyphs"
        );
        assert_eq!(
            runs[1].quad_count, 11,
            "Quokka line is eleven visible glyphs"
        );

        let first_line =
            &plan.text_quads[runs[0].first_quad as usize..][..runs[0].quad_count as usize];
        let second_line =
            &plan.text_quads[runs[1].first_quad as usize..][..runs[1].quad_count as usize];
        // Half of the FIRST GLYPH's own advance past the anchor, not half a flat average
        // (bd-2u0.2): the pen starts at the anchor and each quad is centred on its own advance.
        let expected_first_x = note.bounds.x
            + 10.0
            + (super::glyph_advance('Z', super::STATE_NOTE_FONT_SIZE_PX) * 0.5);
        let expected_first_y = note.bounds.y + 8.0 + (super::STATE_NOTE_FONT_SIZE_PX * 0.5);
        assert!((first_line[0].center[0] - expected_first_x).abs() < 0.01);
        assert!((first_line[0].center[1] - expected_first_y).abs() < 0.01);
        assert!(
            (second_line[0].center[1] - first_line[0].center[1] - super::STATE_NOTE_LINE_HEIGHT)
                .abs()
                < 0.01,
            "state-note lines must keep the SVG/canvas 16.8px spacing"
        );
    }

    #[test]
    fn gantt_gpu_plan_draws_status_milestones_progress_and_outside_labels() {
        let mut ir = fm_parser::parse(
            "gantt\n dateFormat YYYY-MM-DD\n section Delivery\n\
             Design :crit, done, design, 2026-02-06, 5d, 50%\n\
             Build :active, build, after design, 3d, 25%\n\
             Release :milestone, release, after build, 0d, 80%\n\
             Verification with a deliberately long name :verify, after build, 1d\n",
        )
        .ir;
        let tasks = &ir.gantt_meta.as_ref().unwrap().tasks;
        let [design, build, milestone, verify] = tasks.as_slice() else {
            panic!("expected four parsed tasks");
        };
        let [design, build, milestone, verify] =
            [design, build, milestone, verify].map(|t| t.node.0);
        // Authored channel and element opacity affect distinct layers. The bar can be
        // transparent while its progress remains visible, as with a Canvas clip mask.
        ir.nodes[build].inline_style = Some(Box::new(fm_core::parse_style_string(
            "fill:#123456;fill-opacity:0;stroke:#abcdef;stroke-width:4px;opacity:0.5",
        )));
        let mut layout = fm_layout::layout_diagram(&ir);
        layout.nodes.reverse();
        let config = crate::CanvasRenderConfig::default();
        let plan = super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        let bounds = |index| {
            layout
                .nodes
                .iter()
                .find(|n| n.node_index == index)
                .unwrap()
                .bounds
        };
        for (index, paint) in [
            (design, "#86efac"),
            (milestone, "#c4b5fd"),
            (verify, "#93c5fd"),
        ] {
            let color = super::parse_paint_rgba(paint).unwrap();
            assert!(plan.node_fill_triangles.iter().any(|t| t.color == color));
            assert!(
                plan.node_border_segments
                    .iter()
                    .any(|s| s.edge_index == index as u32)
            );
        }
        let critical = super::parse_paint_rgba("#dc2626").unwrap();
        assert!(
            plan.node_border_segments.iter().any(|s| {
                s.edge_index == design as u32 && s.width == 2.0 && s.color == critical
            })
        );
        let marker = bounds(milestone);
        let r = marker.width.min(marker.height) * 0.4;
        let c = marker.center();
        let sides: Vec<_> = plan
            .node_border_segments
            .iter()
            .filter(|s| s.edge_index == milestone as u32)
            .collect();
        assert_eq!(sides.len(), 4);
        for expected in [
            [c.x - r, c.y],
            [c.x + r, c.y],
            [c.x, c.y - r],
            [c.x, c.y + r],
        ] {
            assert!(sides.iter().any(|s| (s.from[0] - expected[0]).abs() < 0.001
                && (s.from[1] - expected[1]).abs() < 0.001));
        }
        let progress_rgb = super::parse_paint_rgba("#0f172a").unwrap();
        for (index, fraction, alpha) in [
            (design, 0.5, 0.22),
            (build, 0.25, 0.11),
            (milestone, 0.0, 0.0),
        ] {
            let bar = bounds(index);
            let mut right = f32::NEG_INFINITY;
            for t in &plan.node_fill_triangles {
                if t.color[..3] == progress_rgb[..3]
                    && t.a[1] >= bar.y
                    && t.a[1] <= bar.y + bar.height
                {
                    assert!((t.color[3] - alpha).abs() < 1e-6);
                    right = right.max(t.a[0]).max(t.b[0]).max(t.c[0]);
                }
            }
            if index == milestone {
                assert_eq!(right, f32::NEG_INFINITY);
            } else {
                assert!((right - (bar.x + bar.width * fraction)).abs() < 0.001);
            }
        }

        let label = layout
            .extensions
            .gantt_task_labels
            .iter()
            .find(|p| p.node_index == verify)
            .unwrap();
        let run = plan
            .text_runs
            .iter()
            .find(|r| r.source == super::GpuTextSource::Node && r.node_index == verify as u32)
            .unwrap();
        let first = plan.text_quads[run.first_quad as usize];
        let end = plan.text_quads[(run.first_quad + run.quad_count - 1) as usize];
        let metrics = config.font_metrics();
        match label.placement {
            fm_layout::GanttLabelPlacement::OutsideLeft => {
                assert!((end.center[0] + metrics.estimate_width("e") * 0.5 - label.x).abs() < 0.01);
            }
            fm_layout::GanttLabelPlacement::OutsideRight => {
                assert!(
                    (first.center[0] - metrics.estimate_width("V") * 0.5 - label.x).abs() < 0.01
                );
            }
            fm_layout::GanttLabelPlacement::Inside => {
                panic!("expected a short bar and external caption")
            }
        }
    }

    /// Gantt and xychart ticks reach the GPU plan with the same extension-backed products the SVG
    /// backend renders (bd-adabx).
    #[test]
    fn axis_tick_gpu_plan_matches_svg_backend_for_the_same_ir() {
        let ir = fm_parser::parse(include_str!(
            "../../fm-cli/tests/fixtures/frankentui_conformance/gantt_project.mmd"
        ))
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        let ticks: Vec<_> = layout
            .extensions
            .axis_ticks
            .iter()
            .enumerate()
            .filter(|(_, tick)| !tick.label.is_empty())
            .collect();
        assert!(
            !ticks.is_empty(),
            "CONTROL FAILED: divergent gantt fixture produced no labelled axis ticks"
        );

        let svg = fm_render_svg::render_svg_with_layout(
            &ir,
            &layout,
            &fm_render_svg::SvgRenderConfig::default(),
        );
        assert!(
            svg.contains("fm-axis-tick"),
            "SVG reference omitted the axis tick group:\n{svg}"
        );
        for (_, tick) in &ticks {
            assert!(
                svg.contains(&format!("fm-axis-tick-label\">{}<", tick.label)),
                "SVG reference omitted the tick label {:?}:\n{svg}",
                tick.label
            );
        }

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(plan.axis_tick_segments.len(), ticks.len());
        assert_eq!(layout.extensions.gantt_axis_rows.len(), 1);
        let expected_y = layout.extensions.gantt_axis_rows[0].y;
        let metrics = crate::CanvasRenderConfig::default().font_metrics();
        let label_rows = fm_layout::gantt_axis_label_rows(&layout, &metrics);
        for ((tick_index, tick), segment) in ticks.iter().zip(&plan.axis_tick_segments) {
            assert_eq!(segment.from, [tick.position, expected_y + 4.0]);
            assert_eq!(segment.to, [tick.position, expected_y + 16.0]);
            assert_eq!(segment.edge_index, super::NO_EDGE_INDEX);
            assert_eq!(segment.color, super::DEFAULT_EDGE_STROKE_RGBA);
            assert_eq!(segment.width, super::AXIS_TICK_STROKE_WIDTH);

            let run = plan
                .text_runs
                .iter()
                .find(|run| {
                    run.source == super::GpuTextSource::AxisTick
                        && run.node_index == u32::try_from(*tick_index).unwrap_or(u32::MAX)
                })
                .expect("each planned tick line must keep its SVG label");
            assert!(
                run.quad_count > 0,
                "tick {:?} emitted no text quads",
                tick.label
            );
            let first_quad = &plan.text_quads[run.first_quad as usize];
            assert!(
                (first_quad.center[0]
                    - (tick.position
                        + 3.0
                        + (super::glyph_advance(
                            tick.label.chars().next().expect("tick label has a glyph"),
                            super::AXIS_TICK_FONT_SIZE_PX,
                        ) * 0.5)))
                    .abs()
                    < 0.01
            );
            let baseline = first_quad.center[1]
                + (super::GLYPH_BASELINE_RATIO - 0.5) * super::AXIS_TICK_FONT_SIZE_PX;
            let label_y = fm_layout::gantt_axis_label_baseline(
                layout.extensions.gantt_axis_rows[0],
                label_rows[*tick_index],
                &metrics,
            );
            assert!((baseline - label_y).abs() < 0.01);
        }
    }

    #[test]
    fn timeline_section_captions_are_drawn_once_per_section_across_graphical_backends() {
        let ir = fm_parser::parse(concat!(
            "timeline\n",
            "  section Discovery\n",
            "    Q1 : Research\n",
            "  section Delivery\n",
            "    Q2 : Ship\n",
            "  section Discovery\n",
            "    Q3 : Learn\n",
        ))
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        assert_eq!(layout.clusters.len(), 3);
        assert_eq!(
            layout
                .extensions
                .bands
                .iter()
                .map(|band| band.label.as_str())
                .collect::<Vec<_>>(),
            ["Discovery", "Delivery", "Discovery"],
            "terminal consumers must retain every authored band caption"
        );

        let plan = super::GpuRenderPlan::from_layout_with_config(
            &ir,
            &layout,
            &crate::CanvasRenderConfig::default(),
        );
        assert!(
            plan.band_section_instances.is_empty(),
            "the section clusters already supply these exact backgrounds"
        );
        assert!(
            !plan
                .text_runs
                .iter()
                .any(|run| run.source == super::GpuTextSource::Band)
        );
        for index in 0..3 {
            assert_eq!(
                plan.text_runs
                    .iter()
                    .filter(|run| run.source == super::GpuTextSource::Cluster
                        && run.node_index == index)
                    .count(),
                1,
                "each section needs its own heading, including repeated captions"
            );
        }

        for backend in [
            fm_render_svg::SvgBackend::LegacyLayout,
            fm_render_svg::SvgBackend::Scene,
        ] {
            let svg = fm_render_svg::render_svg_with_layout(
                &ir,
                &layout,
                &fm_render_svg::SvgRenderConfig {
                    backend,
                    ..Default::default()
                },
            );
            for (caption, expected) in [("Discovery", 2), ("Delivery", 1)] {
                assert_eq!(
                    svg.matches(&format!(">{caption}</text>")).count(),
                    expected,
                    "{backend:?}: a section caption was lost or painted twice"
                );
            }
        }

        let scene = fm_layout::build_render_scene(&ir, &layout);
        for use_scene in [false, true] {
            let mut context = crate::MockCanvas2dContext::new(1200.0, 900.0);
            let mut renderer = crate::Canvas2dRenderer::new(crate::CanvasRenderConfig::default());
            if use_scene {
                renderer.render_scene(&scene, &mut context);
            } else {
                renderer.render(&layout, &ir, &mut context);
            }
            for (caption, expected) in [("Discovery", 2), ("Delivery", 1)] {
                assert_eq!(context.operations().iter().filter(|operation|
                    matches!(operation, crate::DrawOperation::FillText(text, ..) if text == caption)
                ).count(), expected, "scene={use_scene}: a section caption was lost or painted twice");
            }
            if !use_scene {
                let operations = context.operations();
                let first_caption = operations
                    .iter()
                    .position(|operation| {
                        matches!(operation, crate::DrawOperation::FillText(text, ..)
                            if text == "Discovery" || text == "Delivery")
                    })
                    .expect("timeline section caption");
                let last_cluster_fill = operations
                    .iter()
                    .enumerate()
                    .filter_map(|(index, operation)| {
                        matches!(operation, crate::DrawOperation::Fill).then_some(index)
                    })
                    .nth(layout.clusters.len() - 1)
                    .expect("cluster backgrounds");
                assert!(
                    last_cluster_fill < first_caption,
                    "section backgrounds must precede their visible captions"
                );
            }
        }
    }

    /// Every Canvas2D band kind reaches a GPU primitive while the SVG arm renders the same parsed
    /// corpus IR/layout (bd-adabx).
    #[test]
    fn layout_band_gpu_plan_matches_svg_backend_for_the_same_ir() {
        let cases = [
            (
                include_str!(
                    "../../fm-cli/tests/fixtures/frankentui_conformance/gantt_project.mmd"
                ),
                "fm-gantt-section-bg",
                fm_layout::LayoutBandKind::Section,
                true,
            ),
            (
                include_str!("../../fm-cli/tests/fixtures/frankentui_conformance/journey_user.mmd"),
                "fm-band-lane",
                fm_layout::LayoutBandKind::Lane,
                false,
            ),
            (
                include_str!("../../fm-cli/tests/fixtures/frankentui_conformance/sankey_links.mmd"),
                "fm-band-column",
                fm_layout::LayoutBandKind::Column,
                false,
            ),
            (
                include_str!(
                    "../../fm-cli/tests/fixtures/frankentui_conformance/gitgraph_basic.mmd"
                ),
                "fm-band-lane",
                fm_layout::LayoutBandKind::Lane,
                true,
            ),
            (
                include_str!(
                    "../../fm-cli/tests/fixtures/frankentui_conformance/sequence_basic.mmd"
                ),
                "fm-band-lane",
                fm_layout::LayoutBandKind::Lane,
                false,
            ),
        ];

        for (source, svg_class, kind, band_has_caption) in cases {
            let ir = fm_parser::parse(source).ir;
            let layout = fm_layout::layout_diagram(&ir);
            let bands: Vec<_> = layout
                .extensions
                .bands
                .iter()
                .enumerate()
                .filter(|(_, band)| band.kind == kind)
                .collect();
            assert!(
                !bands.is_empty(),
                "CONTROL FAILED: fixture for {kind:?} produced no matching layout band"
            );
            if band_has_caption {
                assert!(
                    bands.iter().any(|(_, band)| !band.label.is_empty()),
                    "CONTROL FAILED: captioned-band fixture has no declared caption"
                );
            }

            let svg = fm_render_svg::render_svg_with_layout(
                &ir,
                &layout,
                &fm_render_svg::SvgRenderConfig::default(),
            );
            assert!(
                svg.contains(svg_class),
                "SVG reference omitted {svg_class} for {kind:?}:\n{svg}"
            );

            let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
            match kind {
                fm_layout::LayoutBandKind::Lane
                    if ir.diagram_type == fm_core::DiagramType::Sequence =>
                {
                    assert_eq!(plan.band_lane_segments.len(), bands.len());
                    for ((_, band), segment) in bands.iter().zip(&plan.band_lane_segments) {
                        let center_x = band.bounds.x + (band.bounds.width * 0.5);
                        assert_eq!(segment.from, [center_x, band.bounds.y]);
                        assert_eq!(segment.to, [center_x, band.bounds.y + band.bounds.height]);
                        assert_eq!(segment.dash, super::BAND_LANE_DASH);
                    }
                }
                _ => {
                    assert_eq!(plan.band_section_instances.len(), bands.len());
                    for ((band_index, band), instance) in
                        bands.iter().zip(&plan.band_section_instances)
                    {
                        assert_eq!(
                            instance.center,
                            [
                                band.bounds.x + (band.bounds.width * 0.5),
                                band.bounds.y + (band.bounds.height * 0.5),
                            ]
                        );
                        assert_eq!(
                            instance.node_index,
                            u32::try_from(*band_index).unwrap_or(u32::MAX)
                        );
                        let expected_fill = if ir.diagram_type == fm_core::DiagramType::Gantt
                            && !band_index.is_multiple_of(2)
                        {
                            super::DEFAULT_NODE_FILL_RGBA
                        } else {
                            super::BAND_SECTION_FILL_RGBA
                        };
                        assert_eq!(instance.fill, expected_fill);
                        assert_eq!(instance.stroke, super::BAND_SECTION_STROKE_RGBA);
                        assert_eq!(instance.shape, super::GpuNodeShape::RoundedRect as u32);
                    }
                    assert!(plan.band_lane_segments.is_empty());
                    assert!(plan.band_column_segments.is_empty());
                }
            }

            for (band_index, band) in bands {
                let has_label = plan.text_runs.iter().any(|run| {
                    run.source == super::GpuTextSource::Band
                        && run.node_index == u32::try_from(band_index).unwrap_or(u32::MAX)
                });
                assert_eq!(
                    has_label,
                    band_has_caption && !band.label.is_empty(),
                    "band label selection drifted for {:?} {kind:?}",
                    ir.diagram_type
                );
            }
            if ir.diagram_type == fm_core::DiagramType::Journey {
                // Journey task lanes repeat their section name in metadata, but the section
                // heading must be drawn exactly once. Check all three surfaces retain it;
                // merely suppressing every lane label would not prove the caption survived.
                let mut context = crate::MockCanvas2dContext::new(1200.0, 900.0);
                crate::Canvas2dRenderer::new(crate::CanvasRenderConfig::default()).render(
                    &layout,
                    &ir,
                    &mut context,
                );
                for (cluster_index, caption) in ["Go to work", "At work"].into_iter().enumerate() {
                    assert_eq!(
                        plan.text_runs
                            .iter()
                            .filter(|run| run.source == super::GpuTextSource::Cluster
                                && run.node_index
                                    == u32::try_from(cluster_index).unwrap_or(u32::MAX))
                            .count(),
                        1,
                        "GPU must retain one section heading for {caption}"
                    );
                    assert_eq!(
                        context
                            .operations()
                            .iter()
                            .filter(|operation| {
                                matches!(operation, crate::DrawOperation::FillText(text, ..)
                                if text == caption)
                            })
                            .count(),
                        1,
                        "Canvas must retain one section heading for {caption}"
                    );
                    assert_eq!(
                        svg.matches(&format!(">{caption}</text>")).count(),
                        1,
                        "SVG must retain one section heading for {caption}"
                    );
                }
            }
            if let Some(journey) = &layout.extensions.journey {
                assert!(
                    !journey.legend.is_empty(),
                    "Journey actors need their shared legend"
                );
                for (index, row) in journey.legend.iter().enumerate() {
                    let run = plan
                        .text_runs
                        .iter()
                        .find(|run| {
                            run.source == super::GpuTextSource::JourneyLegend
                                && run.node_index == index as u32
                        })
                        .expect("each shared legend row reaches the GPU plan");
                    assert_eq!(
                        run.quad_count as usize,
                        row.text.chars().filter(|c| !c.is_control()).count()
                    );
                    assert!(svg.contains(&fm_render_svg::escape_xml_text(&row.text)));
                }
            }
        }
    }

    #[test]
    fn packet_continuation_gpu_plan_matches_svg_backend_for_the_same_ir() {
        let ir = fm_parser::parse("packet-beta\n  0-7: Header\n  24-47: Wrapped field\n").ir;
        let layout = fm_layout::layout_diagram(&ir);
        let continuation = layout
            .extensions
            .packet_field_continuations
            .first()
            .expect("CONTROL FAILED: wrapped packet field produced no continuation");
        let svg = fm_render_svg::render_svg_with_layout(
            &ir,
            &layout,
            &fm_render_svg::SvgRenderConfig::default(),
        );
        assert!(svg.contains("fm-packet-continuation"));
        assert!(svg.contains("Wrapped field"));

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(plan.packet_field_continuation_instances.len(), 1);
        let instance = plan.packet_field_continuation_instances[0];
        assert_eq!(
            instance.center,
            [
                continuation.bounds.x + (continuation.bounds.width * 0.5),
                continuation.bounds.y + (continuation.bounds.height * 0.5),
            ]
        );
        assert_eq!(instance.node_index, continuation.node_index as u32);
        let run = plan
            .text_runs
            .iter()
            .find(|run| run.source == super::GpuTextSource::PacketFieldContinuation)
            .expect("continuation label must be planned with its repeated box");
        assert_eq!(run.node_index, continuation.node_index as u32);
        assert_eq!(run.quad_count, 13, "Wrapped field is thirteen glyphs");
    }

    #[test]
    fn packet_bit_scale_reaches_gpu_glyphs_with_exact_segment_ranges() {
        let config = crate::CanvasRenderConfig {
            font_size: 24.0,
            font_family: "monospace".to_owned(),
            label_color: "#123456".to_owned(),
            ..Default::default()
        };
        for (source, expected) in [
            (
                "packet-beta\n28-70: \"Payload\"\n71: \"Flag\"\n",
                vec!["28", "31", "32", "63", "64", "70", "71"],
            ),
            ("packet-beta\n31-32: \"Boundary\"\n", vec!["31", "32"]),
            ("packet-beta\n4294967295: \"Last\"\n", vec!["4294967295"]),
        ] {
            let ir = fm_parser::parse(source).ir;
            let layout = fm_layout::layout_diagram(&ir);
            let plan = super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            let labels = fm_layout::packet_bit_labels(&ir, &layout, &config.font_metrics());
            let runs: Vec<_> = plan
                .text_runs
                .iter()
                .filter(|run| run.source == super::GpuTextSource::PacketBit)
                .collect();
            assert_eq!(runs.len(), expected.len());
            let mut drawn = Vec::new();
            for (run, label) in runs.iter().zip(&labels) {
                assert_eq!(run.node_index as usize, label.node_index);
                let first = run.first_quad as usize;
                let quads = &plan.text_quads[first..first + run.quad_count as usize];
                let text: String = quads
                    .iter()
                    .map(|quad| {
                        plan.glyph_atlas
                            .cells
                            .iter()
                            .find(|cell| {
                                cell.face_index == run.face_index
                                    && cell.uv_min == quad.uv_min
                                    && cell.uv_max == quad.uv_max
                            })
                            .expect("every emitted quad samples the intended glyph")
                            .glyph
                    })
                    .collect();
                drawn.push(text);
                assert!(
                    quads
                        .iter()
                        .all(|quad| quad.color == super::parse_paint_rgba("#123456").unwrap())
                );
                for quad in quads {
                    let baseline = quad.center[1] - quad.half_extent[1]
                        + label.font_size * super::GLYPH_BASELINE_RATIO;
                    assert!((baseline - label.y).abs() < 0.001);
                }
                assert!(plan.bounds.x <= label.bounds.x);
                assert!(plan.bounds.y <= label.bounds.y);
                assert!(plan.bounds.x + plan.bounds.width >= label.bounds.x + label.bounds.width);
                assert!(plan.bounds.y + plan.bounds.height >= label.bounds.y + label.bounds.height);
            }
            assert_eq!(drawn, expected);
            assert_eq!(
                plan,
                super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
            );
        }
        let ir = fm_parser::parse("flowchart LR\nA-->B\n").ir;
        let layout = fm_layout::layout_diagram(&ir);
        let plan = super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        assert!(
            !plan
                .text_runs
                .iter()
                .any(|run| run.source == super::GpuTextSource::PacketBit)
        );
    }

    /// Quadrant labels are a real Canvas2D draw source, and the plan must keep all of the same
    /// fixture's IR-backed text products that SVG emits (bd-adabx).
    #[test]
    fn quadrant_text_gpu_plan_matches_svg_backend_for_the_same_ir() {
        let ir = fm_parser::parse(include_str!(
            "../../fm-cli/tests/fixtures/frankentui_conformance/quadrant_basic.mmd"
        ))
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        let quad = ir
            .quadrant_meta
            .as_ref()
            .expect("CONTROL FAILED: divergent corpus fixture produced no quadrant metadata");
        let axis_labels = [
            quad.x_axis_left.as_deref(),
            quad.x_axis_right.as_deref(),
            quad.y_axis_top.as_deref(),
            quad.y_axis_bottom.as_deref(),
        ];
        assert!(
            axis_labels
                .iter()
                .all(|label| label.is_some_and(|label| !label.is_empty())),
            "CONTROL FAILED: divergent corpus fixture needs all four axis labels"
        );
        assert_eq!(
            quad.quadrant_labels.len(),
            4,
            "CONTROL FAILED: divergent corpus fixture needs all four quadrant names"
        );

        let svg = fm_render_svg::render_svg_with_layout(
            &ir,
            &layout,
            &fm_render_svg::SvgRenderConfig::default(),
        );
        for expected in ["fm-quadrant-axis-label", "fm-quadrant-label"]
            .into_iter()
            .chain(axis_labels.into_iter().flatten())
            .chain(quad.quadrant_labels.iter().map(String::as_str))
        {
            assert!(
                svg.contains(expected),
                "SVG golden reference omitted {expected:?}:\n{svg}"
            );
        }

        let config = crate::CanvasRenderConfig::default();
        let plan = super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        assert_eq!(
            plan.xy_plot_instances.len(),
            4,
            "all four chart regions need their own tint"
        );
        assert_eq!(
            plan.xy_bar_instances.len(),
            3,
            "each point needs a legible label plate"
        );
        assert!(
            plan.xy_axis_segments.len() >= 6,
            "center axes and quarter grid lines must draw"
        );
        assert_eq!(plan.node_instances.len(), 3);
        assert!(
            plan.node_instances
                .iter()
                .all(|point| point.half_extent == [6.0, 6.0])
        );
        assert!(plan.edge_segments.is_empty() && plan.arrowheads.is_empty());
        for (point, placed) in plan.node_instances.iter().zip(&layout.nodes) {
            let center = placed.bounds.center();
            assert_eq!(
                point.center,
                [center.x, center.y],
                "label placement must never move data"
            );
        }

        let composition = fm_layout::QuadrantChartLayout::new(
            &layout,
            quad,
            ir.meta.title.as_deref().or(quad.title.as_deref()),
            (0.0, 0.0),
            &config.font_metrics(),
            8.0,
            config.font_size as f32 * 0.5,
        );
        let mut canvas = crate::MockCanvas2dContext::new(800.0, 600.0);
        crate::render_to_canvas_with_layout(&ir, &layout, &mut canvas, &config);
        let mut font = config.font_size as f32;
        let mut align = crate::TextAlign::Left;
        let mut baseline = crate::TextBaseline::Alphabetic;
        let mut canvas_rows = Vec::new();
        for operation in canvas.operations() {
            match operation {
                crate::DrawOperation::SetFont(css) => {
                    font = css
                        .split_whitespace()
                        .find_map(|word| word.strip_suffix("px")?.parse().ok())
                        .unwrap();
                }
                crate::DrawOperation::SetTextAlign(value) => align = *value,
                crate::DrawOperation::SetTextBaseline(value) => baseline = *value,
                crate::DrawOperation::FillText(text, x, y) => {
                    canvas_rows.push((text, *x as f32, *y as f32, font, align, baseline))
                }
                _ => {}
            }
        }
        assert_eq!(
            plan.text_runs.len(),
            canvas_rows.len(),
            "GPU must retain every raster text row exactly once"
        );
        for (run, (text, x, y, font, align, baseline)) in plan.text_runs.iter().zip(canvas_rows) {
            let glyphs = &plan.text_quads[run.first_quad as usize..][..run.quad_count as usize];
            let metrics = fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                font_size: font,
                ..config.font_metrics().config().clone()
            });
            let advances: Vec<_> = text
                .chars()
                .map(|glyph| metrics.estimate_width(&glyph.to_string()))
                .collect();
            assert_eq!(glyphs.len(), advances.len(), "lost glyphs in {text:?}");
            let mut pen_x = x + composition.bounds.x
                - advances.iter().sum::<f32>()
                    * match align {
                        crate::TextAlign::Left => 0.0,
                        crate::TextAlign::Center => 0.5,
                        crate::TextAlign::Right => 1.0,
                    };
            let expected_y = y + composition.bounds.y
                - if baseline == crate::TextBaseline::Alphabetic {
                    (super::GLYPH_BASELINE_RATIO - 0.5) * font
                } else {
                    0.0
                };
            for (glyph, advance) in glyphs.iter().zip(advances) {
                assert!(
                    (glyph.center[0] - pen_x - advance / 2.0).abs() < 0.01,
                    "horizontal raster/GPU drift in {text:?}"
                );
                assert!(
                    (glyph.center[1] - expected_y).abs() < 0.01,
                    "baseline raster/GPU drift in {text:?}"
                );
                pen_x += advance;
            }
        }
    }

    #[test]
    fn quadrant_gpu_preserves_authored_markers_and_source_palette_at_large_fonts() {
        let mut ir = fm_parser::parse(
            "quadrantChart\n title Regional investment priorities\n\
             x-axis Low --> High\n y-axis Limited benefit --> Significant lasting benefit\n\
             quadrant-1 Invest next\n quadrant-2 Quick wins\n\
             Alpha: [0.62, 0.71] radius: 13, color: #ef4444, stroke-color: #f8fafc, stroke-width: 0px\n\
             Beta: [0.62, 0.71]",
        ).ir;
        ir.meta.theme_overrides.theme_variables.extend([
            ("background".to_owned(), "#0f172a".to_owned()),
            ("primaryTextColor".to_owned(), "#e2e8f0".to_owned()),
            ("pie2".to_owned(), "#22c55e".to_owned()),
        ]);
        let meta = ir.quadrant_meta.as_mut().unwrap();
        assert_eq!(meta.points.len(), 2);
        meta.points[1].style = Some(fm_core::IrQuadrantPointStyle {
            color: Some("url(https://example.invalid/paint)".to_owned()),
            stroke_color: Some("url(#untrusted)".to_owned()),
            ..Default::default()
        });
        let layout = fm_layout::layout_diagram(&ir);
        let config = crate::CanvasRenderConfig {
            font_size: 28.0,
            font_family: "monospace".to_owned(),
            background: Some("#ffffff".to_owned()),
            ..Default::default()
        };
        let plan = GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
        let rgba = |paint| super::parse_paint_rgba(paint).unwrap();
        assert_eq!(
            plan.xy_plot_instances.len(),
            4,
            "the four regions must not paint a second document background"
        );
        assert_eq!(plan.background, Some(rgba("#0f172a")));
        assert_eq!(plan.node_instances[0].half_extent, [13.0, 13.0]);
        assert_eq!(plan.node_instances[0].fill, rgba("#ef4444"));
        assert_eq!(plan.node_instances[0].stroke, rgba("#f8fafc"));
        assert_eq!(plan.node_instances[0].stroke_width, 0.0);
        assert_eq!(plan.node_instances[1].half_extent, [6.0, 6.0]);
        assert_eq!(
            plan.node_instances[1].fill,
            rgba("#22c55e"),
            "unsafe point paints fall back to the source palette"
        );
        assert_eq!(plan.node_instances[1].stroke, rgba("#0f172a"));
        assert!(
            plan.text_quads
                .iter()
                .all(|quad| quad.color == rgba("#e2e8f0"))
        );
        assert!(
            plan.text_quads.iter().all(|quad| {
                quad.center[0] - quad.half_extent[0] >= plan.bounds.x - 0.001
                    && quad.center[1] - quad.half_extent[1] >= plan.bounds.y - 0.001
                    && quad.center[0] + quad.half_extent[0]
                        <= plan.bounds.x + plan.bounds.width + 0.001
                    && quad.center[1] + quad.half_extent[1]
                        <= plan.bounds.y + plan.bounds.height + 0.001
            }),
            "large-font glyph cells must stay inside the fitted plan"
        );
        assert_eq!(
            config.background.as_deref(),
            Some("#ffffff"),
            "source palettes must not mutate the caller's config"
        );
    }

    #[test]
    fn pie_wedges_gpu_plan_matches_svg_backend_for_the_same_ir() {
        let ir = fm_parser::parse(include_str!(
            "../../fm-cli/tests/fixtures/frankentui_conformance/pie_chart.mmd"
        ))
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        let pie = ir
            .pie_meta
            .as_ref()
            .expect("CONTROL FAILED: fixture produced no pie metadata");
        assert!(
            !pie.slices.is_empty(),
            "CONTROL FAILED: fixture produced no pie slices"
        );
        let svg_config = fm_render_svg::SvgRenderConfig::default();
        let svg = fm_render_svg::render_svg_with_layout(&ir, &layout, &svg_config);
        assert!(
            svg.contains("fm-pie-slice"),
            "SVG golden omitted pie wedges:\n{svg}"
        );
        for slice in &pie.slices {
            assert!(
                svg.contains(&slice.label),
                "SVG golden omitted {:?}:\n{svg}",
                slice.label
            );
        }

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(plan.pie_wedges.len(), pie.slices.len());
        let metrics = crate::CanvasRenderConfig::default().font_metrics();
        let measured = fm_layout::PieChartLayout::new(
            pie,
            ir.meta.title.as_deref().or(pie.title.as_deref()),
            &metrics,
            8.0,
            metrics.avg_char_width(),
        );
        let wedge_element = svg
            .split('<')
            .find(|element| {
                element.starts_with("path ") && element.contains("class=\"fm-pie-slice\"")
            })
            .expect("fixture must contain an ordinary SVG wedge");
        let path = wedge_element
            .split_once("d=\"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap();
        let coordinates: Vec<_> = path.split_whitespace().collect();
        assert_eq!(coordinates[0], "M");
        assert_eq!(coordinates[6], "A");
        let svg_x: f32 = coordinates[1].parse().unwrap();
        let svg_y: f32 = coordinates[2].parse().unwrap();
        let svg_radius: f32 = coordinates[7].parse().unwrap();
        assert!((svg_x - svg_config.padding - measured.center.x).abs() < 0.01);
        assert!((svg_y - svg_config.padding - measured.center.y).abs() < 0.01);
        assert!((svg_radius - measured.radius).abs() < 0.01);
        for (index, wedge) in plan.pie_wedges.iter().enumerate() {
            assert_eq!(wedge.slice_index, index as u32);
            assert_eq!(wedge.center, [measured.center.x, measured.center.y]);
            assert_eq!(wedge.radius, measured.radius);
            assert_eq!(wedge.start_angle, measured.slices[index].start_angle);
            assert_eq!(wedge.sweep_angle, measured.slices[index].sweep_angle);
            assert!(
                plan.text_runs
                    .iter()
                    .any(|run| run.source == super::GpuTextSource::PieSlice
                        && run.node_index == index as u32)
            );
        }
    }

    #[test]
    fn pie_gpu_retains_wrapped_legend_rows_and_measured_positions_at_large_fonts() {
        let source = format!(
            "pie showData\n title Quarterly platform allocation\n{}",
            (0..24)
                .map(|index| format!(
                    "\"Customer identity and regional onboarding allocation {index}\": {}",
                    if index == 0 { 90.25 } else { 1.25 }
                ))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let mut ir = fm_parser::parse(&source).ir;
        ir.meta
            .theme_overrides
            .theme_variables
            .insert("pie1".into(), "#123456".into());
        let layout = fm_layout::layout_diagram(&ir);
        let meta = ir.pie_meta.as_ref().unwrap();
        assert_eq!(meta.slices.len(), 24);
        for (font_size, family) in [(15.0, "system-ui"), (36.0, "monospace")] {
            let config = crate::CanvasRenderConfig {
                font_size,
                font_family: family.into(),
                ..Default::default()
            };
            let metrics = config.font_metrics();
            let measured = fm_layout::PieChartLayout::new(
                meta,
                ir.meta.title.as_deref().or(meta.title.as_deref()),
                &metrics,
                8.0,
                metrics.avg_char_width(),
            );
            assert!(
                measured
                    .entries
                    .iter()
                    .any(|entry| entry.label.lines.len() > 1)
            );
            let plan = super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config);
            assert_eq!(plan.node_instances.len(), measured.entries.len() + 1);
            assert_eq!(plan.edge_segments.len(), measured.slices.len() * 2);
            assert!(
                plan.edge_segments
                    .iter()
                    .all(|segment| segment.edge_index == super::NO_EDGE_INDEX)
            );
            assert!(plan.arrowheads.is_empty());
            assert_eq!(
                plan.pie_wedges[0].fill,
                super::parse_paint_rgba("#123456").unwrap()
            );
            assert_eq!(plan.node_instances[1].fill, plan.pie_wedges[0].fill);
            assert!(plan.bounds.x <= measured.bounds.x && plan.bounds.y <= measured.bounds.y);
            assert!(plan.bounds.x + plan.bounds.width >= measured.bounds.x + measured.bounds.width);
            assert!(
                plan.bounds.y + plan.bounds.height >= measured.bounds.y + measured.bounds.height
            );

            let mut expected_rows = Vec::new();
            let mut add_rows = |block: &fm_layout::PieTextBlock, source, index| {
                for (text, point) in block.rows().filter(|(text, _)| !text.is_empty()) {
                    expected_rows.push((
                        text.to_owned(),
                        point,
                        block.font_size,
                        block.align,
                        source,
                        index,
                    ));
                }
            };
            if let Some(title) = &measured.title {
                add_rows(title, super::GpuTextSource::DiagramTitle, 0);
            }
            for (index, (slice, entry)) in measured.slices.iter().zip(&measured.entries).enumerate()
            {
                add_rows(&slice.label, super::GpuTextSource::PieSlice, index);
                add_rows(&entry.label, super::GpuTextSource::PieSlice, index);
            }
            assert_eq!(plan.text_runs.len(), expected_rows.len());
            for (run, (expected_text, anchor, row_font_size, align, source, index)) in
                plan.text_runs.iter().zip(expected_rows)
            {
                assert_eq!(run.source, source);
                assert_eq!(run.node_index, u32::try_from(index).unwrap());
                let start = run.first_quad as usize;
                let quads = &plan.text_quads[start..start + run.quad_count as usize];
                let actual_text: String = quads
                    .iter()
                    .map(|quad| {
                        plan.glyph_atlas
                            .cells
                            .iter()
                            .find(|cell| cell.uv_min == quad.uv_min && cell.uv_max == quad.uv_max)
                            .expect("every text quad must reference an atlas glyph")
                            .glyph
                    })
                    .collect();
                assert_eq!(actual_text, expected_text);
                assert!(
                    quads
                        .iter()
                        .all(|quad| (quad.center[1] - anchor.y).abs() < 0.01)
                );
                assert!(
                    quads
                        .iter()
                        .all(|quad| (quad.half_extent[1] * 2.0 - row_font_size).abs() < 0.01)
                );
                let row_metrics = fm_core::FontMetrics::new(fm_core::FontMetricsConfig {
                    font_size: row_font_size,
                    ..metrics.config().clone()
                });
                let width = row_metrics.estimate_width(&expected_text);
                let left = anchor.x
                    - width
                        * match align {
                            fm_layout::TextAlign::Start => 0.0,
                            fm_layout::TextAlign::Middle => 0.5,
                            fm_layout::TextAlign::End => 1.0,
                        };
                let first_glyph = expected_text.chars().next().unwrap().to_string();
                let first_advance = row_metrics.estimate_width(&first_glyph);
                assert!((quads[0].center[0] - first_advance * 0.5 - left).abs() < 0.02);
            }
            for (slice, pair) in measured
                .slices
                .iter()
                .zip(plan.edge_segments.as_chunks::<2>().0)
            {
                let leader = slice.leader.unwrap();
                assert_eq!(pair[0].from, [leader[0].x, leader[0].y]);
                assert_eq!(pair[0].to, [leader[1].x, leader[1].y]);
                assert_eq!(pair[1].to, [leader[2].x, leader[2].y]);
            }
            assert_eq!(
                plan,
                super::GpuRenderPlan::from_layout_with_config(&ir, &layout, &config)
            );
        }
    }

    #[test]
    fn pie_gpu_keeps_tiny_and_zero_slice_quantities() {
        for values in [
            vec![0.0_f32],
            vec![1e-30],
            vec![1e-30, 3e-30],
            vec![0.00001, 1.0],
        ] {
            let source = format!(
                "pie\n{}",
                values
                    .iter()
                    .enumerate()
                    .map(|(index, value)| format!("\"Part {index}\": {value}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            let ir = fm_parser::parse(&source).ir;
            let layout = fm_layout::layout_diagram(&ir);
            let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.0);
            assert_eq!(plan.pie_wedges.len(), values.len());
            let total = values.iter().map(|&value| f64::from(value)).sum::<f64>();
            for (wedge, &value) in plan.pie_wedges.iter().zip(&values) {
                let expected = if total > 0.0 {
                    f64::from(value) / total
                } else {
                    0.0
                };
                assert!(
                    (f64::from(wedge.sweep_angle) / std::f64::consts::TAU - expected).abs() < 1e-6
                );
                assert_eq!(wedge.sweep_angle > 0.0, value > 0.0);
                if values.len() > 1 && value > 0.0 {
                    assert!(wedge.sweep_angle < std::f32::consts::TAU);
                }
            }
        }
    }

    /// A destroyed participant's cross reaches the plan as two segments (bd-adabx).
    ///
    /// First line source that is NOT an edge. The `edge_index` sentinel is asserted explicitly:
    /// a consumer resolving it against `ir.edges` must fail loudly rather than read an unrelated
    /// edge's style, which is the wrong-key defect this file has hit before.
    ///
    /// The two diagonals are checked as a SET, not by position, because their order is an internal
    /// detail -- but both must be present, since one diagonal is a slash, not a cross.
    #[test]
    fn a_destroy_marker_reaches_the_plan_as_two_crossing_segments() {
        let ir = MermaidDiagramIr::empty(DiagramType::Sequence);
        let mut layout = test_layout();
        layout.extensions.sequence_lifecycle_markers = vec![
            fm_layout::LayoutSequenceLifecycleMarker {
                participant_index: 0,
                kind: fm_layout::LayoutSequenceLifecycleMarkerKind::Destroy,
                center: super::LayoutPoint { x: 100.0, y: 200.0 },
                size: 10.0,
            },
            // Zero size: the raster pass bails on `half <= 0.0`, so nothing is planned either.
            fm_layout::LayoutSequenceLifecycleMarker {
                participant_index: 1,
                kind: fm_layout::LayoutSequenceLifecycleMarkerKind::Destroy,
                center: super::LayoutPoint { x: 300.0, y: 200.0 },
                size: 0.0,
            },
        ];

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.25);

        assert_eq!(
            plan.lifecycle_marker_segments.len(),
            2,
            "one cross is two segments, and the zero-size marker adds none"
        );
        let ends: Vec<([f32; 2], [f32; 2])> = plan
            .lifecycle_marker_segments
            .iter()
            .map(|segment| (segment.from, segment.to))
            .collect();
        assert!(
            ends.contains(&([95.0, 195.0], [105.0, 205.0])),
            "missing the top-left to bottom-right diagonal: {ends:?}"
        );
        assert!(
            ends.contains(&([105.0, 195.0], [95.0, 205.0])),
            "missing the top-right to bottom-left diagonal: {ends:?}"
        );

        for segment in &plan.lifecycle_marker_segments {
            assert_eq!(
                segment.edge_index,
                super::NO_EDGE_INDEX,
                "a cross has no edge behind it, and must not claim one"
            );
            assert_eq!(segment.dash, [0.0, 0.0], "the cross is solid");
            assert_eq!(segment.width, super::LIFECYCLE_MARKER_STROKE_WIDTH);
            assert_eq!(segment.color, super::DEFAULT_EDGE_STROKE_RGBA);
        }

        // The real edges must NOT have been given the sentinel, or the assertion above is trivially
        // satisfiable by breaking every edge in the plan.
        assert!(
            plan.edge_segments
                .iter()
                .all(|segment| segment.edge_index != super::NO_EDGE_INDEX),
            "a real edge must still resolve to its own index"
        );
    }

    /// Subgraph dividers reach the plan as dashed segments, and the border alpha is right
    /// (bd-adabx).
    ///
    /// A dashed LINE is expressible where a dashed BORDER is not, so a divider carries a real dash
    /// pattern rather than being deferred to bd-l3nsf with the fragment boxes.
    ///
    /// Compare the complete planned border with the Canvas theme. Cluster instances previously
    /// fell back to the node stroke, losing the cluster's distinct treatment.
    #[test]
    fn subgraph_dividers_are_dashed_and_the_cluster_border_keeps_its_theme() {
        let ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
        let mut layout = test_layout();
        layout.extensions.cluster_dividers = vec![fm_layout::LayoutClusterDivider {
            cluster_index: 0,
            start: super::LayoutPoint { x: 10.0, y: 50.0 },
            end: super::LayoutPoint { x: 210.0, y: 50.0 },
        }];

        let plan = super::GpuRenderPlan::from_layout(&ir, &layout, 1.25);

        assert_eq!(plan.cluster_divider_segments.len(), 1);
        let divider = plan.cluster_divider_segments[0];
        assert_eq!(divider.from, [10.0, 50.0]);
        assert_eq!(divider.to, [210.0, 50.0]);
        assert_eq!(
            divider.dash,
            super::CLUSTER_DIVIDER_DASH,
            "a divider is dashed; a solid one is a different rule on the page"
        );
        assert_eq!(divider.width, super::CLUSTER_DIVIDER_STROKE_WIDTH);
        assert_eq!(
            divider.edge_index,
            super::NO_EDGE_INDEX,
            "a divider is not an edge"
        );

        // THE DEFECT THIS TEST EXISTS FOR, asserted on a REAL PLANNED CLUSTER and not only on the
        // constants -- the constants can be right while the cluster loop still reaches for the node
        // stroke, which is exactly what it was doing.
        let cluster_ir =
            fm_parser::parse("flowchart TD\n  subgraph one[Group One]\n    a[A]\n  end\n").ir;
        let cluster_layout = fm_layout::layout_diagram(&cluster_ir);
        assert!(
            !cluster_layout.clusters.is_empty(),
            "fixture produced no cluster, so the border assertion below proves nothing"
        );
        let cluster_plan = super::GpuRenderPlan::from_layout(&cluster_ir, &cluster_layout, 1.0);
        let canvas = crate::CanvasRenderConfig::default();
        let expected = super::parse_paint_rgba(&canvas.cluster_stroke).unwrap();
        assert_eq!(
            cluster_plan.cluster_instances[0].stroke, expected,
            "a planned cluster must use the raster theme's complete border color"
        );
        assert_ne!(
            expected,
            super::parse_paint_rgba(&canvas.node_stroke).unwrap(),
            "the fixture must distinguish the cluster border from the node border"
        );
    }

    #[test]
    fn c4_boundaries_submit_dashed_outlines_before_their_contents() {
        let ir = fm_parser::parse(
            "C4Context\n System_Boundary(platform, \"Platform\") {\n System(api, \"API\")\n }\n",
        )
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(plan.cluster_instances.len(), 1);
        assert_eq!(plan.cluster_instances[0].stroke_width, 0.0);
        assert_eq!(plan.cluster_border_segments.len(), 4);
        assert!(
            plan.cluster_border_segments
                .iter()
                .all(|segment| segment.dash == [4.0, 2.0])
        );
        let batches = crate::gpu_pipeline::draw_batches(&plan);
        let border = batches
            .iter()
            .position(|batch| batch.family == crate::gpu_pipeline::PrimitiveFamily::ClusterBorder)
            .unwrap();
        let contents = batches
            .iter()
            .position(|batch| batch.family == crate::gpu_pipeline::PrimitiveFamily::Node)
            .unwrap();
        assert!(border < contents);
        assert_eq!(batches[border].instance_count, 4);
    }

    #[test]
    fn nested_container_batches_keep_parent_outlines_beneath_child_fills() {
        use crate::gpu_pipeline::{PrimitiveFamily, draw_batches};

        let ir = fm_parser::parse(
            "flowchart TD\nsubgraph outer[Outer]\nsubgraph middle[Middle]\n\
             subgraph inner[Inner]\nA\nend\nend\nend\n\
             style outer stroke-dasharray:4 2\n\
             style middle fill:#ffffff\n\
             style inner stroke-dasharray:2 2 6 2\n",
        )
        .ir;
        let mut layout = fm_layout::layout_diagram(&ir);
        let depths = ir.cluster_nesting_depths();
        for cluster in &mut layout.clusters {
            cluster.bounds = match depths[cluster.cluster_index] {
                0 => LayoutRect {
                    x: 0.0,
                    y: 0.0,
                    width: 100.0,
                    height: 100.0,
                },
                // A caller-supplied child crosses the parent's right border. Painting all
                // outlines last would incorrectly put that border over the opaque child.
                1 => LayoutRect {
                    x: 90.0,
                    y: 20.0,
                    width: 40.0,
                    height: 50.0,
                },
                _ => LayoutRect {
                    x: 95.0,
                    y: 30.0,
                    width: 15.0,
                    height: 20.0,
                },
            };
        }
        layout.clusters.reverse();
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(plan.cluster_border_segments.len(), 12);
        let containers: Vec<_> = draw_batches(&plan)
            .into_iter()
            .filter(|batch| {
                matches!(
                    batch.family,
                    PrimitiveFamily::Cluster | PrimitiveFamily::ClusterBorder
                )
            })
            .map(|batch| (batch.family, batch.first_instance, batch.instance_count))
            .collect();
        assert_eq!(
            containers,
            [
                (PrimitiveFamily::Cluster, 0, 1),
                (PrimitiveFamily::ClusterBorder, 0, 4),
                (PrimitiveFamily::Cluster, 1, 1),
                (PrimitiveFamily::Cluster, 2, 1),
                (PrimitiveFamily::ClusterBorder, 4, 8),
            ]
        );
        assert_eq!(plan.cluster_instances[1].fill, [1.0; 4]);
        for (index, cluster) in plan.cluster_instances.iter().enumerate() {
            assert_eq!(depths[cluster.node_index as usize], index);
        }
    }

    #[test]
    fn gpu_container_dashes_preserve_complete_patterns_and_channel_opacity() {
        for pattern in [
            vec![7.0, 3.0],
            vec![4.0, 2.0, 1.0, 3.0],
            vec![4.0, 2.0, 1.0],
            vec![0.0, 2.0, 3.0, 1.0],
            vec![0.0, 3.0],
        ] {
            let declaration = pattern
                .iter()
                .map(f64::to_string)
                .collect::<Vec<_>>()
                .join(" ");
            let ir = fm_parser::parse(&format!(
                "flowchart LR\nsubgraph frame[Frame]\nA --> B\nend\n\
                 style frame fill:rgba(0,0,255,0.5),stroke:rgba(255,0,0,0.5),\
                 opacity:0.5,fill-opacity:0.4,stroke-opacity:0.8,stroke-width:3,\
                 stroke-dasharray:{declaration}\n"
            ))
            .ir;
            let mut layout = fm_layout::layout_diagram(&ir);
            layout.clusters[0].bounds = LayoutRect {
                x: 10.0,
                y: 20.0,
                width: 73.0,
                height: 41.0,
            };
            let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
            assert_paint_rgba_eq(plan.cluster_instances[0].fill, [0.0, 0.0, 1.0, 0.1]);
            assert_eq!(plan.cluster_instances[0].stroke_width, 0.0);
            let mut repeated = pattern.clone();
            if repeated.len() % 2 == 1 {
                repeated.extend_from_slice(&pattern);
            }
            let on_intervals = repeated
                .iter()
                .step_by(2)
                .filter(|&&value| value > 0.0)
                .count();
            assert_eq!(plan.cluster_border_segments.len(), 4 * on_intervals);
            for segment in &plan.cluster_border_segments {
                assert_paint_rgba_eq(segment.color, [1.0, 0.0, 0.0, 0.2]);
                assert_eq!(segment.width, 3.0);
            }
            let period: f64 = repeated.iter().sum();
            let lengths = [73.0, 41.0, 73.0, 41.0];
            let mut distance = 0.0;
            for (side, length) in lengths.into_iter().enumerate() {
                for fraction in [0.13, 0.37, 0.61, 0.89] {
                    let local = length * fraction;
                    let mut phase = (distance + local) % period;
                    let mut expected = false;
                    for (index, interval) in repeated.iter().enumerate() {
                        if phase < *interval {
                            expected = index % 2 == 0;
                            break;
                        }
                        phase -= interval;
                    }
                    let painted = plan
                        .cluster_border_segments
                        .iter()
                        .skip(side)
                        .step_by(4)
                        .filter(|segment| {
                            let period = segment.dash[0] + segment.dash[1];
                            (local as f32 + segment.dash_phase).rem_euclid(period) < segment.dash[0]
                        })
                        .count();
                    assert_eq!(painted, usize::from(expected), "{declaration} side {side}");
                }
                distance += length;
            }
        }
    }

    #[test]
    fn gpu_container_disabled_strokes_and_explicit_solid_patterns_survive() {
        for (declaration, expected_segments) in [
            ("stroke:none,stroke-dasharray:4 2", 0),
            ("stroke-opacity:0,stroke-dasharray:4 2", 0),
            ("stroke-width:0,stroke-dasharray:4 2", 0),
            ("stroke-width:0px,stroke-dasharray:none", 0),
            ("opacity:0,stroke-dasharray:4 2", 0),
            ("stroke-dasharray:none", 4),
            ("stroke-dasharray:0 0", 4),
        ] {
            let mut ir = fm_parser::parse(&format!(
                "flowchart LR\nsubgraph frame[Frame]\nA\nend\nstyle frame {declaration}\n"
            ))
            .ir;
            ir.clusters[0].c4_boundary_type = Some("system".to_owned());
            let layout = fm_layout::layout_diagram(&ir);
            let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
            assert_eq!(
                plan.cluster_border_segments.len(),
                expected_segments,
                "{declaration}"
            );
            assert_eq!(plan.cluster_instances[0].stroke_width, 0.0);
            if expected_segments > 0 {
                assert!(
                    plan.cluster_border_segments
                        .iter()
                        .all(|segment| segment.dash == [0.0; 2])
                );
            }
        }
    }

    /// The plan's FIELD ORDER is the raster pass's DRAW ORDER (bd-adabx).
    ///
    /// The plan documents field order as submit order -- "a consumer that submits these buffers in
    /// field order gets the right picture". That makes the declaration order a contract, and it was
    /// wrong: `node_instances` sat before `edge_segments` while `render` calls `draw_edges` and THEN
    /// `draw_nodes`, so the canvas covers an under-routed edge with the node's opaque fill and a
    /// consumer following the plan would have drawn that edge on top.
    ///
    /// Both orders are READ FROM SOURCE. A comment asserting "these match" is exactly what already
    /// went stale here, so this compares the field positions in this file against the call
    /// positions in renderer.rs, and either side moving alone fails.
    #[test]
    fn the_plan_field_order_matches_the_raster_draw_order() {
        const RENDERER_SRC: &str = include_str!("renderer.rs");
        const GPU_FULL_SRC: &str = include_str!("gpu_plan.rs");
        // Production half only: the struct fields are declared there, and this test's own prose
        // names every field and every draw call, which would satisfy a naive search of the whole
        // file. That vacuity bit the resolver gate once already.
        let gpu_src: &str = GPU_FULL_SRC
            .split_once("#[cfg(test)]")
            .map_or(GPU_FULL_SRC, |(production, _tests)| production);
        let struct_src = gpu_src
            .split_once("pub struct GpuRenderPlan {")
            .expect("the plan struct must be declared in the production half")
            .1;

        // (plan field, the raster call that produces it), in the order both must agree on.
        const PAIRS: &[(&str, &str)] = &[
            ("pub cluster_instances:", "self.draw_clusters("),
            (
                "pub sequence_background_instances:",
                "self.draw_sequence_backgrounds(",
            ),
            ("pub band_lane_segments:", "self.draw_bands("),
            ("pub axis_tick_segments:", "self.draw_axis_ticks("),
            (
                "pub cluster_divider_segments:",
                "self.draw_cluster_dividers(",
            ),
            ("pub state_note_leader_segments:", "self.draw_state_notes("),
            (
                "pub mirror_header_instances:",
                "self.draw_sequence_mirror_headers(",
            ),
            (
                "pub packet_field_continuation_instances:",
                "self.draw_packet_field_continuations(",
            ),
            ("pub activation_instances:", "self.draw_activation_bars("),
            (
                "pub lifecycle_marker_segments:",
                "self.draw_sequence_lifecycle_markers(",
            ),
            (
                "pub sequence_fragment_instances:",
                "self.draw_sequence_fragments(",
            ),
            ("pub sequence_note_instances:", "self.draw_sequence_notes("),
            ("pub edge_segments:", "self.draw_edges("),
            ("pub node_instances:", "self.draw_nodes("),
            (
                "pub sequence_number_instances:",
                "self.draw_sequence_numbers(",
            ),
        ];

        let mut field_positions = Vec::new();
        let mut call_positions = Vec::new();
        for (field, call) in PAIRS {
            field_positions.push((
                *field,
                struct_src
                    .find(field)
                    .unwrap_or_else(|| panic!("plan field {field} not found -- renamed?")),
            ));
            call_positions.push((
                *call,
                RENDERER_SRC
                    .find(call)
                    .unwrap_or_else(|| panic!("raster call {call} not found -- renamed?")),
            ));
        }

        let ordered = |positions: &[(&str, usize)]| -> Vec<String> {
            let mut sorted = positions.to_vec();
            sorted.sort_by_key(|(_, at)| *at);
            sorted.iter().map(|(name, _)| (*name).to_string()).collect()
        };
        let fields = ordered(&field_positions);
        let calls = ordered(&call_positions);

        let field_rank: Vec<usize> = fields
            .iter()
            .map(|name| PAIRS.iter().position(|(f, _)| f == name).unwrap())
            .collect();
        let call_rank: Vec<usize> = calls
            .iter()
            .map(|name| PAIRS.iter().position(|(_, c)| c == name).unwrap())
            .collect();
        assert_eq!(
            field_rank, call_rank,
            "plan field order {fields:?} does not match the raster draw order {calls:?} -- a \
             consumer submitting buffers in field order would paint them in a different order \
             than the Canvas2D pass does"
        );
    }

    /// Every raster draw source is CLASSIFIED against the GPU plan (bd-adabx).
    ///
    /// The plan mirrors a growing subset of renderer.rs's nineteen `draw_*` entry points. An
    /// unplanned source is otherwise indistinguishable from a diagram that never had its furniture.
    ///
    /// FAILS BOTH WAYS, which is the whole point. A new `draw_*` that nobody classified fails here
    /// until someone decides whether the plan covers it; and a classification naming a `draw_*` that
    /// no longer exists ALSO fails, so the list cannot rot into the permanent hole an allowlist
    /// becomes when its entries stop matching reality.
    #[test]
    fn every_raster_draw_source_is_accounted_for_in_the_gpu_plan() {
        const RENDERER_SRC: &str = include_str!("renderer.rs");

        // Mirrored by the plan today.
        const PLANNED: &[&str] = &[
            "draw_xychart_axes",
            "draw_xychart_series",
            "draw_generic_diagram_title",
            "draw_c4_legend",
            "draw_gantt_today_marker",
            "draw_info_version",
            "draw_activation_bars",
            "draw_sequence_mirror_headers",
            "draw_cluster_dividers",
            "draw_sequence_lifecycle_markers",
            "draw_sequence_fragments",
            // Measured caption.lines() feed sequence_fragment_text, the atlas, and
            // GpuTextSource::SequenceFragment quads. Row geometry and content are covered by
            // sequence_gpu_wrapped_conditions_keep_every_measured_glyph_row.
            "draw_sequence_fragment_caption",
            "draw_sequence_backgrounds",
            "draw_sequence_notes",
            "draw_state_notes",
            "draw_bands",
            // bd-dw450: both carry to the GPU plan as `treemap_tile_instances` and
            // `radar_segments`. This guard is what caught them being unregistered — adding the two
            // canvas draw sources without the plan side would otherwise have shipped a canvas that
            // draws two families the GPU path silently omits, which is exactly the asymmetry this
            // bead exists to remove.
            "draw_treemap",
            "draw_radar",
            "draw_axis_ticks",
            "draw_packet_field_continuations",
            "draw_packet_bits",
            "draw_quadrant_chart",
            "draw_pie_wedges",
            // PieChartLayout rows feed pie_text_blocks, the glyph atlas, and TextSink;
            // pie_gpu_retains_wrapped_legend_rows_and_measured_positions_at_large_fonts
            // verifies every emitted title, percentage, and wrapped legend row.
            "draw_pie_text_block",
            "draw_clusters",
            "draw_edges",
            "draw_edge_pass", // Routes, markers, and measured labels already represented above.
            "draw_nodes",
            "draw_sequence_numbers",
            // Sequence central-connection dots submit via PrimitiveFamily::SequenceCentralConnection
            // in the foreground marker pass (verified by gpu_pipeline_layout.rs).
            "draw_sequence_central_connections",
            // Typed participant symbols (actor, boundary, control, entity, database, collections,
            // queue) reach the plan as node_fill_triangles and node_border_segments, with the
            // caption below the symbol. Every kind, mirrored headers included, is checked by
            // typed_sequence_headers_use_paths_and_keep_captions_below_top_and_mirror_symbols.
            "draw_sequence_participant",
        ];

        // (draw source, why the plan does not carry it) -- every entry cites bd-adabx, which holds
        // the coverage map, so a reader lands on the decision rather than on this list.
        const NOT_PLANNED: &[(&str, &str)] = &[
            (
                "draw_path_markers",
                "bd-adabx: RenderScene path pipeline, not the layout pipeline",
            ),
            (
                "draw_marker",
                "bd-adabx: RenderScene path pipeline, not the layout pipeline",
            ),
            (
                "draw_debug_overlay_world",
                "bd-0l1x2: opt-in diagnostic debug overlay bounding boxes",
            ),
            (
                "draw_debug_overlay_hud",
                "bd-0l1x2: opt-in diagnostic debug overlay stats HUD",
            ),
        ];

        let mut found = Vec::new();
        let mut rest = RENDERER_SRC;
        while let Some(at) = rest.find("    fn draw_") {
            rest = &rest[at + "    fn ".len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            found.push(name);
        }
        found.sort();
        found.dedup();

        // NON-VACUITY: a rename of the `fn draw_` idiom would leave every assertion below iterating
        // over nothing and passing forever.
        assert!(
            found.len() >= 15,
            "found only {} draw sources, so this scan is not reading renderer.rs: {found:?}",
            found.len()
        );

        let unclassified: Vec<&String> = found
            .iter()
            .filter(|name| !PLANNED.contains(&name.as_str()))
            .filter(|name| !NOT_PLANNED.iter().any(|(known, _)| known == &name.as_str()))
            .collect();
        assert!(
            unclassified.is_empty(),
            "new raster draw source(s) with no GPU-plan decision: {unclassified:?} -- add to \
             PLANNED if the plan carries it, or to NOT_PLANNED citing a bead"
        );

        let stale: Vec<&str> = PLANNED
            .iter()
            .copied()
            .chain(NOT_PLANNED.iter().map(|(name, _)| *name))
            .filter(|name| !found.iter().any(|seen| seen == name))
            .collect();
        assert!(
            stale.is_empty(),
            "classified draw source(s) that no longer exist in renderer.rs: {stale:?} -- a list \
             entry naming nothing is a permanent hole, not a harmless leftover"
        );
    }

    /// exemption without a bead would turn this gate into a place to hide gaps.
    #[test]
    fn every_per_node_resolver_is_consumed_by_the_gpu_plan() {
        const RENDERER_SRC: &str = include_str!("renderer.rs");
        // ⚠️ THE PRODUCTION HALF ONLY, AND THIS TEST FAILED TO FAIL WITHOUT IT. `include_str!`
        // pulls in THIS FILE, tests included, so `GPU_SRC.contains(name)` was satisfied by the
        // resolver names appearing in the EXEMPT list and in this very doc comment. The gate passed
        // while consuming nothing — it was reading its own text as evidence. Caught by breaking the
        // exemption on purpose and watching it stay green.
        const GPU_FULL_SRC: &str = include_str!("gpu_plan.rs");
        let gpu_src: &str = GPU_FULL_SRC
            .split_once("#[cfg(test)]")
            .map_or(GPU_FULL_SRC, |(production, _tests)| production);
        // (resolver, why it is exempt) — an entry here must cite a bead.
        const EXEMPT: &[(&str, &str)] = &[];

        let mut resolvers = Vec::new();
        let mut rest = RENDERER_SRC;
        while let Some(at) = rest.find("pub(crate) fn resolve_") {
            rest = &rest[at + "pub(crate) fn ".len()..];
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if name.contains("node") || name.contains("cluster") {
                resolvers.push(name);
            }
        }
        resolvers.sort();
        resolvers.dedup();

        // NON-VACUITY: a rename or a visibility change that made this scan find nothing would
        // otherwise leave the loop below asserting over an empty set and passing forever.
        assert!(
            resolvers.len() >= 9,
            "found only {} per-node resolvers, so this scan is not reading the source it thinks \
             it is: {resolvers:?}",
            resolvers.len()
        );

        // AN EXEMPTION THAT IS NO LONGER TRUE IS A HOLE, NOT A LEFTOVER. resolve_cluster_text_color
        // sat here claiming "cluster labels are not planned yet" for a while after cluster titles
        // landed and started consuming it -- harmless on that day, but the same entry would have
        // silently excused the resolver being DROPPED again later. Every exemption must still name
        // a resolver the plan genuinely does not consume.
        let obsolete: Vec<&str> = EXEMPT
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| gpu_src.contains(name))
            .collect();
        assert!(
            obsolete.is_empty(),
            "exemption(s) for resolver(s) the plan now DOES consume: {obsolete:?} -- delete the \
             entry so the resolver is covered by the check again"
        );

        let missing: Vec<&String> = resolvers
            .iter()
            .filter(|name| !gpu_src.contains(name.as_str()))
            .filter(|name| !EXEMPT.iter().any(|(exempt, _)| *exempt == name.as_str()))
            .collect();
        assert!(
            missing.is_empty(),
            "the raster path resolves these per node and the GPU plan never mentions them: \
             {missing:?}\nEither consume them, or add an EXEMPT entry citing a bead that says why \
             the GPU cannot."
        );
    }

    /// A subgraph now reaches the GPU plan as a container instance (bd-dh6cy).
    ///
    /// INVERTED from the stale-detector it started as, which is why it still exists. It was landed
    /// asserting the opposite — that `GpuRenderPlan` declared no cluster field — with instructions
    /// to flip rather than delete it, and it fired on exactly the commit that added the field. A
    /// detector deleted on the day of the fix proves nothing about the fix; this one proved the
    /// change reached the behaviour, and now guards the behaviour it proved.
    #[test]
    fn a_subgraph_reaches_the_gpu_plan_as_a_container() {
        let ir = fm_parser::parse(
            "flowchart TD\n  subgraph one[Group One]\n    a[A]\n    b[B]\n  end\n  a --- b\n",
        )
        .ir;
        let layout = fm_layout::layout_diagram(&ir);

        // NON-VACUITY, and the assertion the old hand-built `clusters: Vec::new()` fixture could
        // never make: if the parser or layout stopped producing clusters, everything below would
        // pass against two empty lists.
        assert!(
            !layout.clusters.is_empty(),
            "the fixture produced no clusters, so it cannot detect whether the plan drops them"
        );

        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        assert_eq!(
            plan.cluster_instances.len(),
            layout.clusters.len(),
            "the plan does not carry one container instance per laid-out cluster"
        );

        // The container must actually cover its contents, not sit at the origin with zero size --
        // a plan that emitted the right COUNT of empty rects would satisfy a count check alone.
        let container = &plan.cluster_instances[0];
        let cluster = &layout.clusters[0];
        assert!(
            (container.half_extent[0] - cluster.bounds.width * 0.5).abs() < 0.001
                && (container.half_extent[1] - cluster.bounds.height * 0.5).abs() < 0.001,
            "container half-extent {:?} does not match the cluster bounds {}x{}",
            container.half_extent,
            cluster.bounds.width,
            cluster.bounds.height
        );
        assert!(
            container.half_extent[0] > 0.0 && container.half_extent[1] > 0.0,
            "the container has no area"
        );

        // ⚠️ DRAW ORDER IS THE DECLARATION ORDER, and it is load-bearing: a container submitted
        // after its contents paints over them. Asserted on the source because no runtime value
        // expresses it -- both fields are plain Vecs and a consumer reads them in field order.
        const GPU_FULL_SRC: &str = include_str!("gpu_plan.rs");
        let declaration = GPU_FULL_SRC
            .split_once("pub struct GpuRenderPlan {")
            .and_then(|(_, rest)| rest.split_once('}'))
            .map(|(fields, _)| fields)
            .expect("GpuRenderPlan declaration not found; this scan is not reading what it thinks");
        let cluster_at = declaration
            .find("pub cluster_instances")
            .expect("cluster_instances field not found in the declaration");
        let nodes_at = declaration
            .find("pub node_instances")
            .expect("node_instances field not found in the declaration");
        assert!(
            cluster_at < nodes_at,
            "cluster_instances must be declared BEFORE node_instances: the field order is the \
             submit order, and a subgraph drawn after its nodes covers them"
        );
    }

    /// A subgraph TITLE reaches the GPU plan, at the corner rather than the centre (bd-dh6cy).
    ///
    /// ⚠️ THE FAILURE MODE HERE IS SILENT, which is why this asserts a quad COUNT first. The glyph
    /// loop does `let Some(cell) = glyph_atlas.cell(glyph) else { continue }`, so if the atlas were
    /// still built from node labels alone, every title glyph would be skipped and the plan would
    /// carry a tidy zero-quad run that looks like a title nobody typed.
    #[test]
    fn a_subgraph_title_reaches_the_gpu_plan_at_its_corner() {
        let ir = fm_parser::parse(
            "flowchart TD\n  subgraph one[Group One]\n    a[A]\n    b[B]\n  end\n  a --- b\n",
        )
        .ir;
        let layout = fm_layout::layout_diagram(&ir);
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);

        let title_runs: Vec<&super::GpuTextRun> = plan
            .text_runs
            .iter()
            .filter(|run| run.source == super::GpuTextSource::Cluster)
            .collect();
        assert_eq!(
            title_runs.len(),
            1,
            "expected exactly one cluster title run"
        );
        assert!(
            title_runs[0].quad_count >= 5,
            "the title emitted {} quads for 'Group One'; a glyph missing from the atlas is skipped \
             silently, so a low count here means the title is not renderable",
            title_runs[0].quad_count
        );

        // CORNER, NOT CENTRE. Centring a subgraph title the way node labels are centred puts it in
        // the middle of its own box, on top of the nodes it contains — right text, wrong picture,
        // and a count-only assertion would never notice.
        let cluster = &layout.clusters[0];
        let first = &plan.text_quads[title_runs[0].first_quad as usize];
        let cluster_centre_x = cluster.bounds.x + (cluster.bounds.width * 0.5);
        assert!(
            first.center[0] < cluster_centre_x,
            "the title starts at {} which is not left of the cluster centre {cluster_centre_x}",
            first.center[0]
        );
        assert!(
            first.center[1] < cluster.bounds.y + (cluster.bounds.height * 0.5),
            "the title sits below the cluster's vertical midpoint; it belongs at the top"
        );

        // The run's index means a CLUSTER here. Resolving it against ir.nodes would be the
        // wrong-lookup-key defect, which is what `source` exists to prevent.
        assert_eq!(title_runs[0].node_index, cluster.cluster_index as u32);
    }

    /// The Canvas2D pass and the GPU plan must AGREE on a declared value, not merely each honour it.
    ///
    /// Five channels reached the GPU one at a time (stroke width a3157251, label colour 58564713,
    /// opacity a2b268c5, font size 54d5f637, cluster styling f5769ac8), and each has its own test
    /// asserting that surface carries the declaration. None of them compares the two surfaces, so
    /// both could honour the same `style` directive and still disagree — different default, different
    /// parse, different clamp — and every existing test would pass. That is exactly how bd-lvj3
    /// started: two renderers, each locally correct by its own tests, disagreeing about one document.
    ///
    /// The structural gate above asks whether the GPU plan MENTIONS each resolver. This asks whether
    /// the two surfaces produce the same ANSWER, which is the stronger claim and the one a user sees.
    #[test]
    fn the_canvas_and_the_gpu_plan_agree_on_a_declared_fill() {
        let ir = fm_parser::parse("flowchart TD\n  a[Alpha]\n  style a fill:#ff0000\n").ir;
        let layout = fm_layout::layout_diagram(&ir);

        // GPU side: the instance's fill, as linear RGBA.
        let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
        let gpu_fill = plan
            .node_instances
            .first()
            .map(|instance| instance.fill)
            .expect("no node instance, so this comparison has nothing to compare");

        // Raster side: the fill styles the canvas actually set, parsed through the SAME helper the
        // plan uses. Comparing the STRING to the floats would compare spellings rather than colours
        // and would fail on `#ff0000` against `rgb(255,0,0)` while both are correct.
        let mut context = crate::MockCanvas2dContext::new(1200.0, 900.0);
        crate::render_to_canvas(&ir, &mut context, &crate::CanvasRenderConfig::default());
        let ops = format!("{:?}", context.operations());
        let mut canvas_fills = Vec::new();
        let mut rest = ops.as_str();
        while let Some(at) = rest.find("SetFillStyle(\"") {
            rest = &rest[at + "SetFillStyle(\"".len()..];
            if let Some(end) = rest.find('"') {
                if let Some(rgba) = super::parse_paint_rgba(&rest[..end]) {
                    canvas_fills.push(rgba);
                }
                rest = &rest[end..];
            }
        }

        assert!(
            !canvas_fills.is_empty(),
            "the canvas set no parseable fill, so this proves nothing about agreement"
        );
        assert!(
            canvas_fills.iter().any(|fill| {
                fill.iter()
                    .zip(gpu_fill.iter())
                    .all(|(a, b)| (a - b).abs() < 0.001)
            }),
            "no canvas fill matches the GPU instance fill {gpu_fill:?}; the two surfaces honour the \
             same declaration differently"
        );

        // CONTROL: the agreement must be on the DECLARED colour, not on a shared default. Without
        // this, two surfaces that both ignored the directive would agree perfectly on white.
        assert!(
            gpu_fill[0] > 0.9 && gpu_fill[1] < 0.1 && gpu_fill[2] < 0.1,
            "the agreed colour is not the declared red: {gpu_fill:?}"
        );
    }

    #[test]
    fn flowchart_role_paints_match_the_canvas_in_gpu_geometry() {
        let config = crate::CanvasRenderConfig::default();
        for (prefix, declaration, semantic) in [
            ("", "A{Decision}", true),
            ("", "A([Terminal])", true),
            ("", "A[(Storage)]", true),
            ("", "A@{shape: cloud, label: Cloud}", true),
            ("", "A[Process]", false),
            ("%%{init: {'theme':'monochrome'}}%%\n", "A{Decision}", false),
        ] {
            for style in ["", "style A fill:#ff0000", "style A stroke:#008800"] {
                let source = format!("{prefix}flowchart TD\n{declaration}\n{style}\n");
                let ir = fm_parser::parse(&source).ir;
                assert_eq!(ir.nodes.len(), 1, "the fixture must have exactly one node");
                let layout = fm_layout::layout_diagram(&ir);
                let plan = GpuRenderPlan::from_layout(&ir, &layout, 1.0);
                let (planned_fill, planned_stroke) = plan.node_instances.first().map_or_else(
                    || {
                        (
                            plan.node_fill_triangles
                                .first()
                                .expect("planned node fill")
                                .color,
                            plan.node_border_segments
                                .first()
                                .expect("planned node border")
                                .color,
                        )
                    },
                    |instance| (instance.fill, instance.stroke),
                );

                let mut context = crate::MockCanvas2dContext::new(800.0, 600.0);
                crate::render_to_canvas(&ir, &mut context, &config);
                let mut fill = None;
                let mut stroke = None;
                let mut painted_fill = None;
                let mut painted_stroke = None;
                for operation in context.operations() {
                    match operation {
                        crate::DrawOperation::SetFillStyle(color) => {
                            fill = super::parse_paint_rgba(color);
                        }
                        crate::DrawOperation::SetStrokeStyle(color) => {
                            stroke = super::parse_paint_rgba(color);
                        }
                        crate::DrawOperation::Fill | crate::DrawOperation::FillRect(..)
                            if painted_fill.is_none() =>
                        {
                            painted_fill = fill;
                        }
                        crate::DrawOperation::Stroke | crate::DrawOperation::StrokeRect(..)
                            if painted_stroke.is_none() =>
                        {
                            painted_stroke = stroke;
                        }
                        _ => {}
                    }
                }
                assert_eq!(
                    planned_fill,
                    painted_fill.expect("actual shape fill"),
                    "{source}"
                );
                assert_eq!(
                    planned_stroke,
                    painted_stroke.expect("actual shape stroke"),
                    "{source}"
                );
                if style.is_empty() {
                    assert_eq!(planned_fill != super::DEFAULT_NODE_FILL_RGBA, semantic);
                    assert_eq!(planned_stroke != super::DEFAULT_NODE_STROKE_RGBA, semantic);
                } else if style.contains("fill:") {
                    assert_eq!(planned_fill, super::parse_paint_rgba("#ff0000").unwrap());
                } else {
                    assert_eq!(planned_stroke, super::parse_paint_rgba("#008800").unwrap());
                }
            }
        }
    }

    /// Scene path markers carry the same UML endpoint shape that the SVG backend renders.
    #[test]
    fn scene_path_markers_match_the_svg_reference_output() {
        fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
            tag.split_once(&format!(" {name}=\""))
                .and_then(|(_, value)| value.split_once('"').map(|(value, _)| value))
        }

        for (link, slot, other_slot, at_start) in [
            ("o--", "marker-start", "marker-end", true),
            ("--o", "marker-end", "marker-start", false),
        ] {
            let ir = fm_parser::parse(&format!(
                "classDiagram\n  class Owner\n  class Part\n  Owner {link} Part : owns\n",
            ))
            .ir;
            let layout = fm_layout::layout_diagram(&ir);
            let scene = fm_layout::build_render_scene(&ir, &layout);
            let svg = fm_render_svg::render_scene_to_svg(
                &scene,
                &fm_render_svg::SvgRenderConfig::default(),
            );
            let edge = svg
                .split('<')
                .filter_map(|element| element.split_once('>').map(|(tag, _)| tag))
                .find(|tag| {
                    tag.starts_with("path ")
                        && attribute(tag, "data-fm-source-kind") == Some("edge")
                        && attribute(tag, "data-fm-source-index") == Some("0")
                })
                .expect("SVG reference must draw the relationship shaft");
            let marker_id = attribute(edge, slot)
                .and_then(|reference| reference.strip_prefix("url(#"))
                .and_then(|reference| reference.strip_suffix(')'))
                .expect("SVG relationship must reference its aggregation marker");
            assert_eq!(attribute(edge, other_slot), None, "{link}: {edge}");
            let definition = svg
                .split("<marker ")
                .find(|fragment| fragment.starts_with(&format!("id=\"{marker_id}\"")))
                .and_then(|fragment| fragment.split_once("</marker>").map(|(marker, _)| marker))
                .expect("the referenced aggregation definition must exist");
            let (marker_tag, content) = definition.split_once('>').unwrap();
            assert_eq!(attribute(marker_tag, "orient"), Some("auto-start-reverse"));
            assert_eq!(attribute(marker_tag, "markerUnits"), Some("strokeWidth"));
            for (name, expected) in [
                ("markerWidth", "8"),
                ("markerHeight", "8"),
                ("refX", "8"),
                ("refY", "4"),
            ] {
                assert_eq!(
                    attribute(marker_tag, name),
                    Some(expected),
                    "{link}: {name}"
                );
            }
            let glyph = content
                .split('<')
                .filter_map(|element| element.split_once('>').map(|(tag, _)| tag))
                .find(|tag| tag.starts_with("path "))
                .expect("aggregation marker must draw a diamond path");
            assert_eq!(attribute(glyph, "d"), Some("M4 0 L8 4 L4 8 L0 4 Z"));
            assert_eq!(attribute(glyph, "fill"), Some("none"));
            let stroke = attribute(edge, "stroke").expect("relationship stroke paint");
            assert_eq!(attribute(glyph, "stroke"), Some(stroke));
            assert_eq!(attribute(glyph, "stroke-width"), Some("1"));

            let plan = GpuRenderPlan::from_layout_and_scene(&ir, &layout, &scene, 1.0);
            assert_eq!(plan.arrowheads.len(), 1, "{link}");
            let marker = plan
                .arrowheads
                .iter()
                .find(|marker| marker.kind == super::GpuMarkerKind::DiamondOpen as u32)
                .expect("GPU plan omitted the SVG aggregation marker");
            assert_eq!(marker.edge_index, 0);
            assert_eq!(marker.fill, super::DEFAULT_NODE_FILL_RGBA);
            assert!(marker.size > 0.0);
            let endpoint = if at_start {
                layout.edges[0].points.first()
            } else {
                layout.edges[0].points.last()
            }
            .unwrap();
            assert_eq!(marker.position, [endpoint.x, endpoint.y], "{link}");
        }
    }
}
