use std::{borrow::Cow, collections::BTreeMap, iter::Peekable, str::CharIndices};

mod node_links;
use node_links::DotNodeLinks;

use fm_core::{
    ArrowType, DiagramType, GraphDirection, IrConstraint, IrEdgeEndpointMarker,
    IrEdgeEndpointMarkers, IrStyleTarget, NodeShape, Span,
};
use memchr::memchr2;

use crate::{DetectionMethod, ParseResult, ir_builder::IrBuilder};

#[must_use]
pub fn looks_like_dot(input: &str) -> bool {
    // DOT graphs are brace-delimited, so an input with no braces cannot be DOT. Bail
    // before `strip_all_comments`, which collects the whole input into a `Vec<char>` and
    // rescans it — wasteful on every parse of the common Mermaid flowchart (no braces).
    // Output-identical: comment stripping only removes characters, so a brace in the
    // cleaned text implies a brace in the raw input.
    let bytes = input.as_bytes();
    if !bytes.contains(&b'{') || !bytes.contains(&b'}') {
        return false;
    }
    // Every DOT header is `graph` / `digraph` / `strict [di]graph` — all contain "graph", and DOT
    // keywords are case-insensitive (`dot_header_kind` matches them case-insensitively). So a real DOT file
    // ALWAYS contains "graph" somewhere in its raw text. Class/state diagrams have `{ }` braces but no
    // `graph` keyword, so this cheap substring pre-guard short-circuits the expensive
    // `strip_all_comments` (whole-input `Vec<char>` collect + rescan) that dominated their detection.
    // Output-identical: comment stripping never introduces a `graph` substring that wasn't there.
    if !contains_ignore_ascii_case(bytes, b"graph") {
        return false;
    }
    let cleaned = strip_all_comments_cow(input);
    // A leading `%%{init: …}%%` is Mermaid metadata, not the start of the document's grammar, so the
    // header scan looks past it (bd-mqmx2). Without this a DOT file opening with a directive had no
    // recognisable header and was handed to the Mermaid parser, which cost it an edge and a node.
    if dot_header_kind(strip_leading_mermaid_directives(cleaned.as_ref())).is_none() {
        return false;
    }
    // `dot_header_kind` proved the body-opening `{` sits where the grammar puts it. The body must
    // also CLOSE: a well-formed DOT file ends with the body's closing `}` (modulo whitespace).
    // This resolves the residual `graph`-header ambiguity: `graph\n  A{decision} --> B` parses as
    // a DOT header (graph named `A`) up to the brace, but a Mermaid flowchart keeps writing
    // statements after its brace-shaped node, so the text does not end on `}`.
    let trimmed = cleaned.trim_end();
    if trimmed.ends_with('}') {
        return true;
    }
    // ⚠️ A TRAILING `%%{…}%%` DIRECTIVE IS NOT A GRAPH STATEMENT (bd-pdz8z). `strip_all_comments`
    // removes DOT's own comment forms and knows nothing about Mermaid's, so any directive appended
    // to a DOT document left the text ending in `%%` and this check said "not DOT". The document
    // then went to the Mermaid parser, which is far worse than the deck leak that surfaced it:
    // measured on `digraph G { a -> b }` plus one directive, the graph came back with ONE node
    // instead of two — the edge and a node were simply gone.
    //
    // Re-checking after dropping trailing directive lines makes a metadata directive unable to
    // change WHAT KIND of graph the document is, which is the property that was actually broken.
    // It cannot loosen the disambiguation above: `graph\n  A{decision} --> B` still ends on `B`
    // once its directives are dropped, so it is still not DOT.
    //
    // Reached only when the cheap check has already failed, so the common case — a real DOT file
    // ending on its brace, or anything that is not DOT at all — pays nothing for this.
    strip_trailing_mermaid_directives(trimmed).ends_with('}')
}

/// The input with any LEADING Mermaid `%%…%%` directive lines removed.
///
/// Mermaid documents routinely open with `%%{init: …}%%`, and a DOT document pasted into the same
/// pipeline reasonably may too. Before this, such a document lost its DOT header to the scan and
/// went to the Mermaid parser — measured on `%%{init: …}%%` before `digraph G { a -> b }`: ONE node
/// and ZERO edges, the same silent destruction the trailing case caused (bd-mqmx2, bd-pdz8z).
///
/// Only whole leading directive lines are dropped, so the first real statement is untouched.
fn strip_leading_mermaid_directives(input: &str) -> &str {
    let mut rest = input.trim_start();
    loop {
        let Some(line) = rest.lines().next() else {
            return rest;
        };
        let trimmed = line.trim();
        if !trimmed.starts_with("%%") {
            return rest;
        }

        // Deck directives are the one Mermaid directive family that supports multiline blocks.
        // Reuse the parser's bounded scanner so the DOT routing path and the Mermaid lexical pass
        // agree on the exact closing line. The old line-at-a-time loop removed only the opener and
        // left the payload in front of the DOT header.
        if trimmed.starts_with("%%{") && !trimmed.ends_with("}%%") {
            let scan = crate::mermaid_parser::scan_multiline_deck_directives(rest);
            let Some(block) = scan.blocks.first().filter(|block| block.start_byte == 0) else {
                // An unterminated or oversized block is not safe to discard as metadata.
                return rest;
            };
            rest = rest[block.end_byte..].trim_start();
            continue;
        }

        let cut = rest.find('\n').map_or(rest.len(), |index| index + 1);
        rest = rest[cut..].trim_start();
    }
}

/// Only text after the graph's closing brace can be a footer. A DOT string or HTML
/// label can itself contain entire lines spelling an open or closed deck directive.
fn strip_trailing_mermaid_directives(input: &str) -> &str {
    let rest = input.trim_end();
    if !rest.contains("%%") {
        return rest;
    }
    let graph = strip_leading_mermaid_directives(rest);
    let Some((_, Some(close))) = dot_body_bounds(graph) else {
        return rest;
    };
    let after_brace = &graph[close + 1..];
    let Some((same_line, footer)) = after_brace.split_once('\n') else {
        return rest;
    };
    if !same_line.trim().is_empty() {
        return rest;
    }
    let remainder = strip_leading_mermaid_directives(footer);
    // Once the graph is closed an oversized or unterminated deck still belongs to
    // the footer. Report the bounded scanner's error and preserve the completed graph.
    if remainder.is_empty()
        || remainder
            .lines()
            .next()
            .is_some_and(|line| crate::mermaid_parser::is_multiline_deck_start(line.trim()))
    {
        &rest[..rest.len() - graph.len() + close + 1]
    } else {
        rest
    }
}

/// Graph text occupies one contiguous range between leading and trailing metadata.
fn graph_range(source: &str) -> std::ops::Range<usize> {
    let head_and_graph = strip_trailing_mermaid_directives(source);
    let graph = strip_leading_mermaid_directives(head_and_graph);
    head_and_graph.len() - graph.len()..head_and_graph.len()
}

/// Byte-aligned view for the source editor. Quoted labels, HTML and comments can
/// contain whole lines resembling directives; none of that text is deck metadata.
pub(crate) fn outer_directive_source(source: &str) -> String {
    let cleaned = strip_all_comments(source, true);
    let range = graph_range(&cleaned);
    crate::mermaid_parser::blank_source_ranges(&cleaned, std::iter::once(range)).into_owned()
}

/// Case-insensitive ASCII substring test (`needle` is a short ASCII literal). Scans byte windows,
/// short-circuiting on the first match; each window compare rejects on the first differing byte.
fn contains_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

// Many-to-many endpoint sets can describe quadratically more edges than source tokens.
// Explicit edges and single-sided fans grow linearly and do not consume this allowance.
const DOT_SET_PRODUCT_EDGE_LIMIT: usize = 16_384;

#[must_use]
pub fn parse_dot(input: &str) -> ParseResult {
    parse_dot_with_deck(input, None)
}

pub(crate) fn parse_dot_with_deck(input: &str, deck: Option<&serde_json::Value>) -> ParseResult {
    parse_dot_with_set_budget(input, DOT_SET_PRODUCT_EDGE_LIMIT, deck)
}

fn parse_dot_with_set_budget(
    input: &str,
    mut remaining_set_edges: usize,
    deck: Option<&serde_json::Value>,
) -> ParseResult {
    let mut builder = IrBuilder::new(DiagramType::Flowchart);
    // Mermaid init directives apply to a DOT document too (bd-mqmx2). Run against the ORIGINAL
    // text, before the directive lines are stripped below — otherwise routing a directive-carrying
    // document correctly to this parser would silently ignore the directive, which is the same
    // class of quiet drop as sending the document to the wrong parser in the first place.
    crate::mermaid_parser::parse_init_directives(input, &mut builder);
    // Trailing Mermaid directives are not graph statements, and `extract_body` below spans the
    // first `{` to the LAST `}` — so a `%%{deck: {…}}%%` tail would extend the body over its own
    // braces and invent nodes out of the directive's text (bd-pdz8z). Same helper detection used to
    // decide this is DOT at all, so the two cannot disagree about where the document ends.
    let has_directives = input.contains("%%{");
    let cleaned_source = strip_all_comments(input, has_directives);
    let graph = graph_range(&cleaned_source);
    let cleaned = &cleaned_source[graph.clone()];
    if has_directives
        && (cleaned_source[..graph.start].contains("%%{")
            || cleaned_source[graph.end..].contains("%%{"))
    {
        let metadata =
            crate::mermaid_parser::blank_source_ranges(&cleaned_source, std::iter::once(graph));
        let scan = crate::mermaid_parser::scan_multiline_deck_directives(&metadata);
        crate::mermaid_parser::report_deck_scan_errors(&scan, &mut builder);
        crate::mermaid_parser::parse_deck_directives(&metadata, &scan, &mut builder);
    }
    let directed = is_directed_graph_cleaned(cleaned);
    // Strictness belongs to the graph, including edges declared in nested scopes. Node IDs,
    // rather than source spelling or labels, identify an edge; ordinary DOT remains a multigraph.
    let mut strict_edges = (dot_header_kind(cleaned).is_some()
        && strip_dot_keyword(cleaned.trim_start(), "strict").is_some())
    .then(BTreeMap::new);
    let body = extract_body(cleaned);
    let normalized_body_storage;
    let normalized_body = if dot_body_needs_normalization(body) {
        normalized_body_storage = normalize_dot_body(body);
        normalized_body_storage.as_str()
    } else {
        body
    };
    let mut active_clusters: Vec<usize> = Vec::new();
    let mut active_subgraphs: Vec<usize> = Vec::new();
    // One record per open `{`, so a `}` pops exactly what its own brace opened. An anonymous group
    // (`{ a; b; }`, and the `{ rank=same; … }` idiom) opens no cluster and no subgraph; before this
    // stack existed, its closing brace popped the ENCLOSING cluster, and every node after it
    // silently fell outside the cluster it was written inside.
    let mut brace_scopes: Vec<DotBraceScope> = Vec::new();
    let mut defaults = DotDefaults::default();
    let mut node_visuals = Vec::new();
    let mut awaiting_subgraph_brace = false;

    for (index, line) in normalized_body.lines().enumerate() {
        let line_number = index + 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        for statement in split_dot_by(trimmed, ";") {
            let close_count = statement.chars().take_while(|ch| *ch == '}').count();
            for _ in 0..close_count {
                close_dot_brace_scope(
                    &mut brace_scopes,
                    &mut active_clusters,
                    &mut active_subgraphs,
                    &mut defaults,
                    line_number,
                    line,
                    &mut builder,
                );
            }
            let statement = statement.trim_start_matches('}').trim();
            if statement.is_empty() {
                continue;
            }
            // The named subgraph declaration already pushed its scope. Its following
            // opening brace must not push an anonymous scope above it.
            if std::mem::take(&mut awaiting_subgraph_brace) && statement == "{" {
                continue;
            }
            if statement == "{" {
                brace_scopes.push(DotBraceScope {
                    saved_defaults: defaults.clone(),
                    ..DotBraceScope::default()
                });
                continue;
            }
            // Both `key=value` and `graph [key=value]` describe graph attributes. Dispatch
            // them through the same handler so titles, spacing, routing and rank constraints
            // do not disappear merely because a producer uses the attribute-list spelling.
            if let Some(key) = parse_dot_graph_attribute_key(statement) {
                let (_, value) = statement
                    .split_once('=')
                    .expect("graph attribute assignment");
                apply_dot_graph_attribute(
                    key,
                    value,
                    DotGraphAttributeContext {
                        active_clusters: &active_clusters,
                        active_subgraphs: &active_subgraphs,
                        line_number,
                        source_line: line,
                    },
                    &mut brace_scopes,
                    &mut builder,
                );
                continue;
            }

            // Record the group's node references before dispatching, so the same-rank constraint
            // names them. Node references are the form real `rank=same` groups use; an edge written
            // inside the group still becomes an edge, but its endpoints are not collected.
            if brace_scopes.iter().any(|scope| scope.same_rank.is_some())
                && let Some(node) = parse_dot_node_fragment(statement)
            {
                for scope in &mut brace_scopes {
                    if let Some(members) = scope.same_rank.as_mut()
                        && !members.contains(&node.id)
                    {
                        members.push(node.id.clone());
                    }
                }
            }

            if let Some((cluster_key, cluster_title, opens_scope)) =
                parse_subgraph_start(statement, line_number)
            {
                // Use the cluster_key directly for named clusters to allow merging.
                // For anonymous ones, the key already includes the line number.
                let lookup_key = cluster_key.clone();

                let mut scope = DotBraceScope {
                    saved_defaults: defaults.clone(),
                    ..DotBraceScope::default()
                };
                if let Some(cluster_index) = builder.ensure_cluster(
                    &lookup_key,
                    cluster_title.as_deref(),
                    span_for(line_number, line),
                ) {
                    let parent_subgraph = active_subgraphs.last().copied();
                    let subgraph_index = builder.ensure_subgraph(
                        &lookup_key,
                        &cluster_key,
                        cluster_title.as_deref(),
                        span_for(line_number, line),
                        parent_subgraph,
                        Some(cluster_index),
                    );
                    if opens_scope {
                        active_clusters.push(cluster_index);
                        scope.pushed_cluster = true;
                        if let Some(subgraph_index) = subgraph_index {
                            active_subgraphs.push(subgraph_index);
                            scope.pushed_subgraph = true;
                        }
                    }
                }
                // Record the scope whenever the brace opened, even if the cluster could not be
                // created: the `}` is coming either way, and a missing record would make it unwind
                // an enclosing scope instead.
                if opens_scope {
                    brace_scopes.push(scope);
                    awaiting_subgraph_brace = true;
                }
                continue;
            }

            // `graph [...]`, `node [...]` and `edge [...]` set DEFAULTS for everything that follows.
            // They must be consumed BEFORE the node parser, which otherwise reads the keyword as a
            // node id and adds a phantom box labelled `graph`/`node`/`edge` to the diagram — a
            // visible stray shape in any DOT file that sets defaults, which is most of them.
            // The keyword must be followed by whitespace or `[`, so a node named `graphite` is
            // untouched, and a statement containing an edge operator is left to the edge parser
            // rather than silently dropped.
            let lower = statement.trim().to_ascii_lowercase();
            let is_graph_defaults = lower.starts_with("graph ")
                || lower.starts_with("graph[")
                || lower.starts_with("graph\t");
            let is_defaults_statement = is_graph_defaults
                || lower.starts_with("edge ")
                || lower.starts_with("edge[")
                || lower.starts_with("edge\t")
                || lower.starts_with("node ")
                || lower.starts_with("node[")
                || lower.starts_with("node\t");
            if is_defaults_statement && find_edge_operator(statement).is_none() {
                if is_graph_defaults {
                    if let Some((_, attributes)) = statement.split_once('[') {
                        // One effective value per attribute, including repeated bracket groups.
                        // Resolve before applying: an earlier rank=same cannot survive a later
                        // unsupported rank value in this same statement.
                        let attributes: BTreeMap<_, _> = DotAttributeIter::new(attributes)
                            .map(|(key, value)| (key.to_ascii_lowercase(), value))
                            .collect();
                        for (key, value) in attributes {
                            apply_dot_graph_attribute(
                                &key,
                                &value,
                                DotGraphAttributeContext {
                                    active_clusters: &active_clusters,
                                    active_subgraphs: &active_subgraphs,
                                    line_number,
                                    source_line: line,
                                },
                                &mut brace_scopes,
                                &mut builder,
                            );
                        }
                    }
                    continue;
                }
                // `node [shape=…]` and `edge [style=…]` set defaults for everything that FOLLOWS in
                // this scope. A later statement of the same kind overrides only the attribute it
                // names, matching DOT, where each default statement updates the current set.
                if lower.starts_with("node") {
                    if let Some(label) = extract_dot_attribute_raw(statement, "label")
                        && parse_dot_label_text(&label).is_some()
                    {
                        // Keep the raw value until node creation so Graphviz's default \N
                        // is expanded for each node, including implicit edge endpoints.
                        defaults.node_label = Some(label.into_owned());
                    }
                    if let Some(shape) = extract_dot_attribute_raw(statement, "shape")
                        .as_deref()
                        .and_then(parse_dot_shape_value)
                    {
                        defaults.node_shape = Some(shape);
                    }
                    if let Some((_, attrs)) = statement.split_once('[') {
                        DotNodeLinks::update(&mut defaults.node_links, attrs);
                    }
                    let colors = DotNodeColors::parse_node(statement, line_number, &mut builder);
                    if !colors.is_empty() {
                        defaults.node_colors = colors.resolved_over(&defaults.node_colors);
                    }
                } else if lower.starts_with("edge") {
                    if let Some(label) = extract_dot_attribute_raw(statement, "label")
                        .as_deref()
                        .and_then(parse_dot_label_text)
                    {
                        defaults.edge_label = Some(label);
                    }
                    if let Some(min_len) = parse_dot_minlen(statement) {
                        match min_len {
                            DotMinLen::Ranks(ranks) => defaults.edge_min_len = Some(ranks),
                            DotMinLen::SameRankUnsupported => builder.add_warning(format!(
                                "Line {line_number}: DOT minlen=0 asks for both endpoints on one \
                                 rank, which this engine cannot express for an edge; use a \
                                 {{ rank=same; ... }} group instead; the default was ignored"
                            )),
                            DotMinLen::Invalid(text) => builder.add_warning(format!(
                                "Line {line_number}: DOT minlen={text} is not a non-negative \
                                 integer and the default was ignored"
                            )),
                        }
                    }
                    if let Some(style) = parse_dot_edge_style(statement, line_number, &mut builder)
                    {
                        defaults.edge_style = Some(style);
                    }
                    defaults.edge_markers =
                        parse_dot_edge_markers(statement, line_number, &mut builder)
                            .resolved_over(defaults.edge_markers);
                    let visuals = DotNodeColors::parse(statement);
                    if !visuals.is_empty() {
                        defaults.edge_visuals = visuals.resolved_over(&defaults.edge_visuals);
                    }
                }
                continue;
            }

            let ctx = DotStatementContext {
                line_number,
                source_line: line,
                active_clusters: &active_clusters,
                active_subgraphs: &active_subgraphs,
                defaults: &defaults,
            };
            if parse_dot_edge_statement(
                statement,
                directed,
                ctx,
                &mut strict_edges,
                &mut remaining_set_edges,
                &mut node_visuals,
                &mut builder,
            ) {
                continue;
            }
            if parse_dot_node_statement(statement, ctx, &mut node_visuals, &mut builder) {
                continue;
            }

            builder.add_warning(format!(
                "Line {line_number}: unsupported DOT statement: {statement}"
            ));

            builder.add_warning(format!(
                "Line {line_number}: unsupported DOT statement: {statement}"
            ));
        }
    }

    if let Some(strict_edges) = strict_edges {
        // Emit only the final rank requirement for each logical edge. Appending a constraint on
        // every statement would leave an old minlen=3 active after a later minlen=1 update.
        let mut edges: Vec<_> = strict_edges.into_values().collect();
        edges.sort_unstable_by_key(|edge| edge.index);
        for edge in edges {
            if let Some((min_len, span)) = edge.min_len {
                let ir = builder.ir();
                let edge = &ir.edges[edge.index];
                if let (Some(from), Some(to)) = (
                    edge.from.resolved_node_id(&ir.ports),
                    edge.to.resolved_node_id(&ir.ports),
                ) {
                    let constraint = IrConstraint::MinLength {
                        from_id: ir.nodes[from.0].id.clone(),
                        to_id: ir.nodes[to.0].id.clone(),
                        min_len,
                        span,
                    };
                    builder.add_constraint(constraint);
                }
            }
        }
    }

    if builder.node_count() == 0 && builder.edge_count() == 0 {
        builder.add_warning("DOT input contained no parseable nodes or edges");
    }

    // Graphviz substitutions see the final label, even when an edge first declared the node.
    let graph_name = std::cell::OnceCell::new();
    for (index, state) in node_visuals.into_iter().enumerate() {
        if let Some(links) = state.links {
            let name = graph_name.get_or_init(|| {
                dot_header(cleaned)
                    .and_then(|(_, name)| normalize_identifier(name))
                    .unwrap_or_default()
            });
            links.apply(index, name, &mut builder);
        }
    }
    crate::mermaid_parser::finish_deck(deck, &mut builder);
    builder.finish(0.95, DetectionMethod::DotFormat)
}

/// What one `{` opened, so its matching `}` pops exactly that and nothing else.
#[derive(Debug, Default)]
struct DotBraceScope {
    pushed_cluster: bool,
    pushed_subgraph: bool,
    /// `Some` once `rank=same` is seen in this group; accumulates the node ids it names.
    same_rank: Option<Vec<String>>,
    /// The defaults in force when this brace opened, restored when it closes.
    ///
    /// DOT scopes `node [...]` / `edge [...]` defaults to the subgraph that declares them: they
    /// apply to the rest of that subgraph and to nested ones, and revert on exit. Saving the
    /// outer values here is what makes exit revert instead of leaking.
    saved_defaults: DotDefaults,
}

/// `node [...]` / `edge [...]` defaults currently in force.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DotDefaults {
    node_shape: Option<NodeShape>,
    /// Raw label value; node-specific escapes resolve only when a new node is created.
    node_label: Option<String>,
    /// An empty string explicitly resets the default to no edge label.
    edge_label: Option<String>,
    edge_min_len: Option<usize>,
    edge_style: Option<DotEdgeStyle>,
    edge_markers: DotEdgeMarkerAttributes,
    node_links: Option<Box<DotNodeLinks>>,
    node_colors: DotNodeColors,
    edge_visuals: DotNodeColors,
}

/// Raw node attributes must survive repeated declarations: DOT's fill depends on both
/// color and style, so already-converted CSS is insufficient to resolve an update.
#[derive(Default)]
struct DotNodeVisualState {
    links: Option<Box<DotNodeLinks>>,
    effective: DotNodeColors,
    style_ref: Option<usize>,
}

/// A DOT element's visual attributes, resolved together because graphviz's color rules are
/// interdependent and because defaults merge attribute by attribute.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DotNodeColors {
    /// `color=` — the border color and the fallback interior color for filled nodes.
    color: Option<String>,
    /// `fillcolor=` — the interior color, which does not need `style=filled` here.
    fill: Option<String>,
    /// A node's style list is one attribute: an explicit list, including empty, replaces it.
    style: Option<DotNodeStyle>,
    /// `penwidth=` — stroke thickness, in points.
    penwidth: Option<String>,
    /// `fontsize=` — DOT points normalized to CSS pixels at the parser boundary.
    font_size: Option<String>,
    /// `fontname=` — font family.
    font_name: Option<String>,
    /// Label color, independent of shape fill and border color.
    font_color: Option<String>,
}

impl DotNodeColors {
    /// Read every visual attribute off one attribute list.
    fn parse(attributes: &str) -> Self {
        let value = |key: &str| {
            extract_dot_attribute_raw(attributes, key)
                .map(|raw| raw.as_ref().trim().trim_matches(['"', '\'']).to_string())
                .filter(|text| !text.is_empty())
        };
        Self {
            color: value("color"),
            fill: value("fillcolor"),
            style: None,
            penwidth: value("penwidth"),
            font_size: value("fontsize").and_then(|size| parse_dot_font_size(&size)),
            font_name: value("fontname"),
            // A DOT color is one value, never a list of style declarations. Keep CSS
            // functional colors (whose commas are nested) and use the shared value guard.
            font_color: value("fontcolor")
                .filter(|color| !color.contains([';', ':']))
                .and_then(|color| fm_core::sanitize_style_value(&color)),
        }
    }

    fn parse_node(attributes: &str, line_number: usize, builder: &mut IrBuilder) -> Self {
        Self {
            style: parse_dot_node_style(attributes, line_number, builder),
            ..Self::parse(attributes)
        }
    }

    /// Whether this carries nothing, so a caller can skip emitting an empty style.
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Overlay `self` on top of `base`, attribute by attribute.
    ///
    /// Per-attribute rather than all-or-nothing because DOT resolves each independently: a node that
    /// names only `fillcolor` still inherits a default `color`.
    fn resolved_over(&self, base: &Self) -> Self {
        let pick = |mine: &Option<String>, theirs: &Option<String>| {
            mine.clone().or_else(|| theirs.clone())
        };
        Self {
            color: pick(&self.color, &base.color),
            fill: pick(&self.fill, &base.fill),
            style: self.style.or(base.style),
            penwidth: pick(&self.penwidth, &base.penwidth),
            font_size: pick(&self.font_size, &base.font_size),
            font_name: pick(&self.font_name, &base.font_name),
            font_color: pick(&self.font_color, &base.font_color),
        }
    }

    /// The element-independent properties: thickness and typography.
    ///
    /// Font sizes are already normalized to pixels so layout and every renderer read the same
    /// value. DOT `penwidth` is in points while `stroke-width` is unitless SVG user units, so it
    /// remains a bare number — an approximation rather than an exact unit conversion.
    fn push_shared(&self, properties: &mut Vec<String>) {
        if let Some(width) = self.penwidth.as_deref() {
            properties.push(format!("stroke-width:{width}"));
        }
        if let Some(size) = self.font_size.as_deref() {
            properties.push(format!("font-size:{size}"));
        }
        if let Some(family) = self.font_name.as_deref() {
            properties.push(format!("font-family:{family}"));
        }
        if let Some(color) = self.font_color.as_deref() {
            properties.push(format!("color:{color}"));
        }
    }

    /// The CSS an EDGE maps to. `color` is always the stroke: an edge has no interior, so the
    /// `style=filled` rule below does not apply to it.
    fn to_edge_css(&self) -> Option<String> {
        let mut properties: Vec<String> = Vec::new();
        if let Some(color) = self.color.as_deref() {
            properties.push(format!("stroke:{color}"));
        }
        self.push_shared(&mut properties);
        (!properties.is_empty()).then(|| properties.join(","))
    }

    /// The CSS this maps to, or `None` when there is nothing to say.
    ///
    /// Graphviz always uses `color` for the border. Filled nodes also use it for the
    /// interior when they have no explicit `fillcolor`.
    fn to_css(&self) -> Option<String> {
        let mut properties: Vec<String> = Vec::new();
        let fill = match self.fill.as_deref() {
            None if self.style.is_some_and(|style| style.filled) => self.color.as_deref(),
            fill => fill,
        };
        if let Some(fill) = fill {
            properties.push(format!("fill:{fill}"));
        }
        if let Some(color) = self.color.as_deref() {
            properties.push(format!("stroke:{color}"));
        }
        if let Some(style) = self.style {
            if style.bold && self.penwidth.is_none() {
                // Graphviz's bold style is a 2-point border; an explicit penwidth wins.
                properties.push(String::from("stroke-width:2"));
            }
            properties.push(format!(
                "stroke-dasharray:{}",
                match style.line {
                    DotLinePattern::Solid => "none",
                    DotLinePattern::Dashed => "5 5",
                    DotLinePattern::Dotted => "1 3",
                }
            ));
        }
        self.push_shared(&mut properties);
        (!properties.is_empty()).then(|| properties.join(","))
    }
}

/// Graphviz font sizes are points (including its documented `20pt` spelling), while the shared
/// typography pipeline uses CSS pixels: 72 points = 96 pixels. Convert on ingestion so inherited
/// defaults and repeated declarations cannot convert a stored value a second time. Reject sizes
/// outside the shared renderer range, including values too small for layout's f32 measurements.
fn parse_dot_font_size(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    let points = normalized
        .strip_suffix("pt")
        .unwrap_or(&normalized)
        .trim()
        .parse::<f64>()
        .ok()?;
    let pixels = points * (96.0 / 72.0);
    if !pixels.is_finite() || pixels <= 0.0 || pixels > 512.0 || (pixels as f32) <= 0.0 {
        return None;
    }
    Some(format!("{pixels}px"))
}

/// DOT's direction changes endpoint decorations, never the edge's graph orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DotEdgeDirection {
    Forward,
    Back,
    Both,
    None,
}

/// Retain inactive head/tail attributes so a later strict-edge `dir` update can reveal them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DotEdgeMarkerAttributes {
    direction: Option<DotEdgeDirection>,
    head: Option<IrEdgeEndpointMarker>,
    tail: Option<IrEdgeEndpointMarker>,
}

impl DotEdgeMarkerAttributes {
    fn resolved_over(self, defaults: Self) -> Self {
        Self {
            direction: self.direction.or(defaults.direction),
            head: self.head.or(defaults.head),
            tail: self.tail.or(defaults.tail),
        }
    }

    fn resolve(self, directed: bool) -> Option<IrEdgeEndpointMarkers> {
        if self.direction.is_none() && self.head.is_none() && self.tail.is_none() {
            return None;
        }
        let direction = self.direction.unwrap_or(if directed {
            DotEdgeDirection::Forward
        } else {
            DotEdgeDirection::None
        });
        Some(IrEdgeEndpointMarkers {
            source: if matches!(direction, DotEdgeDirection::Back | DotEdgeDirection::Both) {
                self.tail.unwrap_or(IrEdgeEndpointMarker::Arrow)
            } else {
                IrEdgeEndpointMarker::None
            },
            target: if matches!(
                direction,
                DotEdgeDirection::Forward | DotEdgeDirection::Both
            ) {
                self.head.unwrap_or(IrEdgeEndpointMarker::Arrow)
            } else {
                IrEdgeEndpointMarker::None
            },
        })
    }
}

/// The exact DOT shapes supported at both endpoints by every rendering surface. Modifiers and
/// composite shapes must be diagnosed as a whole; e.g. `nonenormal` is not equivalent to `normal`.
fn parse_dot_endpoint_marker(value: &str) -> Option<IrEdgeEndpointMarker> {
    [
        ("normal", IrEdgeEndpointMarker::Arrow),
        ("none", IrEdgeEndpointMarker::None),
        ("dot", IrEdgeEndpointMarker::Circle),
        ("diamond", IrEdgeEndpointMarker::Diamond),
        ("odiamond", IrEdgeEndpointMarker::DiamondOpen),
        ("ediamond", IrEdgeEndpointMarker::DiamondOpen),
        ("onormal", IrEdgeEndpointMarker::TriangleOpen),
        ("empty", IrEdgeEndpointMarker::TriangleOpen),
    ]
    .into_iter()
    .find_map(|(name, marker)| value.eq_ignore_ascii_case(name).then_some(marker))
}

fn parse_dot_edge_markers(
    attributes: &str,
    line_number: usize,
    builder: &mut IrBuilder,
) -> DotEdgeMarkerAttributes {
    let mut markers = DotEdgeMarkerAttributes::default();
    for (key, value) in DotAttributeIter::new(attributes) {
        let value = value.as_ref().trim().trim_matches(['"', '\'']).trim();
        let attribute = if key.eq_ignore_ascii_case("dir") {
            if let Some(direction) = [
                ("forward", DotEdgeDirection::Forward),
                ("back", DotEdgeDirection::Back),
                ("both", DotEdgeDirection::Both),
                ("none", DotEdgeDirection::None),
            ]
            .into_iter()
            .find_map(|(name, direction)| value.eq_ignore_ascii_case(name).then_some(direction))
            {
                markers.direction = Some(direction);
                continue;
            }
            "dir"
        } else if key.eq_ignore_ascii_case("arrowhead") || key.eq_ignore_ascii_case("arrowtail") {
            let is_head = key.eq_ignore_ascii_case("arrowhead");
            if let Some(marker) = parse_dot_endpoint_marker(value) {
                if is_head {
                    markers.head = Some(marker);
                } else {
                    markers.tail = Some(marker);
                }
                continue;
            }
            if is_head { "arrowhead" } else { "arrowtail" }
        } else {
            continue;
        };
        // Keep diagnostics bounded and escape control characters; values can be arbitrary input.
        let mut preview: String = value.chars().take(80).collect();
        if preview.len() < value.len() {
            preview.push_str("...");
        }
        builder.add_warning(format!(
            "Line {line_number}: unsupported DOT {attribute} value {preview:?}; \
             that attribute was ignored"
        ));
    }
    markers
}

/// DOT border/edge pattern, independent of weight and visibility.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum DotLinePattern {
    #[default]
    Solid,
    Dashed,
    Dotted,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DotNodeStyle {
    line: DotLinePattern,
    bold: bool,
    invisible: bool,
    filled: bool,
}

fn parse_dot_node_style(
    attributes: &str,
    line_number: usize,
    builder: &mut IrBuilder,
) -> Option<DotNodeStyle> {
    let value = extract_dot_attribute_raw(attributes, "style")?;
    let value = value.as_ref().trim().trim_matches(['"', '\'']);
    let mut style = DotNodeStyle::default();
    for token in value
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        match token.to_ascii_lowercase().as_str() {
            "solid" => style.line = DotLinePattern::Solid,
            "dashed" => style.line = DotLinePattern::Dashed,
            "dotted" => style.line = DotLinePattern::Dotted,
            "bold" => style.bold = true,
            "invis" | "invisible" => style.invisible = true,
            "filled" => style.filled = true,
            _ => builder.add_warning(format!(
                "Line {line_number}: unsupported DOT node style {token:?} was ignored"
            )),
        }
    }
    Some(style)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct DotEdgeStyle {
    line: DotLinePattern,
    bold: bool,
    invisible: bool,
}

/// A style list replaces the previous list as one DOT attribute. Weight combines with the last
/// solid/dashed/dotted token, while any `invis` token suppresses the entire edge and its labels.
fn parse_dot_edge_style(
    attributes: &str,
    line_number: usize,
    builder: &mut IrBuilder,
) -> Option<DotEdgeStyle> {
    let value = extract_dot_attribute_raw(attributes, "style")?;
    let value = value.as_ref().trim().trim_matches(['"', '\'']);
    let mut style = DotEdgeStyle::default();
    for token in value
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        match token.to_ascii_lowercase().as_str() {
            "solid" => style.line = DotLinePattern::Solid,
            "dashed" => style.line = DotLinePattern::Dashed,
            "dotted" => style.line = DotLinePattern::Dotted,
            "bold" => style.bold = true,
            "invis" => style.invisible = true,
            _ => builder.add_warning(format!(
                "Line {line_number}: unsupported DOT edge style {token:?} was ignored"
            )),
        }
    }
    Some(style)
}

/// The arrow type for an edge, given the graph's directedness and the style in force.
const fn dot_arrow_type(directed: bool, style: Option<DotEdgeStyle>) -> ArrowType {
    if let Some(style) = style {
        if style.invisible {
            return ArrowType::Invisible;
        }
        if style.bold {
            return if directed {
                ArrowType::ThickArrow
            } else {
                ArrowType::ThickLine
            };
        }
        if matches!(style.line, DotLinePattern::Dashed | DotLinePattern::Dotted) {
            return if directed {
                ArrowType::DottedArrow
            } else {
                ArrowType::DottedLine
            };
        }
    }
    if directed {
        ArrowType::Arrow
    } else {
        ArrowType::Line
    }
}

/// Inline dashes keep pattern independent from ArrowType's weight. An explicit solid pattern also
/// clears a former dotted style when a strict graph updates an already-created edge.
fn dot_edge_css(visuals: &DotNodeColors, style: Option<DotEdgeStyle>) -> Option<String> {
    let mut css = visuals.to_edge_css().unwrap_or_default();
    if let Some(style) = style {
        if !css.is_empty() {
            css.push(',');
        }
        css.push_str("stroke-dasharray:");
        css.push_str(match style.line {
            DotLinePattern::Solid => "none",
            DotLinePattern::Dashed => "5 5",
            DotLinePattern::Dotted => "1 3",
        });
    }
    (!css.is_empty()).then_some(css)
}

#[derive(Clone, Copy)]
struct DotGraphAttributeContext<'a> {
    active_clusters: &'a [usize],
    active_subgraphs: &'a [usize],
    line_number: usize,
    source_line: &'a str,
}

/// Apply supported graph attributes identically in assignment and attribute-list syntax.
/// Unknown attributes remain explicit diagnostics, never phantom nodes or silent support claims.
fn apply_dot_graph_attribute(
    key: &str,
    raw_value: &str,
    ctx: DotGraphAttributeContext<'_>,
    brace_scopes: &mut [DotBraceScope],
    builder: &mut IrBuilder,
) {
    let DotGraphAttributeContext {
        active_clusters,
        active_subgraphs,
        line_number,
        source_line,
    } = ctx;
    let value = raw_value.trim().trim_matches(['"', '\'']).trim();
    match key.to_ascii_lowercase().as_str() {
        "label" => {
            if let Some(text) = parse_dot_label_text(raw_value) {
                apply_dot_label_statement(
                    &text,
                    active_clusters,
                    active_subgraphs,
                    line_number,
                    source_line,
                    builder,
                );
            }
        }
        "rankdir" => apply_dot_rankdir(
            parse_dot_rankdir_value(raw_value).ok_or_else(|| value.to_string()),
            line_number,
            builder,
        ),
        "rank" if value.eq_ignore_ascii_case("same") => {
            if let Some(scope) = brace_scopes.last_mut() {
                scope.same_rank.get_or_insert_with(Vec::new);
            } else {
                builder.add_warning(format!(
                    "Line {line_number}: rank=same outside a group has no effect; \
                     wrap the nodes in braces, as in {{ rank=same; a; b; }}"
                ));
            }
        }
        "rank" => builder.add_warning(format!(
            "Line {line_number}: DOT rank={value} is not supported and was ignored; \
             only rank=same constrains layout"
        )),
        "bgcolor" if active_clusters.is_empty() => {
            if !value.is_empty() {
                builder.insert_theme_variable("background".to_string(), value.to_string());
            }
        }
        "bgcolor" => builder.add_warning(format!(
            "Line {line_number}: DOT bgcolor inside a subgraph sets that cluster's fill, \
             which is not supported; it was ignored rather than applied to the whole diagram"
        )),
        "nodesep" => apply_dot_spacing(value, "nodesep", line_number, builder, |builder, units| {
            builder.set_node_spacing(units);
        }),
        "ranksep" => apply_dot_spacing(value, "ranksep", line_number, builder, |builder, units| {
            builder.set_rank_spacing(units);
        }),
        "splines" => match fm_core::MermaidEdgeRoutingHint::from_dot_splines(value) {
            Some(hint) => builder.set_edge_routing_hint(hint),
            None => builder.add_warning(format!(
                "Line {line_number}: DOT splines={value} is not recognized and was ignored; \
                 expected ortho, polyline, line, curved, spline, true, or false"
            )),
        },
        _ => builder.add_warning(format!(
            "Line {line_number}: DOT graph attribute '{key}' is not supported and was ignored"
        )),
    }
}

/// Recognize a bare `key=value` graph-attribute statement and return its key.
///
/// Per the DOT grammar an `ID = ID` at statement position sets a graph attribute. The node parser
/// accepts almost anything as an id and runs late in the dispatch chain, so without this every
/// unimplemented graph attribute became a stray box: `bgcolor=white` drew a node called `bgcolor`.
/// Consuming them generically closes that whole family rather than one attribute at a time.
///
/// The key must be a plain DOT identifier — letters, digits, underscore, or a quoted string — which
/// is what keeps `a [label="x"]` out: its first `=` sits inside an attribute list, so the text before
/// it is not an identifier. A statement carrying an edge operator is also excluded, since `a=b -> c`
/// belongs to the edge parser.
fn parse_dot_graph_attribute_key(statement: &str) -> Option<&str> {
    if find_edge_operator(statement).is_some() {
        return None;
    }
    let (key, _) = statement.split_once('=')?;
    let key = key.trim().trim_matches(['"', '\'']).trim();
    let is_identifier = !key.is_empty()
        && key
            .chars()
            .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '.');
    is_identifier.then_some(key)
}

/// Apply a `label` attribute to the innermost group, or to the diagram at top level.
fn apply_dot_label_statement(
    text: &str,
    active_clusters: &[usize],
    active_subgraphs: &[usize],
    line_number: usize,
    source_line: &str,
    builder: &mut IrBuilder,
) {
    if text.is_empty() {
        let ir = builder.ir_mut();
        if let Some(&index) = active_clusters.last() {
            ir.clusters[index].title = None;
            ir.graph.clusters[index].title = None;
            if let Some(&index) = active_subgraphs.last() {
                ir.graph.subgraphs[index].title = None;
            }
        } else {
            ir.meta.title = None;
        }
        return;
    }
    let span = span_for(line_number, source_line);
    match active_clusters.last() {
        Some(&cluster_index) => {
            builder.set_cluster_title(cluster_index, text, span);
            // Keep the subgraph view in step: a renderer reading subgraph titles must not see a
            // different name from one reading cluster titles.
            if let Some(&subgraph_index) = active_subgraphs.last() {
                builder.set_subgraph_title(subgraph_index, text, span);
            }
        }
        // At top level `label=` is the GRAPH's label, which is the diagram title.
        None => builder.set_title(text.to_string()),
    }
}

/// DOT measures spacing in inches; preserve the layout's established 72-units-per-inch mapping.
const DOT_UNITS_PER_INCH: f64 = 72.0;

/// Convert a DOT inch measurement to whole layout units and hand it to `apply`, or warn.
///
/// `ranksep` also accepts `equally` and a list form (`"0.5 equally"`); only the leading number is
/// used, and a value with no leading number is reported rather than silently ignored.
fn apply_dot_spacing(
    value: &str,
    key: &str,
    line_number: usize,
    builder: &mut IrBuilder,
    apply: impl FnOnce(&mut IrBuilder, u32),
) {
    let leading = value.split_whitespace().next().unwrap_or_default();
    match leading.parse::<f64>() {
        Ok(inches) if inches.is_finite() && inches >= 0.0 => {
            // `round` not `as`: a truncating cast would turn nodesep=0.49 into 35 units rather than
            // the nearer 35.28 -> 35, and would silently floor every fractional request.
            let units = (inches * DOT_UNITS_PER_INCH).round();
            let units = units.clamp(0.0, f64::from(u32::MAX)) as u32;
            apply(builder, units);
        }
        _ => builder.add_warning(format!(
            "Line {line_number}: DOT {key}={value} is not a non-negative number of inches and was \
             ignored"
        )),
    }
}

/// Apply a parsed `rankdir`, or warn about a value that is not one of DOT's four.
fn apply_dot_rankdir(
    rankdir: Result<GraphDirection, String>,
    line_number: usize,
    builder: &mut IrBuilder,
) {
    match rankdir {
        Ok(direction) => builder.set_direction(direction),
        Err(value) => builder.add_warning(format!(
            "Line {line_number}: DOT rankdir={value} is not recognized and was ignored; \
             expected TB, BT, LR, or RL"
        )),
    }
}

/// Close the innermost brace scope: unwind only what it opened, and emit its same-rank constraint.
fn close_dot_brace_scope(
    brace_scopes: &mut Vec<DotBraceScope>,
    active_clusters: &mut Vec<usize>,
    active_subgraphs: &mut Vec<usize>,
    defaults: &mut DotDefaults,
    line_number: usize,
    source_line: &str,
    builder: &mut IrBuilder,
) {
    // A `}` with no recorded scope is unbalanced input, not a reason to unwind a scope some other
    // brace owns — silently popping here is exactly the bug this stack replaced.
    let Some(scope) = brace_scopes.pop() else {
        return;
    };
    // Defaults declared inside the group stop applying at its `}`.
    *defaults = scope.saved_defaults;
    if scope.pushed_cluster {
        let _ = active_clusters.pop();
    }
    if scope.pushed_subgraph {
        let _ = active_subgraphs.pop();
    }
    if let Some(node_ids) = scope.same_rank {
        // One node is already on its own rank, so a single-member group constrains nothing and
        // would only inflate the solver's applied-constraint count.
        if node_ids.len() >= 2 {
            builder.add_constraint(IrConstraint::SameRank {
                node_ids,
                span: span_for(line_number, source_line),
            });
        }
    }
}

fn strip_all_comments_cow(input: &str) -> Cow<'_, str> {
    strip_all_comments(input, false)
}

fn strip_all_comments(input: &str, preserve_offsets: bool) -> Cow<'_, str> {
    if memchr2(b'/', b'#', input.as_bytes()).is_none() {
        return Cow::Borrowed(input);
    }
    Cow::Owned(strip_all_comments_slow(input, preserve_offsets))
}

fn strip_all_comments_slow(input: &str, preserve_offsets: bool) -> String {
    let pad = |out: &mut String, bytes: usize| {
        if preserve_offsets {
            out.extend(std::iter::repeat_n(' ', bytes));
        }
    };
    let mut output = String::with_capacity(input.len());
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut in_multiline_comment = false;
    let mut in_singleline_comment = false;
    let mut html_depth = 0_usize;

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];

        if in_multiline_comment {
            if c == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                in_multiline_comment = false;
                pad(&mut output, 2);
                i += 2;
            } else {
                if c == '\n' {
                    output.push('\n');
                } else {
                    pad(&mut output, c.len_utf8());
                }
                i += 1;
            }
            continue;
        }

        if in_singleline_comment {
            if c == '\n' {
                in_singleline_comment = false;
                output.push('\n');
            } else {
                pad(&mut output, c.len_utf8());
            }
            i += 1;
            continue;
        }

        if let Some(q) = in_quote {
            output.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }

        // Only start comments if not inside an HTML label
        if html_depth == 0 {
            if c == '/' && i + 1 < chars.len() {
                if chars[i + 1] == '/' {
                    in_singleline_comment = true;
                    pad(&mut output, 2);
                    i += 2;
                    continue;
                } else if chars[i + 1] == '*' {
                    in_multiline_comment = true;
                    pad(&mut output, 2);
                    i += 2;
                    continue;
                }
            }

            // DOT considers # a comment if it is the first non-whitespace character on a line.
            if c == '#' {
                // Check if only whitespace precedes it on this line
                let mut is_start_of_line = true;
                let mut j = i;
                while j > 0 {
                    j -= 1;
                    if chars[j] == '\n' {
                        break;
                    }
                    if !chars[j].is_whitespace() {
                        is_start_of_line = false;
                        break;
                    }
                }
                if is_start_of_line {
                    in_singleline_comment = true;
                    pad(&mut output, 1);
                    i += 1;
                    continue;
                }
            }
        }

        if c == '"' || c == '\'' {
            in_quote = Some(c);
        } else if c == '<' {
            html_depth = html_depth.saturating_add(1);
        } else if c == '>' {
            html_depth = html_depth.saturating_sub(1);
        }

        output.push(c);
        i += 1;
    }
    output
}

/// Classify the leading DOT header of comment-stripped input.
///
/// Returns `Some(true)` for `digraph`, `Some(false)` for `graph`, and `None` when the input does
/// not open with a DOT header. The DOT grammar is `[strict] (graph | digraph) [ID] '{' ...`, so
/// the header is recognised only when the body-opening `{` actually follows the optional graph
/// name — possibly on a later line, since DOT is whitespace-insensitive. Checking the keyword
/// alone is not enough: Mermaid's legacy `graph TD` header shares the `graph` keyword, and a
/// flowchart whose *labels* contain braces (`A["uses {binding}"]`) must not be reclassified as
/// DOT just because a brace exists somewhere in the text. Requiring the brace at the grammar's
/// position is what tells the two apart: `graph TD {` is a DOT graph named `TD`, while
/// `graph TD\nA[...]` is Mermaid.
fn dot_header_kind(cleaned_input: &str) -> Option<bool> {
    dot_header(cleaned_input).map(|(directed, _)| directed)
}

fn dot_header(cleaned_input: &str) -> Option<(bool, &str)> {
    let mut cursor = cleaned_input.trim_start();
    if let Some(rest) = strip_dot_keyword(cursor, "strict") {
        // `strict` must be its own word; `strict{` / `strictdigraph` are not headers.
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        cursor = rest.trim_start();
    }
    let (directed, rest) = if let Some(rest) = strip_dot_keyword(cursor, "digraph") {
        (true, rest)
    } else {
        let rest = strip_dot_keyword(cursor, "graph")?;
        (false, rest)
    };
    let name = rest.trim_start();
    let after_id = skip_dot_id(name)?;
    after_id
        .trim_start()
        .starts_with('{')
        .then_some((directed, &name[..name.len() - after_id.len()]))
}

/// Strip a case-insensitive DOT keyword from the front of `text`, requiring a token boundary
/// after it so that `graphTD` or `digraphs` are not mistaken for `graph` / `digraph`.
fn strip_dot_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let head = text.as_bytes().get(..keyword.len())?;
    if !head.eq_ignore_ascii_case(keyword.as_bytes()) {
        return None;
    }
    let rest = &text[keyword.len()..];
    let boundary = rest
        .chars()
        .next()
        .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
    boundary.then_some(rest)
}

/// Skip an optional DOT `ID` at the front of `text` and return what follows it.
///
/// A DOT `ID` is one of: an identifier / numeral (letters, digits, `_`, plus `.` and `-` for
/// numerals), a double-quoted string (with `\"` escapes), or an HTML string delimited by balanced
/// `<` `>`. An absent `ID` returns `text` unchanged; an unterminated quoted or HTML `ID` returns
/// `None` because no well-formed DOT header can follow it.
fn skip_dot_id(text: &str) -> Option<&str> {
    let mut chars = text.char_indices();
    match chars.next() {
        Some((_, '"')) => {
            let mut remainder = skip_dot_quoted_string(text)?;
            // DOT permits `"a" + "b"` concatenation of quoted IDs; every operand must be quoted.
            while let Some(next) = remainder.trim_start().strip_prefix('+') {
                remainder = skip_dot_quoted_string(next.trim_start())?;
            }
            Some(remainder)
        }
        Some((_, '<')) => {
            let mut depth = 1_usize;
            for (idx, ch) in chars {
                match ch {
                    '<' => depth += 1,
                    '>' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(&text[idx + 1..]);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        _ => {
            let end = text
                .char_indices()
                .find(|(_, ch)| !(ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-')))
                .map_or(text.len(), |(idx, _)| idx);
            Some(&text[end..])
        }
    }
}

/// Skip one double-quoted DOT string (with `\"` escapes) at the front of `text`, returning what
/// follows the closing quote. `None` when `text` does not start with `"` or the string never ends.
fn skip_dot_quoted_string(text: &str) -> Option<&str> {
    let mut chars = text.char_indices();
    if !matches!(chars.next(), Some((_, '"'))) {
        return None;
    }
    let mut escaped = false;
    for (idx, ch) in chars {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(&text[idx + 1..]);
        }
    }
    None
}

/// Everything a statement parser needs from the enclosing scope.
///
/// Bundled rather than threaded as separate parameters so that adding the next scoped attribute
/// does not touch every call site — the defaults field is already the second thing to arrive here
/// after the cluster/subgraph stacks.
#[derive(Clone, Copy)]
struct DotStatementContext<'a> {
    line_number: usize,
    source_line: &'a str,
    active_clusters: &'a [usize],
    active_subgraphs: &'a [usize],
    /// Borrowed rather than owned so the context stays `Copy` now that defaults carry color strings.
    defaults: &'a DotDefaults,
}

/// One logical edge in a strict graph. The first declaration fixes its index and orientation;
/// subsequent declarations update attributes without appending IR or graph-edge records.
struct DotStrictEdge {
    index: usize,
    min_len: Option<(usize, Span)>,
    markers: DotEdgeMarkerAttributes,
}

fn parse_dot_edge_statement(
    statement: &str,
    directed: bool,
    ctx: DotStatementContext<'_>,
    strict_edges: &mut Option<BTreeMap<(usize, usize), DotStrictEdge>>,
    remaining_set_edges: &mut usize,
    node_visuals: &mut Vec<DotNodeVisualState>,
    builder: &mut IrBuilder,
) -> bool {
    let DotStatementContext {
        line_number,
        source_line,
        defaults,
        ..
    } = ctx;
    let Some(operator) = find_edge_operator(statement) else {
        return false;
    };

    let mut parts: Vec<&str> = split_dot_by(statement, operator);
    if parts.len() < 2 {
        return false;
    }

    let span = span_for(line_number, source_line);

    // Extract shared attributes from the last part
    let Some(last_part) = parts.last_mut() else {
        return false;
    };
    let (last_fragment, shared_attrs) = split_endpoint_and_attrs(last_part);
    *last_part = last_fragment;

    let label_attribute = shared_attrs.and_then(|attrs| extract_dot_attribute_raw(attrs, "label"));
    let explicit_label = label_attribute.as_deref().and_then(parse_dot_label_text);
    let edge_label = explicit_label.as_deref().or(defaults.edge_label.as_deref());
    let explicit_min_len = shared_attrs.and_then(parse_dot_minlen);
    let default_min_len = defaults.edge_min_len.map(DotMinLen::Ranks);
    // A style on the statement wins over the `edge [style=…]` default, which is what DOT does.
    let explicit_style =
        shared_attrs.and_then(|attrs| parse_dot_edge_style(attrs, line_number, builder));
    let style = explicit_style.or(defaults.edge_style);
    let arrow = dot_arrow_type(operator == "->" || directed, style);
    let explicit_markers = shared_attrs
        .map(|attrs| parse_dot_edge_markers(attrs, line_number, builder))
        .unwrap_or_default();
    let edge_markers = explicit_markers.resolved_over(defaults.edge_markers);
    // Edge visuals resolve the same way node visuals do: per attribute, statement over default.
    let explicit_visuals = shared_attrs.map(DotNodeColors::parse).unwrap_or_default();
    let explicit_css = dot_edge_css(&explicit_visuals, explicit_style);
    let edge_css = dot_edge_css(
        &explicit_visuals.resolved_over(&defaults.edge_visuals),
        style,
    );

    // Each adjacent pair in a chain contributes its own Cartesian product.
    for window in parts.windows(2) {
        let sources = dot_endpoint_members(&window[0]);
        let targets = dot_endpoint_members(&window[1]);
        let mut emit_edges = !sources.is_empty() && !targets.is_empty();
        if sources.len() > 1 && targets.len() > 1 {
            let count = sources.len().checked_mul(targets.len());
            if let Some(remaining) = count.and_then(|n| remaining_set_edges.checked_sub(n)) {
                *remaining_set_edges = remaining;
            } else {
                builder.add_warning(format!(
                    "Line {line_number}: DOT endpoint set product {} × {} exceeds the remaining \
                     budget of {remaining_set_edges} implied edges; this hop was omitted",
                    sources.len(),
                    targets.len(),
                ));
                emit_edges = false;
            }
        }
        if !emit_edges {
            // Empty and over-budget products still declare their endpoint nodes.
            for member in sources.iter().chain(targets.iter()) {
                parse_dot_node_statement(member, ctx, node_visuals, builder);
            }
            continue;
        }
        for (&from_text, &to_text) in sources
            .iter()
            .flat_map(|from| targets.iter().map(move |to| (from, to)))
        {
            let Some(from_node) = parse_dot_node_fragment(from_text) else {
                builder.add_warning(format!(
                    "Line {line_number}: invalid DOT edge source: {from_text}"
                ));
                continue;
            };
            let Some(to_node) = parse_dot_node_fragment(to_text) else {
                builder.add_warning(format!(
                    "Line {line_number}: invalid DOT edge target: {to_text}"
                ));
                continue;
            };

            let from = intern_dot_node(&from_node, from_text, ctx, node_visuals, builder);
            let to = intern_dot_node(&to_node, to_text, ctx, node_visuals, builder);

            if let (Some(from_id), Some(to_id)) = (from, to) {
                let key = if !directed && from_id.0 > to_id.0 {
                    (to_id.0, from_id.0)
                } else {
                    (from_id.0, to_id.0)
                };
                let mut strict_edge = strict_edges.as_mut().map(|edges| {
                    edges.entry(key).or_insert_with(|| DotStrictEdge {
                        index: builder.edge_count(),
                        min_len: None,
                        markers: edge_markers,
                    })
                });
                let edge_index = strict_edge
                    .as_ref()
                    .map_or_else(|| builder.edge_count(), |edge| edge.index);
                let repeated = edge_index < builder.edge_count();
                let markers = if let Some(record) = strict_edge.as_mut() {
                    if repeated {
                        // Repeated strict edges inherit their creation state, including currently
                        // inactive markers; changed defaults affect only newly created edges.
                        record.markers = explicit_markers.resolved_over(record.markers);
                    }
                    record.markers
                } else {
                    edge_markers
                };
                let css = if repeated {
                    // Defaults describe newly created edges only. Repeating an edge is an update,
                    // including label="" to remove a label and style=solid to reset its line family.
                    if label_attribute.is_some() {
                        builder.set_edge_label(edge_index, explicit_label.as_deref(), span);
                    }
                    if let Some(style) = explicit_style {
                        builder.ir_mut().edges[edge_index].arrow =
                            dot_arrow_type(operator == "->" || directed, Some(style));
                    }
                    explicit_css.clone()
                } else {
                    builder.push_edge(from_id, to_id, arrow, edge_label, span);
                    edge_css.clone()
                };
                if let Some(markers) = markers.resolve(directed) {
                    builder.ir_mut().edges[edge_index]
                        .extras_mut()
                        .endpoint_markers = Some(markers);
                }
                if let Some(css) = css {
                    builder.push_style_ref(IrStyleTarget::Link(edge_index), css, span);
                }
                // `minlen` applies to every edge in the statement, including each hop of a chain like
                // `a -> b -> c [minlen=2]`, which is what graphviz does with a shared attribute list.
                let min_len = if repeated {
                    explicit_min_len.as_ref()
                } else {
                    explicit_min_len.as_ref().or(default_min_len.as_ref())
                };
                match min_len {
                    Some(DotMinLen::Ranks(ranks)) => {
                        if let Some(edge) = strict_edge.as_mut() {
                            edge.min_len = (*ranks > 1).then_some((*ranks, span));
                        } else if *ranks > 1 {
                            builder.add_constraint(IrConstraint::MinLength {
                                from_id: from_node.id.clone(),
                                to_id: to_node.id.clone(),
                                min_len: *ranks,
                                span,
                            });
                        }
                    }
                    Some(DotMinLen::SameRankUnsupported) => {
                        if let Some(edge) = strict_edge.as_mut() {
                            edge.min_len = None;
                        }
                        builder.add_warning(format!(
                            "Line {line_number}: DOT minlen=0 asks for both endpoints on one rank, \
                             which this engine cannot express for an edge; use {{ rank=same; \
                             {}; {}; }} instead",
                            from_node.id, to_node.id
                        ));
                    }
                    Some(DotMinLen::Invalid(text)) => {
                        builder.add_warning(format!(
                            "Line {line_number}: DOT minlen={text} is not a non-negative integer and \
                             was ignored"
                        ));
                    }
                    None => {}
                }
            }
        }
    }

    true
}

fn find_edge_operator(statement: &str) -> Option<&'static str> {
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    let mut html_depth = 0_usize;

    let bytes = statement.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        let c = bytes[i];

        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }

        if c == b'"' || c == b'\'' {
            in_quote = Some(c);
            i += 1;
            continue;
        }

        if c == b'<' {
            html_depth = html_depth.saturating_add(1);
            i += 1;
            continue;
        }
        if c == b'>' {
            html_depth = html_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        if html_depth == 0 && c == b'-' {
            match bytes[i + 1] {
                b'>' => return Some("->"),
                b'-' => return Some("--"),
                _ => {}
            }
        }

        i += 1;
    }

    None
}

fn parse_dot_node_statement(
    statement: &str,
    ctx: DotStatementContext<'_>,
    node_visuals: &mut Vec<DotNodeVisualState>,
    builder: &mut IrBuilder,
) -> bool {
    let Some(node) = parse_dot_node_fragment(statement) else {
        return false;
    };
    let _ = intern_dot_node(&node, statement, ctx, node_visuals, builder);
    true
}

/// DOT defaults apply when a node first appears, including as an edge endpoint.
/// Later references retain its original defaults; explicit visual attributes update it.
fn intern_dot_node(
    node: &DotNode,
    source: &str,
    ctx: DotStatementContext<'_>,
    node_visuals: &mut Vec<DotNodeVisualState>,
    builder: &mut IrBuilder,
) -> Option<fm_core::IrNodeId> {
    let existing = builder.node_id_by_key(&node.id);
    let shape = node
        .shape
        .or_else(|| existing.map(|id| builder.ir().nodes[id.0].shape))
        .or(ctx.defaults.node_shape)
        .unwrap_or(NodeShape::Rect);
    let span = span_for(ctx.line_number, ctx.source_line);
    let inherited_label = if existing.is_none() && node.label.is_none() {
        ctx.defaults
            .node_label
            .as_deref()
            .and_then(|value| parse_dot_label_text_for_node(value, Some(&node.id)))
    } else {
        None
    };
    let label = node.label.as_deref().or(inherited_label.as_deref());
    let node_id = builder.intern_node_exact(&node.id, label, shape, span)?;
    if existing.is_some() {
        builder.set_dot_node_attributes(node_id, node.label.as_deref(), node.shape, span);
    }
    add_node_to_active_groups(builder, ctx.active_clusters, ctx.active_subgraphs, node_id);
    let attrs = split_endpoint_and_attrs(source.trim()).1;
    if existing.is_some() && attrs.is_none() {
        return Some(node_id);
    }
    node_visuals.resize_with(builder.node_count(), DotNodeVisualState::default);
    let state = &mut node_visuals[node_id.0];
    if existing.is_none() {
        state.links.clone_from(&ctx.defaults.node_links);
    }
    if let Some(attrs) = attrs {
        DotNodeLinks::update(&mut state.links, attrs);
    }
    let declared = attrs
        .map(|attributes| DotNodeColors::parse_node(attributes, ctx.line_number, builder))
        .unwrap_or_default();
    if existing.is_some() && declared.is_empty() {
        return Some(node_id);
    }
    let base = if existing.is_none() {
        &ctx.defaults.node_colors
    } else {
        &state.effective
    };
    state.effective = declared.resolved_over(base);
    builder.ir_mut().nodes[node_id.0].hidden =
        state.effective.style.is_some_and(|style| style.invisible);
    let css = state.effective.to_css();
    if let Some(index) = state.style_ref {
        // Replace the derived declaration so changing filled -> solid cannot leave a stale
        // fill from an earlier state. The parser only appends style refs, so this index is stable.
        let style = &mut builder.ir_mut().style_refs[index];
        style.style = css.unwrap_or_default();
        style.span = span;
    } else if let Some(css) = css {
        state.style_ref = Some(builder.ir().style_refs.len());
        builder.push_style_ref(IrStyleTarget::Node(node_id), css, span);
    }
    Some(node_id)
}

fn add_node_to_active_groups(
    builder: &mut IrBuilder,
    active_clusters: &[usize],
    active_subgraphs: &[usize],
    node_id: fm_core::IrNodeId,
) {
    for &cluster_index in active_clusters {
        builder.add_node_to_cluster(cluster_index, node_id);
    }
    for &subgraph_index in active_subgraphs {
        builder.add_node_to_subgraph(subgraph_index, node_id);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DotNode {
    id: String,
    /// None means no usable label was declared; Some("") explicitly suppresses visible text.
    label: Option<String>,
    /// `None` when the statement named no usable shape, so a `node [shape=…]` default can apply.
    shape: Option<NodeShape>,
}

fn parse_dot_node_fragment(raw: &str) -> Option<DotNode> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{" || trimmed == "}" {
        return None;
    }

    let (id_part, attrs) = split_endpoint_and_attrs(trimmed);
    // A colon starts a port only outside a quoted or HTML identifier. In particular,
    // `"service:read":out` and `"service:write":in` are distinct nodes, not `service`.
    let id = normalize_identifier(dot_id_without_port(id_part))?;
    if id.is_empty() {
        return None;
    }

    let (label, shape) = attrs.map_or((None, None), |attributes| {
        parse_dot_node_attributes(attributes, &id)
    });

    Some(DotNode { id, label, shape })
}

fn dot_id_without_port(raw: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    let mut html_depth = 0_usize;
    for (index, ch) in raw.char_indices() {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active_quote {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' | '`' => quote = Some(ch),
            '<' => html_depth += 1,
            '>' => html_depth = html_depth.saturating_sub(1),
            ':' if html_depth == 0 => return &raw[..index],
            _ => {}
        }
    }
    raw
}

struct DotAttributeIter<'a> {
    attributes: &'a str,
    chars: Peekable<CharIndices<'a>>,
}

impl<'a> DotAttributeIter<'a> {
    fn new(attributes: &'a str) -> Self {
        Self {
            attributes,
            chars: attributes.char_indices().peekable(),
        }
    }
}

impl<'a> Iterator for DotAttributeIter<'a> {
    type Item = (&'a str, Cow<'a, str>);

    fn next(&mut self) -> Option<Self::Item> {
        let attributes = self.attributes;

        loop {
            let (key_start, ch) = self.chars.next()?;
            if ch.is_whitespace() || matches!(ch, '[' | ']' | ',' | ';') {
                continue;
            }

            let mut key_end = attributes.len();
            while let Some(&(idx, c)) = self.chars.peek() {
                if c == '=' || c.is_whitespace() || matches!(c, '[' | ']' | ',' | ';') {
                    key_end = idx;
                    break;
                }
                self.chars.next();
            }
            let current_key = attributes[key_start..key_end].trim_matches(['"', '\'']);

            while let Some(&(_, c)) = self.chars.peek() {
                if c.is_whitespace() {
                    self.chars.next();
                } else {
                    break;
                }
            }

            let mut has_eq = false;
            if let Some(&(_, '=')) = self.chars.peek() {
                has_eq = true;
                self.chars.next();
                while let Some(&(_, c)) = self.chars.peek() {
                    if c.is_whitespace() {
                        self.chars.next();
                    } else {
                        break;
                    }
                }
            }

            let mut current_val: Cow<'_, str> = Cow::Borrowed("");
            if has_eq && let Some(&(val_start, c)) = self.chars.peek() {
                if c == '"' {
                    self.chars.next();
                    let mut escaped = false;
                    let mut close_idx = None;
                    while let Some(&(idx, vc)) = self.chars.peek() {
                        if escaped {
                            escaped = false;
                            self.chars.next();
                        } else if vc == '\\' {
                            escaped = true;
                            self.chars.next();
                        } else if vc == '"' {
                            close_idx = Some(idx);
                            self.chars.next();
                            break;
                        } else {
                            self.chars.next();
                        }
                    }
                    current_val = match close_idx {
                        Some(ci) => Cow::Borrowed(&attributes[val_start..ci + 1]),
                        None => Cow::Owned(format!("{}\"", &attributes[val_start..])),
                    };
                } else {
                    let mut html_depth = 0;
                    let mut val_end = attributes.len();
                    while let Some(&(idx, vc)) = self.chars.peek() {
                        if vc == '<' {
                            html_depth += 1;
                        } else if vc == '>' && html_depth > 0 {
                            html_depth -= 1;
                        }

                        if html_depth == 0 && (vc.is_whitespace() || matches!(vc, ',' | ';' | ']'))
                        {
                            val_end = idx;
                            break;
                        }
                        self.chars.next();
                    }
                    current_val = Cow::Borrowed(&attributes[val_start..val_end]);
                }
            }

            return Some((current_key, current_val));
        }
    }
}

fn parse_dot_node_attributes(
    attributes: &str,
    node_id: &str,
) -> (Option<String>, Option<NodeShape>) {
    let mut label_value = None;
    let mut shape_value = None;

    for (key, value) in DotAttributeIter::new(attributes) {
        if key.eq_ignore_ascii_case("label") {
            label_value = Some(value);
        } else if key.eq_ignore_ascii_case("shape") {
            shape_value = Some(value);
        }
    }

    let label = label_value
        .as_deref()
        .and_then(|value| parse_dot_label_text_for_node(value, Some(node_id)));
    // `None` means the statement named no usable shape, which is DISTINCT from naming `rect`: only
    // the former should fall back to a `node [shape=…]` default. The fallback lives at the call
    // site, which is the only place that knows the defaults in force.
    let shape = shape_value.as_deref().and_then(parse_dot_shape_value);
    (label, shape)
}

fn parse_dot_shape_value(value: &str) -> Option<NodeShape> {
    let shape_name = value.trim().trim_matches('"').to_ascii_lowercase();
    dot_shape_to_node_shape(&shape_name)
}

fn extract_dot_attribute_raw<'a>(attributes: &'a str, key: &str) -> Option<Cow<'a, str>> {
    DotAttributeIter::new(attributes)
        .filter_map(|(current_key, value)| current_key.eq_ignore_ascii_case(key).then_some(value))
        .last()
}

#[cfg(test)]
fn parse_dot_shape(attributes: &str) -> Option<NodeShape> {
    let value = extract_dot_attribute_raw(attributes, "shape")?;
    parse_dot_shape_value(value.as_ref())
}

/// Map DOT shape names to frankenmermaid `NodeShape`.
fn dot_shape_to_node_shape(name: &str) -> Option<NodeShape> {
    Some(match name {
        "box" | "rect" | "rectangle" | "square" | "folder" | "box3d" | "house" | "invhouse" => {
            NodeShape::Rect
        }
        "roundedbox" | "rounded" => NodeShape::Rounded,
        "diamond" => NodeShape::Diamond,
        "circle" | "point" | "doublecircle" => NodeShape::Circle,
        "hexagon" => NodeShape::Hexagon,
        "trapezium" => NodeShape::Trapezoid,
        "invtrapezium" => NodeShape::InvTrapezoid,
        "parallelogram" => NodeShape::Parallelogram,
        "triangle" | "invtriangle" => NodeShape::Triangle,
        "pentagon" => NodeShape::Pentagon,
        "star" => NodeShape::Star,
        "cylinder" => NodeShape::Cylinder,
        "note" | "tab" => NodeShape::Note,
        "cds" | "component" => NodeShape::Subroutine,
        _ => return None,
    })
}

fn split_endpoint_and_attrs(fragment: &str) -> (&str, Option<&str>) {
    let trimmed = fragment.trim();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut html_depth = 0_usize;
    let mut open_idx: Option<usize> = None;
    let mut close_idx: Option<usize> = None;

    for (idx, ch) in trimmed.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }

        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            continue;
        }

        if ch == '<' {
            html_depth = html_depth.saturating_add(1);
            continue;
        }
        if ch == '>' {
            html_depth = html_depth.saturating_sub(1);
            continue;
        }

        if html_depth == 0 {
            if ch == '[' && open_idx.is_none() {
                open_idx = Some(idx);
                continue;
            }
            if ch == ']' && open_idx.is_some() {
                close_idx = Some(idx);
            }
        }
    }

    let Some(open_idx) = open_idx else {
        return (trimmed, None);
    };
    let Some(close_idx) = close_idx else {
        return (trimmed, None);
    };
    if close_idx <= open_idx {
        return (trimmed, None);
    }

    let endpoint = trimmed[..open_idx].trim();
    let attrs = trimmed[open_idx + 1..close_idx].trim();
    (endpoint, Some(attrs))
}

#[cfg(test)]
fn parse_dot_label_value(value: &str) -> Option<String> {
    parse_dot_label_text(value).filter(|text| !text.is_empty())
}

/// Decode a present label without collapsing an explicit empty value into an omitted one.
/// Nodes use the distinction to hide their ID fallback; edges and titles keep the nonempty wrapper.
fn parse_dot_label_text(value: &str) -> Option<String> {
    parse_dot_label_text_for_node(value, None)
}

fn parse_dot_label_text_for_node(value: &str, node_id: Option<&str>) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }

    if let Some(quoted) = value.strip_prefix('"') {
        let end = find_unescaped_quote_end(quoted)?;
        return Some(decode_escapes(quoted[..end].trim(), node_id));
    }

    if value.starts_with('<') {
        let end = value.rfind('>')?;
        return Some(strip_html_tags(&value[..=end]));
    }

    Some(decode_escapes(value.trim_matches('"'), node_id))
}

#[cfg(test)]
fn parse_dot_label(attributes: &str) -> Option<String> {
    let value = extract_dot_attribute_raw(attributes, "label")?;
    parse_dot_label_value(value.as_ref())
}

/// Read DOT's `minlen` edge attribute — the minimum number of ranks an edge must span.
///
/// Becomes an [`IrConstraint::MinLength`], which both `apply_ir_constraints` and the LP solver
/// already honor. The default `minlen=1` is retained so a repeated strict edge can clear an older
/// requirement, but does not itself emit a constraint: every edge already spans at least one rank.
/// `minlen=0` is DOT's "same rank" spelling for an edge, which
/// [`IrConstraint::MinLength`] cannot express (its gap is a minimum, not an equality), so it is
/// rejected here and reported by the caller rather than silently rounded up to 1.
fn parse_dot_minlen(attributes: &str) -> Option<DotMinLen> {
    let value = extract_dot_attribute_raw(attributes, "minlen")?;
    let text = value.as_ref().trim().trim_matches(['"', '\'']).trim();
    match text.parse::<usize>() {
        Ok(0) => Some(DotMinLen::SameRankUnsupported),
        Ok(min_len) => Some(DotMinLen::Ranks(min_len)),
        Err(_) => Some(DotMinLen::Invalid(text.to_string())),
    }
}

/// Read DOT's `rankdir` graph attribute into a [`GraphDirection`].
///
/// `rankdir=LR` is one of the most common lines in real `.dot` files and was previously dropped on
/// the floor with every other graph attribute, so a graph that asked to flow left-to-right rendered
/// top-to-bottom. DOT spells only TB/BT/LR/RL; `TD` is Mermaid's synonym for TB and is accepted here
/// because the two dialects meet in this parser.
fn parse_dot_rankdir_value(value: &str) -> Option<GraphDirection> {
    match value
        .trim()
        .trim_matches(['"', '\''])
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "TB" => Some(GraphDirection::TB),
        "TD" => Some(GraphDirection::TD),
        "LR" => Some(GraphDirection::LR),
        "RL" => Some(GraphDirection::RL),
        "BT" => Some(GraphDirection::BT),
        _ => None,
    }
}

/// Outcome of reading `minlen`, kept distinct so the caller can report what it could not honor.
#[derive(Debug, PartialEq, Eq)]
enum DotMinLen {
    /// A usable minimum rank span (>= 1); 1 clears an older strict-edge requirement.
    Ranks(usize),
    /// `minlen=0`: DOT's request to place both endpoints on one rank.
    SameRankUnsupported,
    /// Not a non-negative integer.
    Invalid(String),
}

#[cfg(test)]
fn parse_dot_node_attributes_sequential(attributes: &str) -> (Option<String>, Option<NodeShape>) {
    let label = extract_dot_attribute_raw(attributes, "label")
        .as_deref()
        .and_then(parse_dot_label_text);
    // Left as `Option` to match `parse_dot_node_attributes`, whose result this exists to
    // cross-check: "no shape named" has to stay distinguishable from "shape=rect" so a
    // `node [shape=…]` default can apply only to the former.
    let shape = if contains_ignore_ascii_case(attributes.as_bytes(), b"shape") {
        parse_dot_shape(attributes)
    } else {
        None
    };
    (label, shape)
}

fn find_unescaped_quote_end(input: &str) -> Option<usize> {
    let mut escaped = false;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            return Some(idx);
        }
    }
    None
}

/// Decode DOT identity without turning punctuation, spaces or Unicode into another node.
/// DOT IDs are strings, not output-format identifiers; SVG escaping happens downstream.
fn normalize_identifier(raw: &str) -> Option<String> {
    let mut rest = raw.trim();
    if !rest.starts_with(['"', '\'', '`']) {
        return Some(crate::normalize_identifier(rest));
    }

    let mut id = String::with_capacity(rest.len());
    loop {
        let quote = rest.chars().next()?;
        if !matches!(quote, '"' | '\'' | '`') {
            return None;
        }
        let mut chars = rest.char_indices();
        chars.next();
        let mut end = None;
        while let Some((index, ch)) = chars.next() {
            if ch == '\\' {
                let (_, escaped) = chars.next()?;
                if escaped == quote {
                    id.push(quote);
                } else if escaped != '\n' {
                    // DOT unquotes only \"; label escapes such as \n and \t are not
                    // interpreted in an identifier, and even \\ remains two backslashes.
                    id.push('\\');
                    id.push(escaped);
                }
            } else if ch == quote {
                end = Some(index + ch.len_utf8());
                break;
            } else {
                id.push(ch);
            }
        }
        rest = rest[end?..].trim_start();
        if rest.is_empty() {
            return Some(id);
        }
        // Concatenated quoted IDs have the same identity as a single quoted string.
        rest = rest.strip_prefix('+')?.trim_start();
    }
}

fn is_directed_graph_cleaned(cleaned_input: &str) -> bool {
    if let Some(is_directed) = dot_header_kind(cleaned_input) {
        return is_directed;
    }

    let body = extract_body(cleaned_input);
    contains_directed_edge_operator(body)
}

fn contains_directed_edge_operator(input: &str) -> bool {
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut html_depth = 0_usize;

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i + 1 < chars.len() {
        let c = chars[i];

        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }

        if c == '"' || c == '\'' {
            in_quote = Some(c);
            i += 1;
            continue;
        }

        if c == '<' {
            html_depth = html_depth.saturating_add(1);
            i += 1;
            continue;
        }
        if c == '>' {
            html_depth = html_depth.saturating_sub(1);
            i += 1;
            continue;
        }

        if html_depth == 0 && c == '-' && chars[i + 1] == '>' {
            return true;
        }

        i += 1;
    }

    false
}

fn extract_body(input: &str) -> &str {
    match dot_body_bounds(input) {
        Some((open, close)) => &input[open + 1..close.unwrap_or(input.len())],
        None => input,
    }
}

fn dot_body_bounds(input: &str) -> Option<(usize, Option<usize>)> {
    let mut start = None;
    let mut depth = 0_usize;
    let mut in_quote: Option<char> = None;
    let mut escaped = false;
    let mut html_depth = 0_usize;

    for (idx, ch) in input.char_indices() {
        if let Some(q) = in_quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }

        if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            continue;
        }
        if ch == '<' {
            html_depth = html_depth.saturating_add(1);
            continue;
        }
        if ch == '>' {
            html_depth = html_depth.saturating_sub(1);
            continue;
        }
        if html_depth > 0 {
            continue;
        }

        if ch == '{' {
            start.get_or_insert(idx);
            depth += 1;
        } else if ch == '}' && depth > 0 {
            depth -= 1;
            if depth == 0 {
                return start.map(|open| (open, Some(idx)));
            }
        }
    }
    start.map(|open| (open, None))
}

fn parse_subgraph_start(
    statement: &str,
    line_number: usize,
) -> Option<(String, Option<String>, bool)> {
    let body = if let Some(rest) = statement.strip_prefix("subgraph ") {
        rest
    } else if statement == "subgraph" {
        ""
    } else {
        return None;
    };
    let opens_scope = true;
    let body = body.trim().trim_end_matches('{').trim();

    let key = if body.is_empty() {
        format!("cluster_anon_line_{line_number}")
    } else {
        normalize_identifier(body)?
    };

    if key.is_empty() {
        return None;
    }
    let title = clean_optional(body);
    Some((key, title, opens_scope))
}

fn dot_body_needs_normalization(body: &str) -> bool {
    memchr2(b'{', b'}', body.as_bytes()).is_some() || (body.contains('\n') && body.contains('['))
}

fn normalize_dot_body(body: &str) -> String {
    // Locate endpoint sets before inserting statement separators around cluster scopes.
    // A leading set is distinguishable from an anonymous scope only after its closing brace.
    let mut opens = Vec::new();
    let mut sets = Vec::new();
    for (index, ch) in dot_syntax_chars(body) {
        match ch {
            '{' => opens.push(index),
            '}' => {
                if let Some(start) = opens.pop()
                    && (ends_dot_edge_operator(&body[..start])
                        || starts_dot_edge_operator(&body[index + 1..]))
                {
                    sets.push((start, index));
                }
            }
            _ => {}
        }
    }
    sets.sort_unstable();
    let mut sets = sets.into_iter().peekable();
    let mut end = None;
    let mut output = String::with_capacity(body.len());
    let mut cursor = 0;
    let mut whitespace_end = 0;
    let mut attribute_depth = 0_usize;
    for (index, ch) in dot_syntax_chars(body) {
        // Joining a continuation consumes the entire whitespace run, including later newlines.
        if index < cursor {
            continue;
        }
        if ch == '[' {
            attribute_depth += 1;
            continue;
        }
        if ch == ']' {
            attribute_depth = attribute_depth.saturating_sub(1);
            continue;
        }
        if attribute_depth > 0 {
            // An attribute list may span physical lines. Join only structural newlines;
            // punctuation inside its quoted or HTML values is opaque to this scanner.
            if ch == '\n' {
                output.push_str(&body[cursor..index]);
                output.push(' ');
                cursor = index + 1;
            }
            continue;
        }
        if ch == '{'
            && let Some((_, close)) = sets.next_if(|(open, _)| *open == index)
        {
            end = Some(close);
            continue;
        }
        if end == Some(index) {
            end = None;
            continue;
        }
        let replacement = match ch {
            '{' => ";{;",
            '}' => ";};",
            ';' if end.is_some() => ",",
            '\n' if end.is_some() => " ",
            '\n' if index >= whitespace_end => {
                let after = body[index + 1..].trim_start();
                whitespace_end = body.len() - after.len();
                if ends_dot_edge_operator(&body[..index])
                    || starts_dot_edge_operator(after)
                    || (after.starts_with('[') && !body[..index].trim_end().ends_with(';'))
                {
                    output.push_str(&body[cursor..index]);
                    output.push(' ');
                    cursor = whitespace_end;
                }
                continue;
            }
            _ => continue,
        };
        output.push_str(&body[cursor..index]);
        output.push_str(replacement);
        cursor = index + ch.len_utf8();
    }
    output.push_str(&body[cursor..]);
    output
}

fn ends_dot_edge_operator(text: &str) -> bool {
    let text = text.trim_end();
    text.ends_with("->") || text.ends_with("--")
}

fn starts_dot_edge_operator(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("->") || text.starts_with("--")
}

/// Preserve singleton operands without allocating. An anonymous endpoint set contributes
/// each node once, even when different ports or quoted spellings name the same node.
fn dot_endpoint_members<'a>(endpoint: &'a &'a str) -> Cow<'a, [&'a str]> {
    let Some(group) = endpoint
        .strip_prefix('{')
        .and_then(|text| text.strip_suffix('}'))
    else {
        return Cow::Borrowed(std::slice::from_ref(endpoint));
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut members = Vec::new();
    let mut start = 0;
    for (index, ch) in dot_syntax_chars(group).chain(std::iter::once((group.len(), ','))) {
        if !(ch.is_ascii_whitespace() || matches!(ch, ',' | ';')) {
            continue;
        }
        // Check for quoted-string concatenation once per whitespace run. Rechecking
        // every suffix of a long run would make a padded endpoint list quadratic.
        if ch.is_ascii_whitespace()
            && index > 0
            && group.as_bytes()[index - 1].is_ascii_whitespace()
        {
            continue;
        }
        let member = group[start..index].trim();
        if ch.is_ascii_whitespace()
            && (member.ends_with('+') || group[index..].trim_start().starts_with('+'))
        {
            continue;
        }
        if !member.is_empty() && seen.insert(normalize_identifier(dot_id_without_port(member))) {
            members.push(member);
        }
        start = index + ch.len_utf8();
    }
    Cow::Owned(members)
}

/// Structural characters outside opaque DOT strings. Byte positions still refer to the
/// original source, so braces and edge operators inside a node name cannot split a group.
fn dot_syntax_chars(input: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut quote = None;
    let mut escaped = false;
    let mut html_depth = 0_usize;
    input.char_indices().filter_map(move |(index, ch)| {
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active_quote {
                quote = None;
            }
            return None;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                None
            }
            '<' => {
                html_depth += 1;
                None
            }
            '>' => {
                html_depth = html_depth.saturating_sub(1);
                None
            }
            _ if html_depth == 0 => Some((index, ch)),
            _ => None,
        }
    })
}

fn clean_optional(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_matches('"').trim_matches('\'').trim();
    (!cleaned.is_empty()).then_some(cleaned.to_string())
}

fn decode_escapes(raw: &str, node_id: Option<&str>) -> String {
    // Fast path: no backslash means no escape sequence, so the loop below pushes every char unchanged and
    // returns `raw` verbatim — replace the char-by-char rebuild with one memcpy. Byte-identical: without a
    // `\`, `escaped` never flips, so every char takes the `else { output.push(ch) }` branch and the trailing
    // `if escaped` is false. `\` is single-byte ASCII (never a UTF-8 continuation byte), so the byte scan is
    // correct. Called on every DOT node/edge label; the overwhelming majority carry no escapes.
    if !raw.as_bytes().contains(&b'\\') {
        return raw.to_owned();
    }

    let mut output = String::with_capacity(raw.len());
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            if ch == 'N'
                && let Some(node_id) = node_id
            {
                output.push_str(node_id);
                escaped = false;
                continue;
            }
            let decoded = match ch {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                '\\' => '\\',
                '"' => '"',
                '\'' => '\'',
                other => other,
            };
            output.push(decoded);
            escaped = false;
            continue;
        }

        if ch == '\\' {
            escaped = true;
        } else {
            output.push(ch);
        }
    }

    if escaped {
        output.push('\\');
    }
    output
}

fn strip_html_tags(raw: &str) -> String {
    let mut output = String::with_capacity(raw.len());
    let mut in_tag = false;

    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => output.push(ch),
            _ => {}
        }
    }

    output.trim().to_string()
}

fn split_dot_by<'a>(line: &'a str, separator: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut current_start = 0;
    let mut in_quote: Option<u8> = None;
    let mut escaped = false;
    let mut html_depth = 0_usize;
    let mut attribute_depth = 0_usize;

    let bytes = line.as_bytes();
    let separator_bytes = separator.as_bytes();
    let separator_len = separator_bytes.len();
    let mut i = 0;

    while i < bytes.len() {
        let c = bytes[i];

        if let Some(quote_char) = in_quote {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == quote_char {
                in_quote = None;
            }
        } else {
            if c == b'"' || c == b'\'' {
                in_quote = Some(c);
            } else if c == b'<' {
                html_depth = html_depth.saturating_add(1);
            } else if c == b'>' {
                html_depth = html_depth.saturating_sub(1);
            } else if html_depth == 0 && c == b'[' {
                attribute_depth += 1;
            } else if html_depth == 0 && c == b']' {
                attribute_depth = attribute_depth.saturating_sub(1);
            } else if html_depth == 0
                && attribute_depth == 0
                && bytes[i..].starts_with(separator_bytes)
            {
                // Skip empty (post-trim) parts at push time rather than materializing them and
                // then dropping them with `into_iter().filter().collect()`, which allocated a
                // whole second `Vec`. Byte-identical: same non-empty parts in the same order.
                let part = line[current_start..i].trim();
                if !part.is_empty() {
                    parts.push(part);
                }
                current_start = i + separator_len;
                i = current_start;
                continue;
            }
        }
        i += 1;
    }

    if current_start < line.len() {
        let part = line[current_start..].trim();
        if !part.is_empty() {
            parts.push(part);
        }
    }
    parts
}

fn span_for(line_number: usize, line: &str) -> Span {
    let width = if line.is_ascii() {
        line.len()
    } else {
        line.chars().count()
    };
    Span::at_line(line_number, width)
}

#[cfg(test)]
mod tests {
    use fm_core::{ArrowType, DiagramType, NodeShape};

    use super::{looks_like_dot, parse_dot};

    #[test]
    fn detects_dot_headers() {
        assert!(looks_like_dot("digraph G { a -> b; }"));
        assert!(looks_like_dot("graph G { a -- b; }"));
        assert!(!looks_like_dot("flowchart LR\nA-->B"));
    }

    #[test]
    fn detects_dot_headers_with_leading_comments() {
        assert!(looks_like_dot("// comment\ndigraph G { a -> b; }"));
        assert!(looks_like_dot("/* comment */\nstrict graph G { a -- b; }"));
    }

    #[test]
    fn detects_dot_headers_without_space_before_brace() {
        assert!(looks_like_dot("digraph{ a -> b; }"));
        assert!(looks_like_dot("strict digraph{ a -> b; }"));
        assert!(looks_like_dot("graph{ a -- b; }"));
    }

    /// Regression for the `graph TD` + brace-in-label misdetection: a Mermaid legacy header must
    /// stay Mermaid even when a node label contains `{ }`, because the DOT body brace has to
    /// follow the header's optional graph name, not appear somewhere inside a label.
    #[test]
    fn mermaid_graph_header_with_braces_in_labels_is_not_dot() {
        assert!(!looks_like_dot(
            "graph TD\n  A[\"captures {binding} tokens\"] --> B[\"done\"]"
        ));
        assert!(!looks_like_dot("graph LR;\n  A{decision} --> B"));
        assert!(!looks_like_dot("graph\n  A{decision} --> B"));
        assert!(!looks_like_dot(
            "graph TB\n  subgraph one\n    A[\"{x}\"] --> B\n  end"
        ));
        assert!(!looks_like_dot("GRAPH TD\n  A --> B{yes?}"));
    }

    #[test]
    fn dot_header_still_detected_with_mermaid_looking_graph_names() {
        // A DOT graph may legitimately be *named* TD/LR: the body brace is what decides.
        assert!(looks_like_dot("graph TD { a -- b; }"));
        assert!(looks_like_dot("digraph LR\n{\n  a -> b;\n}"));
        assert!(looks_like_dot("strict graph\n  G\n{ a -- b; }"));
        assert!(looks_like_dot("digraph 42 { a -> b; }"));
        assert!(looks_like_dot("digraph \"name {brace}\" { a -> b; }"));
        assert!(looks_like_dot("digraph \"esc \\\" quote\" { a -> b; }"));
        assert!(looks_like_dot("digraph \"multi\" + \"part\" { a -> b; }"));
        assert!(looks_like_dot("digraph <<b>{name}</b>> { a -> b; }"));
    }

    #[test]
    fn dot_header_rejects_keyword_fragments_and_unterminated_names() {
        assert!(!looks_like_dot("graphTD { a -- b; }"));
        assert!(!looks_like_dot("strictdigraph { a -> b; }"));
        assert!(!looks_like_dot("strict{ a -> b; }"));
        assert!(!looks_like_dot("digraph \"unterminated { a -> b; }"));
        assert!(!looks_like_dot("digraph <unterminated { a -> b; }"));
        assert!(!looks_like_dot("digraph G; { a -> b; }"));
    }

    #[test]
    fn directed_detection_ignores_leading_comments() {
        let parsed = parse_dot("// comment\n digraph{ a -> b; }");
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);

        let parsed = parse_dot("/* comment */ graph{ a -- b; }");
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Line);
    }

    #[test]
    fn parses_dot_when_leading_comment_contains_brace() {
        let parsed = parse_dot("// { comment\n digraph G { a -> b; }");
        assert_eq!(parsed.ir.nodes.len(), 2);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
    }

    #[test]
    fn parses_dot_when_block_comment_contains_brace() {
        let parsed = parse_dot("/* { comment */ graph G { a -- b; }");
        assert_eq!(parsed.ir.nodes.len(), 2);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Line);
    }

    #[test]
    fn parses_dot_when_graph_name_contains_brace_in_quotes() {
        let parsed = parse_dot("digraph \"name {brace}\" { a -> b; }");
        assert_eq!(parsed.ir.nodes.len(), 2);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
    }

    #[test]
    fn parses_dot_when_graph_name_contains_brace_in_html() {
        let parsed = parse_dot("digraph <<b>{name}</b>> { a -> b; }");
        assert_eq!(parsed.ir.nodes.len(), 2);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
    }

    #[test]
    fn parses_directed_dot_edges() {
        let parsed = parse_dot("digraph G { a -> b; b -> c; }");
        assert_eq!(parsed.ir.diagram_type, DiagramType::Flowchart);
        assert_eq!(parsed.ir.nodes.len(), 3);
        assert_eq!(parsed.ir.edges.len(), 2);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
        assert!(parsed.warnings.is_empty());
    }

    #[test]
    fn dot_endpoint_directions_preserve_topology_labels_and_constraints() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        for (header, operator, arrow) in [
            ("digraph", "->", ArrowType::Arrow),
            ("graph", "--", ArrowType::Line),
        ] {
            let ordinary = parse_dot(&format!(
                "{header} {{ a {operator} b [label=keep,minlen=3]; }}"
            ));
            assert_eq!(ordinary.ir.edges[0].endpoint_markers(), None);
            for (direction, source, target) in [
                ("forward", M::None, M::Arrow),
                ("back", M::Arrow, M::None),
                ("both", M::Arrow, M::Arrow),
                ("none", M::None, M::None),
            ] {
                let parsed = parse_dot(&format!(
                    "{header} {{ a {operator} b [label=keep,minlen=3,dir={direction}]; }}"
                ));
                assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
                assert_eq!(parsed.ir.edges.len(), 1);
                assert_eq!(parsed.ir.graph.edges.len(), 1);
                let edge = &parsed.ir.edges[0];
                assert_eq!(edge.endpoint_markers(), Some(Markers { source, target }));
                assert_eq!(edge.arrow, arrow);
                assert_eq!(edge.from, ordinary.ir.edges[0].from);
                assert_eq!(edge.to, ordinary.ir.edges[0].to);
                let graph_edge = &parsed.ir.graph.edges[0];
                assert_eq!((graph_edge.from, graph_edge.to), (edge.from, edge.to));
                assert_eq!(graph_edge.edge_id, 0);
                assert_eq!(parsed.ir.labels[edge.label.unwrap().0].text, "keep");
                assert!(matches!(
                    parsed.ir.constraints.as_slice(),
                    [fm_core::IrConstraint::MinLength { from_id, to_id, min_len: 3, .. }]
                        if from_id == "a" && to_id == "b"
                ));
            }
        }
    }

    #[test]
    fn dot_endpoint_shapes_are_independent_and_respect_graph_direction_defaults() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        for (shape, marker) in [
            ("normal", M::Arrow),
            ("none", M::None),
            ("dot", M::Circle),
            ("diamond", M::Diamond),
            ("odiamond", M::DiamondOpen),
            ("ediamond", M::DiamondOpen),
            ("eDiAmOnD", M::DiamondOpen),
            ("onormal", M::TriangleOpen),
            ("empty", M::TriangleOpen),
            ("EmPtY", M::TriangleOpen),
        ] {
            let parsed = parse_dot(&format!(
                "digraph {{ a -> b [dir=both,arrowhead={shape},arrowtail=none]; \
                 b -> c [dir=both,arrowhead=none,arrowtail={shape}]; }}"
            ));
            assert!(parsed.warnings.is_empty(), "{shape}: {:?}", parsed.warnings);
            assert_eq!(parsed.ir.edges.len(), 2);
            assert_eq!(
                parsed.ir.edges[0].endpoint_markers(),
                Some(Markers {
                    source: M::None,
                    target: marker
                })
            );
            assert_eq!(
                parsed.ir.edges[1].endpoint_markers(),
                Some(Markers {
                    source: marker,
                    target: M::None
                })
            );
        }

        for (header, operator, target) in [("digraph", "->", M::Diamond), ("graph", "--", M::None)]
        {
            let parsed = parse_dot(&format!(
                "{header} {{ a {operator} b [arrowhead=diamond,arrowtail=dot]; }}"
            ));
            assert_eq!(
                parsed.ir.edges[0].endpoint_markers(),
                Some(Markers {
                    source: M::None,
                    target
                })
            );
        }

        let parsed = parse_dot(
            r#"digraph { a -> b [DIR="BoTh",ARROWHEAD="oDiamond",arrowtail=DOT];
                b -> c [dir=none][dir=both,arrowhead=diamond,arrowhead=dot]; }"#,
        );
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(
            parsed.ir.edges[0].endpoint_markers(),
            Some(Markers {
                source: M::Circle,
                target: M::DiamondOpen
            })
        );
        assert_eq!(
            parsed.ir.edges[1].endpoint_markers(),
            Some(Markers {
                source: M::Arrow,
                target: M::Circle
            })
        );
    }

    #[test]
    fn dot_legacy_marker_aliases_preserve_scoped_defaults_and_strict_updates() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        // Graphviz's legacy names are exact spellings of these existing shapes. Keep their
        // endpoint roles even when a marker is inherited while inactive, then enabled later.
        for (triangle, diamond) in [
            ("onormal", "odiamond"),
            ("empty", "ediamond"),
            ("EmPtY", "eDiAmOnD"),
        ] {
            let parsed = parse_dot(&format!(
                "strict digraph {{ \
                 edge [dir=none,arrowhead={triangle},arrowtail={diamond}]; \
                 a -> b [label=keep]; \
                 subgraph cluster_inner {{ \
                   edge [dir=both,arrowhead={diamond},arrowtail={triangle}]; b -> c; }} \
                 a -> b [dir=both,arrowtail={triangle}]; c -> d [dir=back]; }}"
            ));
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
            assert_eq!(parsed.ir.edges.len(), 3);
            assert_eq!(parsed.ir.graph.edges.len(), 3);
            let markers: Vec<_> = parsed
                .ir
                .edges
                .iter()
                .map(|edge| edge.endpoint_markers())
                .collect();
            assert_eq!(
                markers,
                [
                    Some(Markers {
                        source: M::TriangleOpen,
                        target: M::TriangleOpen,
                    }),
                    Some(Markers {
                        source: M::TriangleOpen,
                        target: M::DiamondOpen,
                    }),
                    Some(Markers {
                        source: M::DiamondOpen,
                        target: M::None,
                    }),
                ],
                "{triangle}/{diamond} must retain canonical marker semantics",
            );
            let label = parsed.ir.edges[0]
                .label
                .expect("strict update retains label");
            assert_eq!(parsed.ir.labels[label.0].text, "keep");
        }
    }

    #[test]
    fn dot_endpoint_marker_defaults_are_scoped_and_cover_each_expanded_hop() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        let parsed = parse_dot(
            "digraph { edge [dir=both,arrowhead=diamond,arrowtail=dot]; a -> b; \
             subgraph cluster_inner { edge [dir=back,arrowtail=odiamond]; \
                 b -> {c d} -> e [arrowhead=onormal]; } \
             e -> f; edge [arrowhead=none]; f -> g; }",
        );
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.ir.edges.len(), 7);
        assert_eq!(parsed.ir.graph.edges.len(), 7);
        let pairs: Vec<_> = parsed
            .ir
            .edges
            .iter()
            .map(|edge| edge.endpoint_markers())
            .collect();
        let outer = Some(Markers {
            source: M::Circle,
            target: M::Diamond,
        });
        let inner = Some(Markers {
            source: M::DiamondOpen,
            target: M::None,
        });
        assert_eq!(
            pairs,
            [
                outer,
                inner,
                inner,
                inner,
                inner,
                outer,
                Some(Markers {
                    source: M::Circle,
                    target: M::None
                })
            ]
        );
    }

    #[test]
    fn strict_dot_keeps_inactive_markers_and_updates_attributes_independently() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        let mut source = String::from(
            "strict digraph { \
             { edge [dir=none,arrowhead=diamond,arrowtail=dot]; \
               a -> b [label=keep,minlen=4]; } \
             edge [dir=back,arrowhead=normal,arrowtail=normal]; ",
        );
        for (update, from_marker, to_marker, arrow) in [
            ("", M::None, M::None, ArrowType::Arrow),
            (
                "a -> b [dir=forward];",
                M::None,
                M::Diamond,
                ArrowType::Arrow,
            ),
            (
                "a -> b [arrowtail=odiamond];",
                M::None,
                M::Diamond,
                ArrowType::Arrow,
            ),
            (
                "a -> b [dir=both];",
                M::DiamondOpen,
                M::Diamond,
                ArrowType::Arrow,
            ),
            (
                r#"a -> b [arrowhead=onormal,style="bold,dashed"];"#,
                M::DiamondOpen,
                M::TriangleOpen,
                ArrowType::ThickArrow,
            ),
            (
                "a -> b [style=invis];",
                M::DiamondOpen,
                M::TriangleOpen,
                ArrowType::Invisible,
            ),
            (
                "a -> b [dir=back];",
                M::DiamondOpen,
                M::None,
                ArrowType::Invisible,
            ),
            (
                "a -> b [style=solid];",
                M::DiamondOpen,
                M::None,
                ArrowType::Arrow,
            ),
            ("a -> b [dir=none];", M::None, M::None, ArrowType::Arrow),
            (
                "a -> b [dir=both,arrowtail=none];",
                M::None,
                M::TriangleOpen,
                ArrowType::Arrow,
            ),
            ("a -> b;", M::None, M::TriangleOpen, ArrowType::Arrow),
        ] {
            source.push_str(update);
            let parsed = parse_dot(&format!("{source} c -> d; }}"));
            assert!(
                parsed.warnings.is_empty(),
                "{update}: {:?}",
                parsed.warnings
            );
            assert_eq!(parsed.ir.edges.len(), 2, "{update}");
            assert_eq!(parsed.ir.graph.edges.len(), 2);
            let edge = &parsed.ir.edges[0];
            assert_eq!(
                edge.endpoint_markers(),
                Some(Markers {
                    source: from_marker,
                    target: to_marker
                }),
                "{update}",
            );
            assert_eq!(edge.arrow, arrow, "{update}");
            assert_eq!(parsed.ir.labels[edge.label.unwrap().0].text, "keep");
            assert!(matches!(
                parsed.ir.constraints.as_slice(),
                [fm_core::IrConstraint::MinLength { from_id, to_id, min_len: 4, .. }]
                    if from_id == "a" && to_id == "b"
            ));
            assert_eq!(
                parsed.ir.edges[1].endpoint_markers(),
                Some(Markers {
                    source: M::Arrow,
                    target: M::None
                }),
                "changed defaults only affect newly created edges",
            );
        }
    }

    #[test]
    fn strict_undirected_marker_updates_keep_original_endpoint_roles() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        let parsed = parse_dot(
            "strict graph { \
             b -- a [dir=none,arrowhead=diamond,arrowtail=dot,label=first,minlen=3]; \
             edge [dir=forward,arrowhead=normal,arrowtail=normal]; \
             a -- b [dir=both,label=second]; }",
        );
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.graph.edges.len(), 1);
        let edge = &parsed.ir.edges[0];
        assert_eq!(edge.arrow, ArrowType::Line);
        assert_eq!(edge.from, fm_core::IrEndpoint::Node(fm_core::IrNodeId(0)));
        assert_eq!(edge.to, fm_core::IrEndpoint::Node(fm_core::IrNodeId(1)));
        assert_eq!(parsed.ir.nodes[0].id, "b");
        assert_eq!(parsed.ir.nodes[1].id, "a");
        assert_eq!(
            edge.endpoint_markers(),
            Some(Markers {
                source: M::Circle,
                target: M::Diamond
            })
        );
        assert_eq!(parsed.ir.labels[edge.label.unwrap().0].text, "second");
        assert_eq!(
            (parsed.ir.graph.edges[0].from, parsed.ir.graph.edges[0].to),
            (edge.from, edge.to)
        );
        assert!(matches!(
            parsed.ir.constraints.as_slice(),
            [fm_core::IrConstraint::MinLength { from_id, to_id, min_len: 3, .. }]
                if from_id == "b" && to_id == "a"
        ));
    }

    #[test]
    fn unsupported_dot_endpoint_shapes_warn_without_replacing_usable_attributes() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        let oversized = "unknown".repeat(4096);
        for unsupported in [
            "",
            "odot",
            "vee",
            "invempty",
            "lnormal",
            "dotnormal",
            "nonenormal",
            "<script>",
            "url(javascript:alert(1))",
            oversized.as_str(),
        ] {
            let parsed = parse_dot(&format!(
                r#"strict digraph {{
                    edge [dir=both,arrowhead=diamond,arrowtail=dot]; a -> {{b c}};
                    edge [dir="sideways",arrowhead="{unsupported}",arrowtail="{unsupported}"];
                    a -> {{b c}} [dir="sideways",arrowhead="{unsupported}",arrowtail="{unsupported}"];
                    d -> e;
                }}"#,
            ));
            assert_eq!(parsed.ir.edges.len(), 3);
            assert_eq!(parsed.ir.graph.edges.len(), 3);
            assert!(parsed.ir.edges.iter().all(|edge| edge.endpoint_markers()
                == Some(Markers {
                    source: M::Circle,
                    target: M::Diamond
                })));
            assert_eq!(
                parsed.warnings.len(),
                6,
                "warn per attribute, not expanded edge"
            );
            assert!(parsed.warnings.iter().all(|warning| warning.len() < 1024
                && warning.contains("unsupported DOT")
                && warning.contains("that attribute was ignored")));
        }

        let parsed = parse_dot("digraph { a -> b [dir=sideways,arrowhead=vee,arrowtail=odot]; }");
        assert_eq!(parsed.warnings.len(), 3);
        assert_eq!(parsed.ir.edges[0].endpoint_markers(), None);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
    }

    #[test]
    fn dot_endpoint_markers_preserve_endpoint_set_limits_and_empty_products() {
        use fm_core::{IrEdgeEndpointMarker as M, IrEdgeEndpointMarkers as Markers};

        let parsed = super::parse_dot_with_set_budget(
            "strict digraph { edge [dir=both,arrowhead=diamond,arrowtail=dot]; \
             {a b} -> {c d} [dir=back]; c -> tail; }",
            0,
            None,
        );
        assert_eq!(parsed.ir.nodes.len(), 5);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.graph.edges.len(), 1);
        assert_eq!(
            parsed.ir.edges[0].endpoint_markers(),
            Some(Markers {
                source: M::Circle,
                target: M::Diamond
            }),
            "the omitted product's explicit direction cannot leak to another edge",
        );
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("budget of 0 implied edges"))
        );
        let empty = parse_dot("digraph { a -> {} -> b [dir=both,arrowtail=dot]; }");
        assert_eq!(empty.ir.nodes.len(), 2);
        assert!(empty.ir.edges.is_empty());
        assert!(empty.ir.graph.edges.is_empty());
    }

    #[test]
    fn strict_dot_deduplicates_by_directedness_and_preserves_multigraphs() {
        for (header, operator, expected_edges) in [
            ("strict digraph", "->", 3),
            ("digraph", "->", 5),
            ("strict graph", "--", 2),
            ("graph", "--", 5),
        ] {
            let parsed = parse_dot(&format!(
                "{header} G {{ a {operator} b; a {operator} b; b {operator} a; \
                 a {operator} a; a {operator} a; }}"
            ));
            assert_eq!(parsed.ir.edges.len(), expected_edges, "{header}");
            assert_eq!(parsed.ir.graph.edges.len(), expected_edges, "{header}");
            for (index, (edge, graph_edge)) in parsed
                .ir
                .edges
                .iter()
                .zip(&parsed.ir.graph.edges)
                .enumerate()
            {
                assert_eq!(graph_edge.edge_id, index);
                assert_eq!(graph_edge.from, edge.from);
                assert_eq!(graph_edge.to, edge.to);
            }
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        }
    }

    #[test]
    fn strict_dot_updates_attributes_without_reapplying_new_defaults() {
        // Graphviz's strict-edge update contract: the existing forward edge keeps its original
        // color and line style; the new reverse edge receives defaults in force at creation.
        let parsed = parse_dot(
            "strict digraph { a -> b [color=red,label=first,minlen=3]; \
             edge [color=green,style=bold]; a -> b [label=second,minlen=1]; \
             b -> a [color=blue]; }",
        );
        assert_eq!(parsed.ir.edges.len(), 2);
        assert_eq!(parsed.ir.graph.edges.len(), 2);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
        assert_eq!(parsed.ir.edges[1].arrow, ArrowType::ThickArrow);
        let label = parsed.ir.edges[0].label.expect("updated label");
        assert_eq!(parsed.ir.labels[label.0].text, "second");
        assert!(parsed.ir.edges[1].label.is_none());
        assert!(parsed.ir.constraints.is_empty());
        let styles: Vec<_> = parsed
            .ir
            .style_refs
            .iter()
            .map(|style| (&style.target, style.style.as_str()))
            .collect();
        assert_eq!(
            styles,
            [
                (&fm_core::IrStyleTarget::Link(0), "stroke:red"),
                (
                    &fm_core::IrStyleTarget::Link(1),
                    "stroke:blue,stroke-dasharray:none"
                ),
            ]
        );
    }

    #[test]
    fn strict_dot_merges_only_declared_visuals_and_clears_explicit_empty_labels() {
        for reset_style in ["solid", "\"\""] {
            let parsed = parse_dot(&format!(
                "strict digraph {{ \
                 edge [color=red,penwidth=2,fontsize=9,fontname=Georgia,style=dashed]; \
                 a -> b [label=keep]; \
                 edge [color=green,penwidth=8,fontsize=20,fontname=Arial,style=bold]; \
                 a -> b [color=blue]; a -> b [penwidth=4]; \
                 a -> b [style={reset_style}]; a -> b [label=\"\"]; c -> d; }}"
            ));
            assert_eq!(parsed.ir.edges.len(), 2);
            assert!(parsed.ir.edges[0].label.is_none());
            assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
            assert_eq!(parsed.ir.edges[1].arrow, ArrowType::ThickArrow);
            let styles: Vec<_> = parsed
                .ir
                .style_refs
                .iter()
                .filter_map(|style| match style.target {
                    fm_core::IrStyleTarget::Link(index) => Some((index, style.style.as_str())),
                    _ => None,
                })
                .collect();
            assert_eq!(
                styles,
                [
                    (
                        0,
                        "stroke:red,stroke-width:2,font-size:12px,font-family:Georgia,stroke-dasharray:5 5"
                    ),
                    (0, "stroke:blue"),
                    (0, "stroke-width:4"),
                    (0, "stroke-dasharray:none"),
                    (
                        1,
                        "stroke:green,stroke-width:8,font-size:26.666666666666664px,font-family:Arial,stroke-dasharray:none"
                    ),
                ]
            );
        }
    }

    #[test]
    fn strict_dot_replaces_minlen_per_edge_and_keeps_first_undirected_orientation() {
        let parsed = parse_dot(
            "strict graph { b -- a [minlen=5]; a -- b [minlen=2]; \
             a -- c [minlen=4]; b -- a [label=keep]; \
             c -- d [minlen=3]; d -- c [minlen=1]; }",
        );
        assert_eq!(parsed.ir.edges.len(), 3);
        let constraints: Vec<_> = parsed
            .ir
            .constraints
            .iter()
            .filter_map(|constraint| match constraint {
                fm_core::IrConstraint::MinLength {
                    from_id,
                    to_id,
                    min_len,
                    ..
                } => Some((from_id.as_str(), to_id.as_str(), *min_len)),
                _ => None,
            })
            .collect();
        assert_eq!(constraints, [("b", "a", 2), ("a", "c", 4)]);
        let label = parsed.ir.edges[0].label.expect("updated undirected label");
        assert_eq!(parsed.ir.labels[label.0].text, "keep");
    }

    #[test]
    fn strict_dot_edge_identity_spans_scopes_and_normalized_endpoint_spellings() {
        let parsed = parse_dot(
            "/* comment */ StRiCt DiGrApH { edge [color=red,style=dashed]; \
             \"a\" -> b; subgraph cluster_inner { edge [color=green,style=bold]; \
             a:n -> \"b\":s [label=inside]; a -> c; } \
             a -> b [penwidth=3]; b -> c; }",
        );
        assert_eq!(parsed.ir.nodes.len(), 3);
        assert_eq!(parsed.ir.edges.len(), 3);
        assert_eq!(parsed.ir.graph.edges.len(), 3);
        let arrows: Vec<_> = parsed.ir.edges.iter().map(|edge| edge.arrow).collect();
        assert_eq!(
            arrows,
            [
                ArrowType::DottedArrow,
                ArrowType::ThickArrow,
                ArrowType::DottedArrow,
            ]
        );
        let label = parsed.ir.edges[0].label.expect("in-scope update");
        assert_eq!(parsed.ir.labels[label.0].text, "inside");
        let styles: Vec<_> = parsed
            .ir
            .style_refs
            .iter()
            .filter_map(|style| match style.target {
                fm_core::IrStyleTarget::Link(index) => Some((index, style.style.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            styles,
            [
                (0, "stroke:red,stroke-dasharray:5 5"),
                (1, "stroke:green,stroke-dasharray:none"),
                (0, "stroke-width:3"),
                (2, "stroke:red,stroke-dasharray:5 5"),
            ]
        );
        assert_eq!(parsed.ir.clusters[0].members.len(), 3);
    }

    #[test]
    fn strict_dot_merges_chain_and_expanded_group_updates_at_stable_indices() {
        let parsed = parse_dot(
            "strict digraph { a -> {b b c}; a -> b -> c [label=hop,minlen=2]; \
             a -> c [label=shortcut,color=red]; }",
        );
        assert_eq!(parsed.ir.edges.len(), 3);
        assert_eq!(parsed.ir.graph.edges.len(), 3);
        let labels: Vec<_> = parsed
            .ir
            .edges
            .iter()
            .map(|edge| parsed.ir.labels[edge.label.unwrap().0].text.as_str())
            .collect();
        assert_eq!(labels, ["hop", "shortcut", "hop"]);
        assert_eq!(parsed.ir.constraints.len(), 2);
        assert_eq!(parsed.ir.style_refs.len(), 1);
        assert_eq!(
            parsed.ir.style_refs[0].target,
            fm_core::IrStyleTarget::Link(1)
        );
    }

    #[test]
    fn dot_group_attributes_reach_every_expanded_edge_and_strict_update() {
        for prefix in ["", "strict "] {
            let parsed = parse_dot(&format!(
                "{prefix}digraph {{ a -> {{b c}} [color=red,label=\"initial [x]\"]; \
                 a -> {{b c}} [label=updated][minlen=2,style=dashed]; }}"
            ));
            let expected_edges = if prefix.is_empty() { 4 } else { 2 };
            assert_eq!(parsed.ir.edges.len(), expected_edges);
            assert_eq!(parsed.ir.graph.edges.len(), expected_edges);
            for (index, edge) in parsed.ir.edges.iter().enumerate() {
                let updated = !prefix.is_empty() || index >= 2;
                let label = edge.label.expect("group label");
                assert_eq!(
                    parsed.ir.labels[label.0].text,
                    if updated { "updated" } else { "initial [x]" }
                );
                assert_eq!(
                    edge.arrow,
                    if updated {
                        ArrowType::DottedArrow
                    } else {
                        ArrowType::Arrow
                    }
                );
                assert_eq!(
                    edge.inline_style
                        .as_ref()
                        .and_then(|style| style.properties.get("stroke-dasharray"))
                        .map(String::as_str),
                    updated.then_some("5 5"),
                    "{prefix}edge {index}"
                );
            }
            assert_eq!(parsed.ir.constraints.len(), 2);
            let styles: Vec<_> = parsed
                .ir
                .style_refs
                .iter()
                .filter_map(|style| match style.target {
                    fm_core::IrStyleTarget::Link(index) => Some((index, style.style.as_str())),
                    _ => None,
                })
                .collect();
            let updated_first = if prefix.is_empty() { 2 } else { 0 };
            assert_eq!(
                styles,
                [
                    (0, "stroke:red"),
                    (1, "stroke:red"),
                    (updated_first, "stroke-dasharray:5 5"),
                    (updated_first + 1, "stroke-dasharray:5 5"),
                ]
            );
        }
    }

    #[test]
    fn undirected_graph_label_arrows_do_not_force_directed_edges() {
        let parsed = parse_dot("graph G { a -- b [label=\"a->b\"]; }");
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Line);
    }

    #[test]
    fn parses_edge_labels() {
        let parsed = parse_dot("digraph G { a -> b [label=\"connects\"]; }");
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.labels.len(), 1);
        assert_eq!(parsed.ir.labels[0].text, "connects");
    }

    #[test]
    fn parses_node_labels_from_attributes() {
        let parsed = parse_dot("graph G { a [label=\"Alpha\"]; a -- b; }");
        assert_eq!(parsed.ir.nodes.len(), 2);
        assert_eq!(parsed.ir.labels.len(), 1);
        assert_eq!(parsed.ir.labels[0].text, "Alpha");
    }

    #[test]
    fn parses_clusters_from_subgraph_blocks() {
        let parsed = parse_dot("digraph G { subgraph cluster_0 { a; b; } a -> b; }");
        assert_eq!(parsed.ir.clusters.len(), 1);
        assert_eq!(parsed.ir.clusters[0].members.len(), 2);
        assert_eq!(parsed.ir.graph.subgraphs.len(), 1);
        assert_eq!(parsed.ir.graph.clusters.len(), 1);
        assert_eq!(
            parsed.ir.graph.subgraphs[0].cluster,
            Some(fm_core::IrClusterId(0))
        );
        assert_eq!(parsed.ir.graph.subgraphs[0].members.len(), 2);
    }

    #[test]
    fn anonymous_brace_group_inside_a_cluster_does_not_close_it_early() {
        // `{ ... }` is a valid anonymous DOT group and does not open a cluster, so its closing
        // brace must not pop one. Before the scope stack tracked braces explicitly, this `}` popped
        // `cluster_0`, and every node after it silently fell outside the cluster.
        let parsed = parse_dot("digraph G { subgraph cluster_0 { a; { b; } c; } a -> c; }");

        assert_eq!(parsed.ir.clusters.len(), 1, "{:?}", parsed.ir.clusters);
        let members: Vec<&str> = parsed.ir.clusters[0]
            .members
            .iter()
            .map(|member| parsed.ir.nodes[member.0].id.as_str())
            .collect();
        assert_eq!(
            members,
            ["a", "b", "c"],
            "every node inside cluster_0 must stay in it, including after the nested group"
        );
    }

    #[test]
    fn rank_same_group_becomes_a_same_rank_constraint() {
        let parsed = parse_dot("digraph G { { rank=same; b; c; } a -> b; a -> c; }");

        assert_eq!(
            parsed.ir.constraints.len(),
            1,
            "{:?}",
            parsed.ir.constraints
        );
        match &parsed.ir.constraints[0] {
            fm_core::IrConstraint::SameRank { node_ids, .. } => {
                assert_eq!(node_ids, &["b".to_string(), "c".to_string()]);
            }
            other => panic!("expected SameRank, got {other:?}"),
        }
        // The group's members are still ordinary nodes, not swallowed by the constraint.
        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert!(ids.contains(&"b") && ids.contains(&"c"), "{ids:?}");
    }

    #[test]
    fn rank_same_accepts_spacing_quotes_and_capitalization() {
        for source in [
            "digraph G { { rank=same; b; c; } }",
            "digraph G { { rank = same; b; c; } }",
            "digraph G { { RANK=SAME; b; c; } }",
            "digraph G { { rank=\"same\"; b; c; } }",
        ] {
            let parsed = parse_dot(source);
            assert_eq!(
                parsed.ir.constraints.len(),
                1,
                "{source} produced {:?}",
                parsed.ir.constraints
            );
        }
    }

    #[test]
    fn rank_same_with_one_member_constrains_nothing() {
        // A single node is already alone on its rank, so emitting a constraint would only inflate
        // the solver's applied count.
        let parsed = parse_dot("digraph G { { rank=same; b; } a -> b; }");
        assert!(
            parsed.ir.constraints.is_empty(),
            "{:?}",
            parsed.ir.constraints
        );
    }

    #[test]
    fn two_rank_same_groups_are_kept_separate() {
        let parsed =
            parse_dot("digraph G { { rank=same; a; b; } { rank=same; c; d; } a -> c; b -> d; }");
        assert_eq!(
            parsed.ir.constraints.len(),
            2,
            "{:?}",
            parsed.ir.constraints
        );
    }

    #[test]
    fn repeating_the_same_rank_group_does_not_duplicate_the_constraint() {
        let parsed = parse_dot("digraph G { { rank=same; a; b; } { rank=same; a; b; } a -> b; }");
        assert_eq!(
            parsed.ir.constraints.len(),
            1,
            "{:?}",
            parsed.ir.constraints
        );
    }

    #[test]
    fn unsupported_rank_values_warn_instead_of_constraining() {
        for value in ["min", "max", "source", "sink"] {
            let parsed = parse_dot(&format!(
                "digraph G {{ {{ rank={value}; a; b; }} a -> b; }}"
            ));
            assert!(
                parsed.ir.constraints.is_empty(),
                "rank={value} must not produce a constraint: {:?}",
                parsed.ir.constraints
            );
            assert!(
                parsed
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(value) && warning.contains("not supported")),
                "rank={value} must warn: {:?}",
                parsed.warnings
            );
        }
    }

    #[test]
    fn rank_same_inside_a_cluster_keeps_both_the_cluster_and_the_constraint() {
        // The two mechanisms share the brace stack, so this is the case where a bug in one shows up
        // as a silent failure of the other.
        let parsed =
            parse_dot("digraph G { subgraph cluster_0 { a; { rank=same; b; c; } d; } a -> d; }");

        assert_eq!(
            parsed.ir.constraints.len(),
            1,
            "{:?}",
            parsed.ir.constraints
        );
        let members: Vec<&str> = parsed.ir.clusters[0]
            .members
            .iter()
            .map(|member| parsed.ir.nodes[member.0].id.as_str())
            .collect();
        assert_eq!(
            members,
            ["a", "b", "c", "d"],
            "the nested rank group must not close the cluster"
        );
    }

    #[test]
    fn rank_same_outside_any_group_warns_rather_than_silently_doing_nothing() {
        let parsed = parse_dot("digraph G { rank=same; a -> b; }");
        assert!(parsed.ir.constraints.is_empty());
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("rank=same")),
            "{:?}",
            parsed.warnings
        );
    }

    /// The style CSS attached to a node id, if any.
    fn node_style_css(parsed: &crate::ParseResult, id: &str) -> Option<String> {
        let node_index = parsed.ir.nodes.iter().position(|node| node.id == id)?;
        parsed.ir.style_refs.iter().find_map(|style| {
            matches!(style.target, fm_core::IrStyleTarget::Node(node_id) if node_id.0 == node_index)
                .then(|| style.style.clone())
        })
    }

    #[test]
    fn splines_maps_to_an_edge_routing_hint() {
        use fm_core::MermaidEdgeRoutingHint;
        for (value, expected) in [
            ("ortho", MermaidEdgeRoutingHint::Orthogonal),
            ("polyline", MermaidEdgeRoutingHint::Orthogonal),
            ("line", MermaidEdgeRoutingHint::Orthogonal),
            ("false", MermaidEdgeRoutingHint::Orthogonal),
            ("curved", MermaidEdgeRoutingHint::Curved),
            ("spline", MermaidEdgeRoutingHint::Curved),
            ("true", MermaidEdgeRoutingHint::Curved),
        ] {
            let parsed = parse_dot(&format!("digraph G {{ splines={value}; a -> b; }}"));
            assert_eq!(
                parsed.ir.meta.edge_routing,
                Some(expected),
                "splines={value}"
            );
        }
    }

    #[test]
    fn absent_splines_leaves_the_routing_hint_unset() {
        // The control: `None` is what lets the caller's LayoutConfig stand.
        let parsed = parse_dot("digraph G { a -> b; }");
        assert_eq!(parsed.ir.meta.edge_routing, None);
    }

    #[test]
    fn unrecognized_splines_warns_and_sets_no_hint() {
        let parsed = parse_dot("digraph G { splines=zigzag; a -> b; }");
        assert_eq!(parsed.ir.meta.edge_routing, None);
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("splines=zigzag")),
            "{:?}",
            parsed.warnings
        );
    }

    #[test]
    fn nodesep_and_ranksep_convert_inches_to_layout_units() {
        // graphviz measures both in inches; 72 units per inch is the documented conversion.
        let parsed = parse_dot("digraph G { nodesep=0.5; ranksep=1.0; a -> b; }");
        assert_eq!(parsed.ir.meta.node_spacing, Some(36));
        assert_eq!(parsed.ir.meta.rank_spacing, Some(72));

        // Rounding, not truncation: 0.49in is 35.28 units, which must land on 35 rather than being
        // floored by a cast.
        let parsed = parse_dot("digraph G { nodesep=0.49; a -> b; }");
        assert_eq!(parsed.ir.meta.node_spacing, Some(35));
    }

    #[test]
    fn absent_spacing_leaves_the_hints_unset() {
        // The control: `None` is what tells the layout to keep its own default, so an unconditional
        // Some(0) would silently collapse every diagram's spacing.
        let parsed = parse_dot("digraph G { a -> b; }");
        assert_eq!(parsed.ir.meta.node_spacing, None);
        assert_eq!(parsed.ir.meta.rank_spacing, None);
    }

    #[test]
    fn ranksep_takes_the_leading_number_of_a_list_form() {
        // DOT allows `ranksep="0.75 equally"`; only the number is usable here.
        let parsed = parse_dot("digraph G { ranksep=\"0.75 equally\"; a -> b; }");
        assert_eq!(parsed.ir.meta.rank_spacing, Some(54));
    }

    #[test]
    fn non_numeric_spacing_warns_and_leaves_the_default() {
        let parsed = parse_dot("digraph G { nodesep=equally; ranksep=wide; a -> b; }");
        assert_eq!(parsed.ir.meta.node_spacing, None);
        assert_eq!(parsed.ir.meta.rank_spacing, None);
        for key in ["nodesep", "ranksep"] {
            assert!(
                parsed.warnings.iter().any(|w| w.contains(key)),
                "{key} must be reported: {:?}",
                parsed.warnings
            );
        }
    }

    #[test]
    fn spacing_statements_do_not_become_nodes() {
        let parsed = parse_dot("digraph G { nodesep=0.5; ranksep=1.0; a -> b; }");
        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"], "{ids:?}");
    }

    #[test]
    fn bgcolor_sets_the_theme_background() {
        for source in [
            "digraph G { bgcolor=lightyellow; a -> b; }",
            "digraph G { bgcolor=\"lightyellow\"; a -> b; }",
            "digraph G { graph [bgcolor=lightyellow]; a -> b; }",
        ] {
            let parsed = parse_dot(source);
            assert_eq!(
                parsed
                    .ir
                    .meta
                    .theme_overrides
                    .theme_variables
                    .get("background")
                    .map(String::as_str),
                Some("lightyellow"),
                "{source}"
            );
            let ids: Vec<&str> = parsed
                .ir
                .nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect();
            assert_eq!(ids, ["a", "b"], "{source}");
        }
    }

    #[test]
    fn no_bgcolor_leaves_the_theme_untouched() {
        // The control: an unconditional insert would make the assertions above vacuous.
        let parsed = parse_dot("digraph G { a -> b; }");
        assert!(
            parsed.ir.meta.theme_overrides.theme_variables.is_empty(),
            "{:?}",
            parsed.ir.meta.theme_overrides.theme_variables
        );
    }

    #[test]
    fn bgcolor_inside_a_cluster_is_refused_rather_than_recolouring_the_canvas() {
        // A cluster's bgcolor is that GROUP's fill, which needs an IrStyleTarget::Cluster this IR does
        // not have. Applying it to the whole diagram would be visibly wrong, so it is reported.
        let parsed = parse_dot("digraph G { subgraph cluster_0 { bgcolor=red; a; } }");
        assert!(
            !parsed
                .ir
                .meta
                .theme_overrides
                .theme_variables
                .contains_key("background"),
            "a cluster bgcolor must not become the diagram background"
        );
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("bgcolor")),
            "{:?}",
            parsed.warnings
        );
    }

    #[test]
    fn bare_graph_attributes_are_consumed_not_turned_into_nodes() {
        // Per the DOT grammar a bare `ID = ID` at statement position sets a graph attribute. The node
        // parser accepts almost anything as an id and runs late in the dispatch chain, so every such
        // attribute this engine does not implement used to become a stray box — the same family as
        // the graph/node/edge defaults and the cluster label statement.
        let parsed = parse_dot(
            "digraph G { bgcolor=white; ratio=fill; size=\"6,6\"; splines=ortho; nodesep=0.5; ranksep=1.2; a -> b; }",
        );

        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["a", "b"],
            "graph attributes must not become nodes: {ids:?}"
        );

        // Degrading silently would be worse than a stray box: it would look like support. Each
        // unimplemented attribute is named in a warning. `bgcolor`, `nodesep` and `ranksep` are
        // deliberately absent from this list — they ARE implemented now, so warning about them would
        // be the false report. `splines` joined them once EdgeRouting::Spline was made to do
        // something (bd-hfaw). `ratio` and `size` are canvas-fitting semantics with no equivalent
        // here, so they may stay on this list.
        for key in ["ratio", "size"] {
            assert!(
                parsed
                    .ir
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains(key))
                    || parsed.warnings.iter().any(|w| w.contains(key)),
                "{key} must be reported as unsupported: {:?}",
                parsed.warnings
            );
        }
    }

    #[test]
    fn the_graph_attribute_consumer_does_not_swallow_nodes_or_edges() {
        // The boundary a generic `key=value` consumer must respect. Each of these carries an `=` and
        // must still parse as what it is.
        let parsed = parse_dot(
            "digraph G { bgcolor=white; a [shape=box]; b [label=\"B\"]; a -> b [minlen=2]; }",
        );

        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"], "{ids:?}");
        assert_eq!(
            parsed.ir.nodes[0].shape,
            NodeShape::Rect,
            "shape=box → rect"
        );
        assert_eq!(parsed.ir.edges.len(), 1, "the edge must survive");
        assert_eq!(
            parsed.ir.constraints.len(),
            1,
            "minlen on the edge must still constrain: {:?}",
            parsed.ir.constraints
        );
    }

    #[test]
    fn a_quoted_attribute_key_is_still_consumed() {
        // DOT allows quoted ids, so `"bgcolor"=white` is the same statement and must not become a
        // node called `"bgcolor"`.
        let parsed = parse_dot("digraph G { \"bgcolor\"=white; a -> b; }");
        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"], "{ids:?}");
    }

    #[test]
    fn top_level_label_statement_becomes_the_diagram_title() {
        let parsed = parse_dot("digraph G { label=\"System Overview\"; a -> b; }");
        assert_eq!(
            parsed.ir.meta.title.as_deref(),
            Some("System Overview"),
            "a graph-level label is the diagram title"
        );
        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn repeated_dot_node_declarations_replace_only_explicit_labels_and_shapes() {
        for (header, operator) in [
            ("digraph", "->"),
            ("strict digraph", "->"),
            ("graph", "--"),
            ("strict graph", "--"),
        ] {
            for (update, shape, text) in [
                (r#"A [shape=box,label="New"];"#, NodeShape::Rect, "New"),
                ("A [shape=diamond];", NodeShape::Diamond, "Old"),
                (r#"A [label="New"];"#, NodeShape::Circle, "New"),
                (r#"A [label=""]; A;"#, NodeShape::Circle, ""),
                (
                    r#"A [shape=box]; A [shape=hexagon,label="New"]; A [color=red];"#,
                    NodeShape::Hexagon,
                    "New",
                ),
                ("A [shape=unknown,label];", NodeShape::Circle, "Old"),
            ] {
                let parsed = parse_dot(&format!(
                    "{header} {{ A [shape=circle,label=Old]; B [shape=diamond,label=Old]; \
                     A {operator} B; {update} A; }}"
                ));
                assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
                assert_eq!(parsed.ir.nodes.len(), 2, "{header}: {update}");
                assert_eq!(parsed.ir.graph.nodes.len(), 2);
                assert_eq!(parsed.ir.edges.len(), 1);
                assert_eq!(parsed.ir.graph.edges.len(), 1);
                assert_eq!(parsed.ir.nodes[0].id, "A");
                assert_eq!(parsed.ir.nodes[0].shape, shape, "{header}: {update}");
                assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[0]), text);
                // Both declarations initially interned the same label. Updating A must never
                // change B's shared label value or shape.
                assert_eq!(parsed.ir.nodes[1].shape, NodeShape::Diamond);
                assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[1]), "Old");
                let edge = &parsed.ir.edges[0];
                assert_eq!(edge.from, fm_core::IrEndpoint::Node(fm_core::IrNodeId(0)));
                assert_eq!(edge.to, fm_core::IrEndpoint::Node(fm_core::IrNodeId(1)));
                assert_eq!(
                    (parsed.ir.graph.edges[0].from, parsed.ir.graph.edges[0].to),
                    (edge.from, edge.to)
                );
            }
        }
    }

    #[test]
    fn dot_node_annotation_updates_preserve_creation_defaults_and_exact_identity() {
        let parsed = parse_dot(
            r#"digraph {
                node [shape=circle,fontcolor=red];
                subgraph cluster_first { " a " -> B; }
                node [shape=diamond,fontcolor=blue];
                " a " [label=Alpha];
                B [shape=box];
                C;
                subgraph cluster_second {
                    node [shape=hexagon];
                    " a " [label=Updated];
                    B [label=Beta];
                    D;
                }
                " a ";
                B;
            }"#,
        );
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert_eq!(parsed.ir.nodes.len(), 4);
        assert_eq!(parsed.ir.graph.nodes.len(), 4);
        assert_eq!(parsed.ir.edges.len(), 1);
        assert_eq!(parsed.ir.graph.edges.len(), 1);
        for (index, id, shape, text, color) in [
            (0, " a ", NodeShape::Circle, "Updated", "red"),
            (1, "B", NodeShape::Rect, "Beta", "red"),
            (2, "C", NodeShape::Diamond, "C", "blue"),
            (3, "D", NodeShape::Hexagon, "D", "blue"),
        ] {
            assert_eq!(parsed.ir.nodes[index].id, id);
            assert_eq!(parsed.ir.nodes[index].shape, shape);
            assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[index]), text);
            assert_eq!(
                parsed
                    .ir
                    .resolved_node_style(index)
                    .get("color")
                    .map(String::as_str),
                Some(color)
            );
            assert_eq!(
                parsed.ir.graph.nodes[index].node_id,
                fm_core::IrNodeId(index)
            );
        }
        assert_eq!(parsed.ir.clusters.len(), 2);
        assert_eq!(
            parsed.ir.clusters[0].members,
            [fm_core::IrNodeId(0), fm_core::IrNodeId(1)]
        );
        assert_eq!(
            parsed.ir.clusters[1].members,
            [
                fm_core::IrNodeId(0),
                fm_core::IrNodeId(1),
                fm_core::IrNodeId(3)
            ]
        );
        assert_eq!(
            parsed.ir.graph.nodes[0].clusters,
            [fm_core::IrClusterId(0), fm_core::IrClusterId(1)]
        );
        assert_eq!(
            parsed.ir.graph.nodes[1].clusters,
            [fm_core::IrClusterId(0), fm_core::IrClusterId(1)]
        );
    }

    #[test]
    fn explicit_empty_dot_node_labels_stay_empty_until_replaced() {
        for empty in [r#""""#, r#""   ""#, "<<B></B>>"] {
            for (restore, expected) in [("", ""), (r#"A [label="Restored"];"#, "Restored")] {
                let parsed = parse_dot(&format!(
                    "digraph {{ A [label=Shared]; B [label=Shared]; C [label={empty}]; \
                     A [label={empty}]; A [shape=diamond]; C; A -> B; B -> C [label=\"\"]; \
                     {restore} }}"
                ));
                assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
                assert_eq!(parsed.ir.nodes.len(), 3);
                assert!(parsed.ir.nodes[0].label.is_some());
                assert!(parsed.ir.nodes[2].label.is_some());
                assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[0]), expected);
                assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[1]), "Shared");
                assert_eq!(parsed.ir.node_display_text(&parsed.ir.nodes[2]), "");
                assert_eq!(parsed.ir.nodes[0].shape, NodeShape::Diamond);
                assert_eq!(parsed.ir.edges.len(), 2);
                assert!(
                    parsed.ir.edges[1].label.is_none(),
                    "edge empty-label behavior is unchanged"
                );
            }
        }
    }

    #[test]
    fn a_node_label_attribute_is_not_mistaken_for_a_label_statement() {
        // The narrowness check: `a [label="x"]` must stay a node with a label, not be swallowed as a
        // group-naming statement.
        let parsed = parse_dot("digraph G { a [label=\"Alpha\"]; }");
        assert_eq!(parsed.ir.nodes.len(), 1);
        assert_eq!(parsed.ir.nodes[0].id, "a");
        let label = parsed.ir.nodes[0]
            .label
            .and_then(|id| parsed.ir.labels.get(id.0))
            .map(|label| label.text.as_str());
        assert_eq!(label, Some("Alpha"));
        assert_eq!(parsed.ir.meta.title, None, "a node label is not a title");
    }

    #[test]
    fn nested_cluster_labels_attach_to_their_own_cluster() {
        let parsed = parse_dot(
            "digraph G { subgraph cluster_0 { label=\"Outer\"; subgraph cluster_1 { label=\"Inner\"; x; } y; } }",
        );
        let title_of = |index: usize| {
            parsed.ir.clusters[index]
                .title
                .and_then(|id| parsed.ir.labels.get(id.0))
                .map(|label| label.text.as_str())
        };
        assert_eq!(parsed.ir.clusters.len(), 2);
        assert_eq!(title_of(0), Some("Outer"));
        assert_eq!(
            title_of(1),
            Some("Inner"),
            "the inner label must not overwrite the outer cluster's title"
        );
    }

    #[test]
    fn cluster_label_statement_sets_the_title_and_makes_no_node() {
        // `label="…"` inside a subgraph body is how DOT names a cluster — it is the standard
        // spelling, not an edge case. It must set the cluster title, and it must NOT be read as a
        // node id, which would draw a stray box labelled `label`.
        let parsed = parse_dot("digraph G { subgraph cluster_0 { label=\"Backend\"; a; b; } }");

        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"], "a label statement must not become a node");
        assert_eq!(parsed.ir.clusters.len(), 1);
        let title = parsed.ir.clusters[0]
            .title
            .and_then(|label_id| parsed.ir.labels.get(label_id.0))
            .map(|label| label.text.as_str());
        assert_eq!(
            title,
            Some("Backend"),
            "the cluster must take its title from the label statement"
        );
    }

    #[test]
    fn penwidth_and_font_attributes_become_css_on_nodes() {
        let parsed = parse_dot("digraph G { a [penwidth=3, fontsize=18, fontname=Georgia]; }");
        let css = node_style_css(&parsed, "a").expect("style for a");
        // DOT points become CSS pixels for all consumers; penwidth remains bare SVG user units.
        assert!(css.contains("stroke-width:3"), "{css}");
        assert!(css.contains("font-size:24px"), "{css}");
        assert!(css.contains("font-family:Georgia"), "{css}");
    }

    #[test]
    fn font_sizes_convert_points_to_pixels_without_rounding_away_fractions() {
        for (declared, expected) in [
            ("12", "16px"),
            ("18.75", "25px"),
            ("3.375pt", "4.5px"),
            (" 6 PT ", "8px"),
            ("0.75", "1px"),
            ("384pt", "512px"),
        ] {
            let parsed = parse_dot(&format!(
                "digraph G {{ a [fontsize=\"{declared}\"]; a -> b [fontsize=\"{declared}\"]; }}"
            ));
            let node = parsed.ir.resolved_node_style(0);
            assert_eq!(
                node.get("font-size").map(String::as_str),
                Some(expected),
                "node fontsize={declared}"
            );
            let edge = &parsed.ir.edges[0].inline_style.as_ref().unwrap().properties;
            assert_eq!(
                edge.get("font-size").map(String::as_str),
                Some(expected),
                "edge fontsize={declared}"
            );
        }
    }

    #[test]
    fn font_size_defaults_and_repeated_updates_convert_exactly_once() {
        let parsed = parse_dot(
            "strict digraph G {
                node [fontsize=12];
                edge [fontsize=9];
                A -> B [label=Existing];
                node [fontsize=18.75];
                edge [fontsize=12.375];
                A [color=red];
                B [fontsize=6.75];
                C;
                A -> B [color=blue];
                B -> C [label=New];
            }",
        );
        assert_eq!((parsed.ir.nodes.len(), parsed.ir.edges.len()), (3, 2));
        for (index, expected) in [(0, "16px"), (1, "9px"), (2, "25px")] {
            assert_eq!(
                parsed
                    .ir
                    .resolved_node_style(index)
                    .get("font-size")
                    .map(String::as_str),
                Some(expected),
                "node {index}"
            );
        }
        for (index, expected) in [(0, "12px"), (1, "16.5px")] {
            assert_eq!(
                parsed.ir.edges[index]
                    .inline_style
                    .as_ref()
                    .unwrap()
                    .properties
                    .get("font-size")
                    .map(String::as_str),
                Some(expected),
                "edge {index}"
            );
        }
    }

    #[test]
    fn invalid_font_sizes_keep_inherited_and_existing_typography() {
        for value in [
            "",
            "0",
            "-12",
            "NaN",
            "inf",
            "1e309",
            "1e-50",
            "384.0001",
            "12px",
            "12ptpt",
            "12pt;fill:red",
        ] {
            let parsed = parse_dot(&format!(
                "strict digraph G {{
                    node [fontsize=12];
                    edge [fontsize=9];
                    a -> b;
                    a [fontsize=\"{value}\"];
                    a -> b [fontsize=\"{value}\"];
                    node [fontsize=\"{value}\"];
                    edge [fontsize=\"{value}\"];
                    b -> c;
                }}"
            ));
            assert_eq!((parsed.ir.nodes.len(), parsed.ir.edges.len()), (3, 2));
            for index in 0..parsed.ir.nodes.len() {
                assert_eq!(
                    parsed
                        .ir
                        .resolved_node_style(index)
                        .get("font-size")
                        .map(String::as_str),
                    Some("16px"),
                    "invalid {value:?} changed node {index}"
                );
            }
            for (index, edge) in parsed.ir.edges.iter().enumerate() {
                assert_eq!(
                    edge.inline_style
                        .as_ref()
                        .unwrap()
                        .properties
                        .get("font-size")
                        .map(String::as_str),
                    Some("12px"),
                    "invalid {value:?} changed edge {index}"
                );
            }
        }
    }

    #[test]
    fn fontcolor_is_independent_of_shape_fill_and_border() {
        let parsed = parse_dot("digraph G { a [fontcolor=green, fillcolor=red, color=blue]; b; }");
        assert_eq!(
            parsed.ir.resolved_node_style(0),
            std::collections::BTreeMap::from([
                ("color".to_string(), "green".to_string()),
                ("fill".to_string(), "red".to_string()),
                ("stroke".to_string(), "blue".to_string()),
            ])
        );
        assert!(parsed.ir.resolved_node_style(1).is_empty());
    }

    #[test]
    fn fontcolor_defaults_follow_node_creation_scope_and_explicit_updates() {
        let parsed = parse_dot(
            r##"digraph G {
                node [fontcolor="#123456", color="#112233", fillcolor="#334455"];
                Existing;
                subgraph cluster_inner {
                    node [fontcolor="#abcdef"];
                    Existing -> New;
                    Local [fontcolor="#fedcba"];
                    Local -> New;
                }
                node [fontcolor="#654321", color="#778899"];
                Existing;
                New [label="New title"];
                Local [fontcolor="#0f0f0f"];
                Later -> Existing;
            }"##,
        );
        assert_eq!(parsed.ir.nodes.len(), 4);
        assert_eq!(parsed.ir.edges.len(), 3);
        for (id, color, stroke) in [
            ("Existing", "#123456", "#112233"),
            ("New", "#abcdef", "#112233"),
            ("Local", "#0f0f0f", "#112233"),
            ("Later", "#654321", "#778899"),
        ] {
            let index = parsed
                .ir
                .nodes
                .iter()
                .position(|node| node.id == id)
                .unwrap();
            let style = parsed.ir.resolved_node_style(index);
            assert_eq!(style.get("color").map(String::as_str), Some(color), "{id}");
            assert_eq!(
                style.get("stroke").map(String::as_str),
                Some(stroke),
                "{id}"
            );
            assert_eq!(
                style.get("fill").map(String::as_str),
                Some("#334455"),
                "{id}"
            );
        }
    }

    #[test]
    fn repeated_node_visuals_resolve_raw_attributes_before_generating_css() {
        let parsed = parse_dot(
            "digraph G {
                node [style=filled, fontcolor=navy];
                A [color=red];
                A [color=blue];
                B [fillcolor=yellow];
                B [style=filled, color=blue];
                C [color=red];
                C [style=solid, fontcolor=green];
            }",
        );
        assert_eq!(parsed.ir.nodes.len(), 3);
        for (index, fill, stroke, text) in [
            (0, Some("blue"), Some("blue"), "navy"),
            (1, Some("yellow"), Some("blue"), "navy"),
            (2, None, Some("red"), "green"),
        ] {
            let style = parsed.ir.resolved_node_style(index);
            assert_eq!(style.get("fill").map(String::as_str), fill, "node {index}");
            assert_eq!(
                style.get("stroke").map(String::as_str),
                stroke,
                "node {index}"
            );
            assert_eq!(
                style.get("color").map(String::as_str),
                Some(text),
                "node {index}"
            );
        }
        assert_eq!(
            parsed.ir.style_refs.len(),
            3,
            "each node owns one current generated declaration"
        );
    }

    #[test]
    fn edge_fontcolor_defaults_scope_chains_and_strict_updates() {
        let parsed = parse_dot(
            r##"strict digraph G {
                edge [color="#123456", fontcolor="#112233"];
                A -> B [label="First"];
                subgraph cluster_inner {
                    edge [color="#778899", fontcolor="#abcdef"];
                    B -> C -> D [label="Inside"];
                    A -> B [fontcolor="#fedcba"];
                }
                D -> E [label="After"];
            }"##,
        );
        assert_eq!(parsed.ir.edges.len(), 4);
        for (index, color, stroke) in [
            (0, "#fedcba", "#123456"),
            (1, "#abcdef", "#778899"),
            (2, "#abcdef", "#778899"),
            (3, "#112233", "#123456"),
        ] {
            let style = &parsed.ir.edges[index]
                .inline_style
                .as_ref()
                .unwrap()
                .properties;
            assert_eq!(
                style.get("color").map(String::as_str),
                Some(color),
                "edge {index}"
            );
            assert_eq!(
                style.get("stroke").map(String::as_str),
                Some(stroke),
                "edge {index}"
            );
        }
    }

    #[test]
    fn fontcolor_keeps_functional_alpha_but_cannot_inject_style_properties() {
        let parsed = parse_dot(r#"digraph G { a [fontcolor="rgba(1, 2, 3, 0.5)"]; }"#);
        assert_eq!(
            parsed
                .ir
                .resolved_node_style(0)
                .get("color")
                .map(String::as_str),
            Some("rgba(1, 2, 3, 0.5)")
        );
        assert!(!parsed.ir.resolved_node_style(0).contains_key("opacity"));
        for value in [
            "red;fill:orange",
            "red,fill:orange",
            "url(https://example.com/paint)",
            "expression(alert(1))",
            "<script>",
        ] {
            let parsed = parse_dot(&format!(
                "digraph G {{ a [fontcolor=\"{value}\"]; a -> b [fontcolor=\"{value}\"]; }}"
            ));
            assert_eq!(parsed.ir.nodes.len(), 2);
            assert_eq!(parsed.ir.edges.len(), 1);
            assert!(
                parsed.ir.style_refs.is_empty(),
                "unsafe color accepted: {value}"
            );
        }
    }

    #[test]
    fn penwidth_and_font_attributes_become_css_on_edges() {
        let parsed = parse_dot("digraph G { a -> b [penwidth=2, fontsize=9, color=red]; }");
        let css = parsed
            .ir
            .style_refs
            .iter()
            .find(|style| matches!(style.target, fm_core::IrStyleTarget::Link(_)))
            .map(|style| style.style.clone())
            .expect("link style");
        assert!(css.contains("stroke:red"), "{css}");
        assert!(css.contains("stroke-width:2"), "{css}");
        assert!(css.contains("font-size:12px"), "{css}");
    }

    #[test]
    fn an_edge_ignores_style_filled_because_it_has_no_interior() {
        // The node rule (style=filled makes `color` the fill) must NOT leak to edges: an edge has no
        // interior, so its color is always the stroke.
        let parsed = parse_dot("digraph G { a -> b [style=filled, color=red]; }");
        let css = parsed
            .ir
            .style_refs
            .iter()
            .find(|style| matches!(style.target, fm_core::IrStyleTarget::Link(_)))
            .map(|style| style.style.clone())
            .expect("link style");
        assert_eq!(css, "stroke:red,stroke-dasharray:none");
    }

    #[test]
    fn font_and_width_defaults_apply_and_merge_with_per_element_values() {
        let parsed =
            parse_dot("digraph G { node [fontname=Georgia, penwidth=4]; a; b [penwidth=1]; }");
        let css_a = node_style_css(&parsed, "a").expect("style for a");
        assert!(
            css_a.contains("font-family:Georgia") && css_a.contains("stroke-width:4"),
            "{css_a}"
        );

        // `b` overrides only the width and must keep the inherited font.
        let css_b = node_style_css(&parsed, "b").expect("style for b");
        assert!(css_b.contains("stroke-width:1"), "{css_b}");
        assert!(
            css_b.contains("font-family:Georgia"),
            "the inherited font must survive a width override: {css_b}"
        );
    }

    #[test]
    fn edge_font_defaults_revert_at_the_end_of_a_subgraph() {
        let parsed =
            parse_dot("digraph G { subgraph cluster_0 { edge [penwidth=5]; a -> b; } c -> d; }");
        let link_styles: Vec<(usize, String)> = parsed
            .ir
            .style_refs
            .iter()
            .filter_map(|style| match style.target {
                fm_core::IrStyleTarget::Link(index) => Some((index, style.style.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            link_styles.len(),
            1,
            "only the in-scope edge may be styled: {link_styles:?}"
        );
        assert_eq!(link_styles[0].0, 0);
        assert!(link_styles[0].1.contains("stroke-width:5"));
    }

    #[test]
    fn node_fillcolor_becomes_a_fill_and_color_becomes_a_stroke() {
        let parsed = parse_dot("digraph G { a [fillcolor=red]; b [color=blue]; }");
        assert_eq!(node_style_css(&parsed, "a").as_deref(), Some("fill:red"));
        assert_eq!(node_style_css(&parsed, "b").as_deref(), Some("stroke:blue"));
    }

    #[test]
    fn filled_nodes_keep_the_border_color_and_use_it_as_a_fallback_fill() {
        let parsed = parse_dot(
            "digraph G {
                a [style=filled, color=red];
                b [style=filled, color=blue, fillcolor=red];
                c [style=dashed, color=green];
                c [style=filled];
                d [color=purple];
            }",
        );
        for (index, fill, stroke, dash) in [
            (0, Some("red"), "red", Some("none")),
            (1, Some("red"), "blue", Some("none")),
            (2, Some("green"), "green", Some("none")),
            (3, None, "purple", None),
        ] {
            let style = parsed.ir.resolved_node_style(index);
            assert_eq!(style.get("fill").map(String::as_str), fill);
            assert_eq!(style.get("stroke").map(String::as_str), Some(stroke));
            assert_eq!(style.get("stroke-dasharray").map(String::as_str), dash);
        }
    }

    #[test]
    fn a_node_with_no_color_attributes_gets_no_style_entry() {
        // The control: an unconditional style entry would make every assertion above vacuous, and
        // would also emit dead CSS for every plain node.
        let parsed = parse_dot("digraph G { a; b -> c; }");
        assert!(
            parsed.ir.style_refs.is_empty(),
            "plain nodes must not carry styles: {:?}",
            parsed.ir.style_refs
        );
    }

    #[test]
    fn node_color_defaults_apply_and_merge_attribute_by_attribute() {
        // `b` names only fillcolor, so it must still inherit the default border color rather than
        // losing it to an all-or-nothing override.
        let parsed = parse_dot("digraph G { node [color=blue]; a; b [fillcolor=red]; }");
        assert_eq!(node_style_css(&parsed, "a").as_deref(), Some("stroke:blue"));
        assert_eq!(
            node_style_css(&parsed, "b").as_deref(),
            Some("fill:red,stroke:blue")
        );
    }

    #[test]
    fn node_color_defaults_revert_at_the_end_of_a_subgraph() {
        let parsed =
            parse_dot("digraph G { subgraph cluster_0 { node [color=blue]; inner; } outer; }");
        assert_eq!(
            node_style_css(&parsed, "inner").as_deref(),
            Some("stroke:blue")
        );
        assert_eq!(node_style_css(&parsed, "outer"), None);
    }

    #[test]
    fn edge_color_becomes_a_link_style_on_the_right_edge() {
        let parsed = parse_dot("digraph G { a -> b; c -> d [color=red]; }");
        let link_styles: Vec<(usize, &str)> = parsed
            .ir
            .style_refs
            .iter()
            .filter_map(|style| match style.target {
                fm_core::IrStyleTarget::Link(index) => Some((index, style.style.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            link_styles,
            [(1, "stroke:red")],
            "only the second edge is colored, and it must be addressed by ITS index"
        );
    }

    #[test]
    fn edge_color_default_applies_and_loses_to_a_per_edge_color() {
        let parsed = parse_dot("digraph G { edge [color=blue]; a -> b; c -> d [color=red]; }");
        let styles: Vec<&str> = parsed
            .ir
            .style_refs
            .iter()
            .filter(|style| matches!(style.target, fm_core::IrStyleTarget::Link(_)))
            .map(|style| style.style.as_str())
            .collect();
        assert_eq!(styles, ["stroke:blue", "stroke:red"]);
    }

    #[test]
    fn edge_style_selects_the_line_family() {
        for (style, expected) in [
            ("dashed", ArrowType::DottedArrow),
            ("dotted", ArrowType::DottedArrow),
            ("bold", ArrowType::ThickArrow),
        ] {
            let parsed = parse_dot(&format!("digraph G {{ a -> b [style={style}]; }}"));
            assert_eq!(parsed.ir.edges[0].arrow, expected, "style={style}");
        }
        // Undirected graphs get the line forms, not the arrow forms.
        let parsed = parse_dot("graph G { a -- b [style=dashed]; }");
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::DottedLine);
        let parsed = parse_dot("graph G { a -- b [style=bold]; }");
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::ThickLine);
    }

    #[test]
    fn plain_edges_keep_their_arrow_when_no_style_is_given() {
        // The control: without `style` the arrow must be unchanged, or the assertions above could be
        // satisfied by a parser that always rewrites the arrow.
        assert_eq!(
            parse_dot("digraph G { a -> b; }").ir.edges[0].arrow,
            ArrowType::Arrow
        );
        assert_eq!(
            parse_dot("graph G { a -- b; }").ir.edges[0].arrow,
            ArrowType::Line
        );
    }

    #[test]
    fn unsupported_edge_style_tokens_warn_without_losing_supported_tokens_or_topology() {
        let parsed = parse_dot("digraph G { a -> b [style=\"tapered,bold,dotted\"]; }");
        assert_eq!((parsed.ir.nodes.len(), parsed.ir.edges.len()), (2, 1));
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::ThickArrow);
        assert_eq!(
            parsed.ir.edges[0].inline_style.as_ref().unwrap().properties["stroke-dasharray"],
            "1 3"
        );
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("tapered"))
        );

        let parsed = parse_dot("digraph G { edge [style=bold]; a -> b [style=tapered]; }");
        assert_eq!(parsed.ir.edges[0].arrow, ArrowType::Arrow);
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("tapered"))
        );
    }

    #[test]
    fn edge_style_lists_combine_weight_pattern_and_visibility() {
        for (style, arrow, dash) in [
            ("bold,dashed", ArrowType::ThickArrow, "5 5"),
            ("dashed,bold", ArrowType::ThickArrow, "5 5"),
            ("bold,dotted", ArrowType::ThickArrow, "1 3"),
            ("dotted,bold", ArrowType::ThickArrow, "1 3"),
            ("bold,dotted,solid", ArrowType::ThickArrow, "none"),
            ("dashed,solid,dotted", ArrowType::DottedArrow, "1 3"),
            ("invis,bold,dashed", ArrowType::Invisible, "5 5"),
            ("bold,dashed,invis", ArrowType::Invisible, "5 5"),
            ("invis,solid", ArrowType::Invisible, "none"),
        ] {
            let parsed = parse_dot(&format!(
                "digraph G {{ a -> b [style=\"{style}\", label=caption, minlen=3]; }}"
            ));
            assert_eq!(parsed.ir.edges[0].arrow, arrow, "{style}");
            assert_eq!(parsed.ir.graph.edges.len(), 1, "{style}");
            assert_eq!(parsed.ir.constraints.len(), 1, "{style}");
            let edge = &parsed.ir.edges[0];
            assert_eq!(parsed.ir.labels[edge.label.unwrap().0].text, "caption");
            assert_eq!(
                edge.inline_style.as_ref().unwrap().properties["stroke-dasharray"],
                dash,
                "{style}"
            );
            assert!(parsed.warnings.is_empty(), "{style}: {:?}", parsed.warnings);
        }
    }

    #[test]
    fn invisible_edge_defaults_revert_at_scope_exit_and_explicit_empty_style_restores_edges() {
        let parsed = parse_dot(
            "digraph G {
                edge [style=\"bold,dashed\"];
                A -> B;
                subgraph cluster_inner {
                    edge [style=invis];
                    B -> C -> D [label=hidden];
                    C -> E [style=\"\"];
                }
                D -> F;
            }",
        );
        assert_eq!(parsed.ir.edges.len(), 5);
        let arrows: Vec<_> = parsed.ir.edges.iter().map(|edge| edge.arrow).collect();
        assert_eq!(
            arrows,
            [
                ArrowType::ThickArrow,
                ArrowType::Invisible,
                ArrowType::Invisible,
                ArrowType::Arrow,
                ArrowType::ThickArrow
            ]
        );
        for (index, dash) in [(0, "5 5"), (3, "none"), (4, "5 5")] {
            assert_eq!(
                parsed.ir.edges[index]
                    .inline_style
                    .as_ref()
                    .unwrap()
                    .properties["stroke-dasharray"],
                dash
            );
        }
    }

    #[test]
    fn strict_edge_updates_replace_style_lists_without_resampling_defaults_or_leaving_dashes() {
        let parsed = parse_dot(
            "strict digraph G {
                edge [style=\"bold,dotted\", color=red, penwidth=4];
                A -> B [label=kept];
                edge [style=invis, color=green, penwidth=9];
                A -> B [fontcolor=blue];
                B -> C;
                A -> B [style=solid];
                B -> C [style=\"bold,dashed\"];
                B -> C [label=visible];
                C -> D;
            }",
        );
        assert_eq!(parsed.ir.edges.len(), 3);
        for (index, arrow, dash, color, width) in [
            (0, ArrowType::Arrow, "none", "red", "4"),
            (1, ArrowType::ThickArrow, "5 5", "green", "9"),
            (2, ArrowType::Invisible, "none", "green", "9"),
        ] {
            let edge = &parsed.ir.edges[index];
            let properties = &edge.inline_style.as_ref().unwrap().properties;
            assert_eq!(edge.arrow, arrow, "edge {index}");
            assert_eq!(properties["stroke-dasharray"], dash, "edge {index}");
            assert_eq!(properties["stroke"], color, "edge {index}");
            assert_eq!(properties["stroke-width"], width, "edge {index}");
        }
        assert_eq!(
            parsed.ir.labels[parsed.ir.edges[0].label.unwrap().0].text,
            "kept"
        );
        assert_eq!(
            parsed.ir.labels[parsed.ir.edges[1].label.unwrap().0].text,
            "visible"
        );
    }

    #[test]
    fn node_shape_default_applies_to_later_nodes_and_edge_endpoints() {
        let parsed = parse_dot("digraph G { node [shape=diamond]; a; b -> c; }");
        for node in &parsed.ir.nodes {
            assert_eq!(
                node.shape,
                NodeShape::Diamond,
                "{} should inherit the default shape",
                node.id
            );
        }
    }

    #[test]
    fn an_explicit_shape_overrides_the_default() {
        let parsed = parse_dot("digraph G { node [shape=diamond]; a [shape=circle]; b; }");
        let shape_of = |id: &str| {
            parsed
                .ir
                .nodes
                .iter()
                .find(|node| node.id == id)
                .map(|node| node.shape)
                .expect(id)
        };
        assert_eq!(shape_of("a"), NodeShape::Circle);
        assert_eq!(shape_of("b"), NodeShape::Diamond);
    }

    #[test]
    fn defaults_declared_before_a_node_do_not_apply_retroactively() {
        // DOT default statements affect what FOLLOWS them. A node declared earlier keeps its shape.
        let parsed = parse_dot("digraph G { a; node [shape=diamond]; b; a -> b; }");
        let shape_of = |id: &str| {
            parsed
                .ir
                .nodes
                .iter()
                .find(|node| node.id == id)
                .map(|node| node.shape)
                .expect(id)
        };
        assert_eq!(shape_of("a"), NodeShape::Rect);
        assert_eq!(shape_of("b"), NodeShape::Diamond);
    }

    #[test]
    fn defaults_are_scoped_to_the_subgraph_that_declares_them() {
        // The scoping rule DOT specifies, and the reason defaults ride the brace stack: a default
        // set inside a subgraph reverts at its `}`.
        let parsed =
            parse_dot("digraph G { subgraph cluster_0 { node [shape=diamond]; inner; } outer; }");
        let shape_of = |id: &str| {
            parsed
                .ir
                .nodes
                .iter()
                .find(|node| node.id == id)
                .map(|node| node.shape)
                .expect(id)
        };
        assert_eq!(shape_of("inner"), NodeShape::Diamond);
        assert_eq!(
            shape_of("outer"),
            NodeShape::Rect,
            "a default set inside the subgraph must not leak past its closing brace"
        );
    }

    #[test]
    fn defaults_inherit_into_nested_subgraphs() {
        let parsed =
            parse_dot("digraph G { node [shape=diamond]; subgraph cluster_0 { inner; } outer; }");
        for node in &parsed.ir.nodes {
            assert_eq!(node.shape, NodeShape::Diamond, "{}", node.id);
        }
    }

    #[test]
    fn edge_style_default_applies_and_is_overridden_per_edge() {
        let parsed =
            parse_dot("digraph G { edge [style=dashed]; a -> b; c -> d [style=bold]; e -> f; }");
        let arrows: Vec<ArrowType> = parsed.ir.edges.iter().map(|edge| edge.arrow).collect();
        assert_eq!(
            arrows,
            [
                ArrowType::DottedArrow,
                ArrowType::ThickArrow,
                ArrowType::DottedArrow
            ],
            "the default applies except where the edge names its own style"
        );
    }

    #[test]
    fn rankdir_sets_the_graph_direction() {
        for (value, expected) in [
            ("TB", fm_core::GraphDirection::TB),
            ("BT", fm_core::GraphDirection::BT),
            ("LR", fm_core::GraphDirection::LR),
            ("RL", fm_core::GraphDirection::RL),
        ] {
            let parsed = parse_dot(&format!("digraph G {{ rankdir={value}; a -> b; }}"));
            assert_eq!(parsed.ir.direction, expected, "rankdir={value}");
            assert_eq!(parsed.ir.meta.direction, expected, "rankdir={value} meta");
        }
    }

    #[test]
    fn rankdir_default_is_top_to_bottom_when_absent() {
        // The control: without rankdir the direction must stay at DOT's default, or the assertions
        // above could be satisfied by a parser that always sets a direction.
        let parsed = parse_dot("digraph G { a -> b; }");
        assert_eq!(parsed.ir.direction, fm_core::GraphDirection::TB);
    }

    #[test]
    fn rankdir_accepts_quotes_spacing_and_lowercase() {
        for source in [
            "digraph G { rankdir=lr; a -> b; }",
            "digraph G { rankdir = LR; a -> b; }",
            "digraph G { rankdir=\"LR\"; a -> b; }",
            "digraph G { RANKDIR=LR; a -> b; }",
        ] {
            let parsed = parse_dot(source);
            assert_eq!(parsed.ir.direction, fm_core::GraphDirection::LR, "{source}");
        }
    }

    #[test]
    fn rankdir_in_a_graph_attribute_list_is_honored_too() {
        // `graph [rankdir=LR]` used to be discarded with the whole attribute-list statement.
        let parsed = parse_dot("digraph G { graph [rankdir=LR, bgcolor=white]; a -> b; }");
        assert_eq!(parsed.ir.direction, fm_core::GraphDirection::LR);
    }

    #[test]
    fn graph_default_attribute_statements_do_not_become_nodes() {
        // `graph [...]`, `node [...]` and `edge [...]` set defaults; they are not nodes. If the node
        // parser claims them first, the diagram grows phantom boxes labelled graph/node/edge.
        let parsed = parse_dot(
            "digraph G { graph [bgcolor=white]; node [shape=box]; edge [color=red]; a -> b; }",
        );
        let ids: Vec<&str> = parsed
            .ir
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"], "default statements must not create nodes");
    }

    #[test]
    fn unrecognized_rankdir_warns_and_leaves_the_default() {
        let parsed = parse_dot("digraph G { rankdir=diagonal; a -> b; }");
        assert_eq!(parsed.ir.direction, fm_core::GraphDirection::TB);
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("rankdir=diagonal")),
            "{:?}",
            parsed.warnings
        );
    }

    #[test]
    fn rankdir_does_not_collide_with_the_rank_group_attribute() {
        // `rank=same` and `rankdir=LR` share a prefix; a key match on "rank" would swallow rankdir
        // and turn a direction into a same-rank group.
        let parsed = parse_dot("digraph G { rankdir=LR; { rank=same; a; b; } a -> b; }");
        assert_eq!(parsed.ir.direction, fm_core::GraphDirection::LR);
        assert_eq!(
            parsed.ir.constraints.len(),
            1,
            "{:?}",
            parsed.ir.constraints
        );
    }

    #[test]
    fn edge_minlen_becomes_a_min_length_constraint() {
        let parsed = parse_dot("digraph G { a -> b [minlen=3]; }");

        assert_eq!(
            parsed.ir.constraints.len(),
            1,
            "{:?}",
            parsed.ir.constraints
        );
        match &parsed.ir.constraints[0] {
            fm_core::IrConstraint::MinLength {
                from_id,
                to_id,
                min_len,
                ..
            } => {
                assert_eq!(from_id, "a");
                assert_eq!(to_id, "b");
                assert_eq!(*min_len, 3);
            }
            other => panic!("expected MinLength, got {other:?}"),
        }
        // The edge itself is still an ordinary edge.
        assert_eq!(parsed.ir.edges.len(), 1);
    }

    #[test]
    fn minlen_one_is_the_dot_default_and_constrains_nothing() {
        // Every edge already spans at least one rank, so emitting a constraint for minlen=1 would
        // only inflate the solver's applied count.
        let parsed = parse_dot("digraph G { a -> b [minlen=1]; }");
        assert!(
            parsed.ir.constraints.is_empty(),
            "{:?}",
            parsed.ir.constraints
        );
        assert_eq!(parsed.ir.edges.len(), 1);
    }

    #[test]
    fn minlen_zero_warns_because_min_length_cannot_express_it() {
        // minlen=0 is DOT's "put both endpoints on one rank", which a MINIMUM gap cannot say.
        // Rounding it silently up to 1 would look like support.
        let parsed = parse_dot("digraph G { a -> b [minlen=0]; }");
        assert!(
            parsed.ir.constraints.is_empty(),
            "{:?}",
            parsed.ir.constraints
        );
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("minlen=0") && warning.contains("rank=same")),
            "the warning must point at the construct that works: {:?}",
            parsed.warnings
        );
    }

    #[test]
    fn non_numeric_minlen_warns_and_is_ignored() {
        let parsed = parse_dot("digraph G { a -> b [minlen=wide]; }");
        assert!(parsed.ir.constraints.is_empty());
        assert!(
            parsed
                .warnings
                .iter()
                .any(|warning| warning.contains("minlen=wide")),
            "{:?}",
            parsed.warnings
        );
    }

    #[test]
    fn minlen_applies_to_every_hop_of_a_chain() {
        // graphviz applies a shared attribute list to each edge in the statement.
        let parsed = parse_dot("digraph G { a -> b -> c [minlen=2]; }");
        assert_eq!(parsed.ir.edges.len(), 2);
        assert_eq!(
            parsed.ir.constraints.len(),
            2,
            "{:?}",
            parsed.ir.constraints
        );
    }

    #[test]
    fn minlen_survives_alongside_a_label_and_quoting() {
        for source in [
            "digraph G { a -> b [label=\"x\", minlen=2]; }",
            "digraph G { a -> b [minlen=\"2\"]; }",
            "digraph G { a -> b [MINLEN=2]; }",
        ] {
            let parsed = parse_dot(source);
            assert_eq!(
                parsed.ir.constraints.len(),
                1,
                "{source} produced {:?}",
                parsed.ir.constraints
            );
        }
    }

    #[test]
    fn duplicate_dot_subgraph_keys_merge_into_single_group() {
        let parsed =
            parse_dot("digraph G { subgraph cluster_0 { a; } subgraph cluster_0 { b; } a -> b; }");

        // Should now only have 1 cluster and 1 subgraph entry (merged)
        assert_eq!(parsed.ir.clusters.len(), 1);
        assert_eq!(parsed.ir.graph.subgraphs.len(), 1);
        assert_eq!(parsed.ir.graph.subgraphs[0].key, "cluster_0");
        assert_eq!(parsed.ir.graph.subgraphs[0].members.len(), 2);

        let first_member = parsed.ir.nodes[parsed.ir.graph.subgraphs[0].members[0].0]
            .id
            .as_str();
        let second_member = parsed.ir.nodes[parsed.ir.graph.subgraphs[0].members[1].0]
            .id
            .as_str();
        assert_eq!(first_member, "a");
        assert_eq!(second_member, "b");
    }

    #[test]
    fn parses_html_labels() {
        let parsed = parse_dot("digraph G { a [label=<b>Alpha</b>]; }");
        assert_eq!(parsed.ir.labels.len(), 1);
        assert_eq!(parsed.ir.labels[0].text, "Alpha");
    }

    #[test]
    fn quoted_node_ids_with_brackets_do_not_start_attribute_blocks() {
        let parsed = parse_dot("digraph G { \"node[a]\" -> b; }");
        let ids: Vec<&str> = parsed.ir.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids, vec!["node[a]", "b"]);
        assert_eq!(parsed.ir.edges.len(), 1);
    }

    #[test]
    fn symbol_only_node_ids_preserve_distinct_authored_ids() {
        let parsed = parse_dot("digraph G { \"***\" -> \"$$$\"; }");
        assert_eq!(parsed.ir.nodes.len(), 2);
        let first = parsed.ir.nodes[0].id.as_str();
        let second = parsed.ir.nodes[1].id.as_str();
        assert_eq!(first, "***");
        assert_eq!(second, "$$$");
        assert_ne!(first, second);
        assert_eq!(parsed.ir.edges.len(), 1);
    }

    #[test]
    fn parses_escaped_labels() {
        let parsed = parse_dot("digraph G { a [label=\"Line\\nBreak\"]; }");
        assert_eq!(parsed.ir.labels.len(), 1);
        assert!(parsed.ir.labels[0].text.contains('\n'));
    }

    #[test]
    fn does_not_strip_comment_markers_inside_quoted_labels() {
        let parsed = parse_dot("digraph G { a [label=\"Bob's // car\"]; }");
        assert_eq!(parsed.ir.nodes.len(), 1);
        assert_eq!(parsed.ir.labels.len(), 1);
        assert_eq!(parsed.ir.labels[0].text, "Bob's // car");
    }

    #[test]
    fn parses_multiple_attribute_blocks() {
        let parsed = parse_dot("digraph G { a [color=red] [label=\"Double\"]; }");
        assert_eq!(parsed.ir.nodes.len(), 1);
        assert_eq!(parsed.ir.labels.len(), 1);
        assert_eq!(parsed.ir.labels[0].text, "Double");
    }
}

#[test]
fn parses_semicolon_in_label() {
    let input = r#"digraph G { A -> B [label="foo; bar"]; }"#;
    let result = parse_dot(input);
    let edge = &result.ir.edges[0];
    let label = result.ir.labels[edge.label.unwrap().0].text.clone();
    assert_eq!(label, "foo; bar");
}

#[test]
fn dot_port_syntax_stripped_from_node_ids() {
    let input = "digraph G { A:port1 -> B:port2:n; }";
    let result = parse_dot(input);
    assert_eq!(result.ir.edges.len(), 1, "should parse edge");
    let node_ids: Vec<&str> = result.ir.nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(
        node_ids.contains(&"A"),
        "node A should exist (port stripped)"
    );
    assert!(
        node_ids.contains(&"B"),
        "node B should exist (port stripped)"
    );
}

#[test]
fn dot_edge_group_expands_to_multiple_edges() {
    let input = "digraph G { A -> {B C D}; }";
    let result = parse_dot(input);
    assert_eq!(
        result.ir.edges.len(),
        3,
        "A -> {{B C D}} should expand to 3 edges, got {} edges, {} nodes, warnings: {:?}",
        result.ir.edges.len(),
        result.ir.nodes.len(),
        result.warnings,
    );
    let node_ids: Vec<&str> = result.ir.nodes.iter().map(|n| n.id.as_str()).collect();
    assert!(node_ids.contains(&"A"));
    assert!(node_ids.contains(&"B"));
    assert!(node_ids.contains(&"C"));
    assert!(node_ids.contains(&"D"));
}

#[test]
fn dot_edge_group_with_quoted_nodes() {
    // Quoted nodes with spaces in edge groups
    let input = r#"digraph G { A -> {"node 1" "node 2"}; }"#;
    let result = parse_dot(input);
    let node_ids: Vec<&str> = result.ir.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(
        result.ir.edges.len(),
        2,
        "Expected 2 edges, got {} with nodes {:?}",
        result.ir.edges.len(),
        node_ids
    );
    assert!(
        node_ids.contains(&"A"),
        "Missing source node A, got: {:?}",
        node_ids
    );
    // Spaces are part of the authored identity, not interchangeable with underscores.
    assert!(
        node_ids.contains(&"node 1"),
        "Missing 'node 1', got: {:?}",
        node_ids
    );
    assert!(
        node_ids.contains(&"node 2"),
        "Missing 'node 2', got: {:?}",
        node_ids
    );
}

#[test]
fn dot_edge_group_with_single_quoted_nodes() {
    // Single-quoted nodes in edge groups should also work
    let input = "digraph G { A -> {'node 1' 'node 2'}; }";
    let result = parse_dot(input);
    let node_ids: Vec<&str> = result.ir.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(
        result.ir.edges.len(),
        2,
        "Expected 2 edges, got {} with nodes {:?}",
        result.ir.edges.len(),
        node_ids
    );
    assert!(
        node_ids.contains(&"node 1"),
        "Missing 'node 1', got: {:?}",
        node_ids
    );
    assert!(
        node_ids.contains(&"node 2"),
        "Missing 'node 2', got: {:?}",
        node_ids
    );
}

#[test]
fn dot_compass_points_stripped() {
    let input = "digraph G { A:n -> B:s; }";
    let result = parse_dot(input);
    assert_eq!(result.ir.edges.len(), 1);
    assert!(result.ir.nodes.iter().any(|n| n.id == "A"));
    assert!(result.ir.nodes.iter().any(|n| n.id == "B"));
}

#[test]
fn extract_attribute_with_spaces() {
    let attr = "shape = box";
    assert_eq!(
        extract_dot_attribute_raw(attr, "shape").as_deref(),
        Some("box")
    );
    let attr2 = "shape= box";
    assert_eq!(
        extract_dot_attribute_raw(attr2, "shape").as_deref(),
        Some("box")
    );
}

#[test]
fn dot_node_attribute_single_pass_matches_sequential_reference() {
    for attributes in [
        r#"label="Node", shape=diamond"#,
        r#"SHAPE = "circle", color=red, LABEL = <b>Alpha</b>"#,
        r#"color=red, label="Line\nBreak", style=filled, shape=roundedbox"#,
        r#"label="", xlabel="shape", myshape=star"#,
        r#"shape=unknown, shape=diamond, label="first", label="second""#,
        r#"color=red, label="unterminated"#,
        r#"tooltip="shape=diamond", label="Tooltip only""#,
        r#"shape=hexagon"#,
        "",
    ] {
        assert_eq!(
            parse_dot_node_attributes(attributes, "node"),
            parse_dot_node_attributes_sequential(attributes),
            "attribute list: {attributes:?}"
        );
    }
}

#[test]
fn single_quoted_identifiers_with_semicolons() {
    // Single-quoted identifiers containing semicolons should not be split
    let input = "digraph G { 'foo;bar' -> B; }";
    let result = parse_dot(input);
    // Should have 2 nodes, not more (semicolon inside quotes should not split)
    assert_eq!(
        result.ir.nodes.len(),
        2,
        "expected 2 nodes, got {}: {:?}",
        result.ir.nodes.len(),
        result.ir.nodes.iter().map(|n| &n.id).collect::<Vec<_>>()
    );
    assert_eq!(result.ir.edges.len(), 1, "expected 1 edge");
    assert!(result.ir.nodes.iter().any(|node| node.id == "foo;bar"));
}

#[test]
fn dot_quoted_identifiers_preserve_distinct_topology_and_ports() {
    let source = r#"digraph G {
        "service:read" [label="Read service", shape=diamond];
        "service:read":out:n -> "service:write":in:s;
        "service:write" -> "node 1" -> node_1 -> "node;1" -> "node,1";
        "service:read" -> service;
        " node " -> node -> node_;
    }"#;
    let result = crate::parse(source);
    let ids = result
        .ir
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        ids,
        std::collections::BTreeSet::from([
            "service:read",
            "service:write",
            "node 1",
            "node_1",
            "node;1",
            "node,1",
            "service",
            " node ",
            "node",
            "node_",
        ])
    );
    let endpoints = result
        .ir
        .edges
        .iter()
        .map(|edge| {
            let fm_core::IrEndpoint::Node(from) = edge.from else {
                panic!("DOT source must resolve to its node");
            };
            let fm_core::IrEndpoint::Node(to) = edge.to else {
                panic!("DOT target must resolve to its node");
            };
            (
                result.ir.nodes[from.0].id.as_str(),
                result.ir.nodes[to.0].id.as_str(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        endpoints,
        [
            ("service:read", "service:write"),
            ("service:write", "node 1"),
            ("node 1", "node_1"),
            ("node_1", "node;1"),
            ("node;1", "node,1"),
            ("service:read", "service"),
            (" node ", "node"),
            ("node", "node_"),
        ]
    );
    let read = result
        .ir
        .nodes
        .iter()
        .find(|node| node.id == "service:read")
        .unwrap();
    assert_eq!(read.shape, NodeShape::Diamond);
    assert_eq!(result.ir.labels[read.label.unwrap().0].text, "Read service");
}

#[test]
fn dot_unicode_identifiers_and_quoted_aliases_keep_their_identity() {
    let result = parse_dot(
        r#"digraph G {
        Café -> Cafè -> 中文 -> "中文" -> "Café" -> Caf_;
        "日本語" -> 日本語;
        "é" -> "é";
    }"#,
    );
    let ids = result
        .ir
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["Café", "Cafè", "中文", "Caf_", "日本語", "é", "é"]);
    assert_eq!(result.ir.edges.len(), 7);
}

#[test]
fn dot_quoted_id_escapes_and_concatenation_do_not_become_label_escapes() {
    let result = parse_dot(
        r#"digraph G {
        "say \"hi\" now" -> {"literal\n" "literal\\n" "service:" + "write"};
        "service:write" -> "say \"hi\" now";
    }"#,
    );
    let ids = result
        .ir
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            "say \"hi\" now",
            r"literal\n",
            r"literal\\n",
            "service:write"
        ]
    );
    assert_eq!(result.ir.edges.len(), 4);
}

#[test]
fn malformed_dot_quoted_ids_are_diagnosed_without_creating_partial_nodes() {
    let result = parse_dot(r#"digraph G { A -> "unterminated; }"#);
    assert!(result.ir.edges.is_empty());
    assert!(result.ir.nodes.is_empty());
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| warning.contains("invalid DOT edge target"))
    );
}

#[test]
fn dot_edge_groups_keep_quoted_syntax_opaque_and_accept_statement_separators() {
    let result = parse_dot(
        r#"digraph G {
        "source; -> { literal" -> {"target }"; "target,2", "//not a comment" "/*literal*/"};
        "target }" -> "node" -> "edge" -> "subgraph";
    }"#,
    );
    let ids = result
        .ir
        .nodes
        .iter()
        .map(|node| node.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            "source; -> { literal",
            "target }",
            "target,2",
            "//not a comment",
            "/*literal*/",
            "node",
            "edge",
            "subgraph"
        ]
    );
    assert_eq!(result.ir.edges.len(), 7, "{:?}", result.warnings);
    for edge in &result.ir.edges[..4] {
        assert_eq!(edge.from, fm_core::IrEndpoint::Node(fm_core::IrNodeId(0)));
    }
}

#[test]
fn dot_group_chain_connects_each_adjacent_set_with_shared_attributes() {
    let result = parse_dot(
        r#"digraph {
        subgraph cluster_one {
            { "read:one":p; b; b:port }
                -> { c, d }
                -> target [label="fan out", color=blue, minlen=3];
        }
        target -> outside;
    }"#,
    );
    let ir = &result.ir;
    let edges: Vec<_> = ir
        .edges
        .iter()
        .map(|edge| {
            let fm_core::IrEndpoint::Node(from) = edge.from else {
                panic!("expected node")
            };
            let fm_core::IrEndpoint::Node(to) = edge.to else {
                panic!("expected node")
            };
            (ir.nodes[from.0].id.as_str(), ir.nodes[to.0].id.as_str())
        })
        .collect();
    assert_eq!(
        edges,
        [
            ("read:one", "c"),
            ("read:one", "d"),
            ("b", "c"),
            ("b", "d"),
            ("c", "target"),
            ("d", "target"),
            ("target", "outside"),
        ]
    );
    assert_eq!(ir.graph.subgraphs[0].members.len(), 5);
    assert!(
        ir.edges[..6]
            .iter()
            .all(|edge| ir.labels[edge.label.unwrap().0].text == "fan out")
    );
    assert!(ir.edges[6].label.is_none());
    assert_eq!(ir.style_refs.len(), 6);
    assert_eq!(ir.constraints.len(), 6);
}

#[test]
fn dot_empty_endpoint_set_declares_neighbors_and_breaks_connectivity() {
    let result = parse_dot("graph { {a b} -- {} -- c -- d; }");
    assert_eq!(result.ir.nodes.len(), 4);
    assert_eq!(result.ir.edges.len(), 1);
    assert_eq!(result.ir.edges[0].arrow, fm_core::ArrowType::Line);
}

#[test]
fn dot_set_budget_is_cumulative_and_keeps_the_rest_of_the_graph() {
    let result = parse_dot_with_set_budget(
        "digraph { {a b} -> {c d}; {e f} -> {g h} -> i; x -> {y z}; u -> v; }",
        7,
        None,
    );
    // The first 2 × 2 product consumes four slots. The next product cannot fit
    // in the three remaining slots. Its nodes survive and the chain continues.
    assert_eq!(result.ir.nodes.len(), 14);
    assert_eq!(result.ir.edges.len(), 9);
    let edges: Vec<_> = result
        .ir
        .edges
        .iter()
        .map(|edge| {
            let fm_core::IrEndpoint::Node(from) = edge.from else {
                panic!("expected node")
            };
            let fm_core::IrEndpoint::Node(to) = edge.to else {
                panic!("expected node")
            };
            (
                result.ir.nodes[from.0].id.as_str(),
                result.ir.nodes[to.0].id.as_str(),
            )
        })
        .collect();
    assert_eq!(
        &edges[4..],
        &[("g", "i"), ("h", "i"), ("x", "y"), ("x", "z"), ("u", "v")]
    );
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| warning.contains("budget of 3 implied edges"))
    );
}

#[test]
fn dot_set_handles_blank_continuations_and_padded_concatenated_names() {
    let padding = " ".repeat(4096);
    let result = parse_dot(&format!(
        "digraph {{ {{ \"first\"{padding}+{padding}\" node\" next }}\n\r\n ->\n\n \
         {{ x y }}\n\n [label=\"uses\"]; }}"
    ));
    assert_eq!(result.ir.nodes.len(), 4);
    assert!(result.ir.nodes.iter().any(|node| node.id == "first node"));
    assert_eq!(result.ir.edges.len(), 4);
    assert!(result.ir.edges.iter().all(|edge| edge.label.is_some()));
}

#[test]
fn strict_dot_explicit_override_updates_only_the_matching_group_edge() {
    let result = parse_dot(
        r#"strict graph {
            {a b} -- {c d} [label="initial", minlen=3];
            c -- a [label="updated", minlen=1];
        }"#,
    );
    assert_eq!(result.ir.edges.len(), 4);
    let labels: Vec<_> = result
        .ir
        .edges
        .iter()
        .map(|edge| result.ir.labels[edge.label.unwrap().0].text.as_str())
        .collect();
    assert_eq!(labels, ["updated", "initial", "initial", "initial"]);
    assert_eq!(result.ir.constraints.len(), 3);
}
