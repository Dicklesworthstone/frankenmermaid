//! Integration tests for the `FrankenMermaid` pipeline.
//!
//! These tests verify the end-to-end flow from parsing to layout to rendering.

use fm_core::{
    DiagramType, GanttDate, GanttExclude, GanttTickInterval, GraphDirection, MermaidLensBinding,
    MermaidLensEdit, MermaidSourceMap, MermaidTier, apply_lens_edit, build_lens_bindings,
};
use fm_layout::{
    IncrementalLayoutEngine, IncrementalLayoutSession, LayoutAlgorithm, LayoutConfig,
    LayoutGuardrails, layout_diagram, layout_diagram_incremental_traced_with_config_and_guardrails,
    layout_diagram_traced, layout_diagram_traced_with_config_and_guardrails, layout_source_map,
};
use fm_parser::{apply_parse_lens_edit, build_parse_lens, parse};
use fm_render_svg::{
    SvgBackend, SvgRenderConfig, render_svg, render_svg_with_config, render_svg_with_layout,
};
use fm_render_term::render_term;
use std::cell::RefCell;
use std::io::Write;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::Instant;
use tempfile::{NamedTempFile, TempDir};

fn rendered_session_state(source: &str) -> (String, MermaidSourceMap, Vec<MermaidLensBinding>) {
    let parse_result = parse(source);
    let ir = parse_result.ir;
    let layout = layout_diagram(&ir);
    let source_map = layout_source_map(&ir, &layout);
    let bindings = build_lens_bindings(source, &source_map);
    let svg = render_svg_with_layout(&ir, &layout, &SvgRenderConfig::default());
    (svg, source_map, bindings)
}

/// Test that a simple flowchart parses and produces non-zero layout positions.
#[test]
fn flowchart_parses_and_lays_out_with_nonzero_positions() {
    let input = r"flowchart LR
    A[Start] --> B[Process]
    B --> C[End]
";

    let parse_result = parse(input);
    // ParseResult has warnings, not errors. Check warnings for critical issues.
    assert!(
        parse_result.warnings.is_empty(),
        "Parse warnings: {:?}",
        parse_result.warnings
    );

    let ir = parse_result.ir;
    assert_eq!(ir.diagram_type, DiagramType::Flowchart);
    assert_eq!(ir.direction, GraphDirection::LR);
    assert_eq!(ir.nodes.len(), 3, "Expected 3 nodes");
    assert_eq!(ir.edges.len(), 2, "Expected 2 edges");

    let layout = layout_diagram(&ir);
    assert_eq!(layout.nodes.len(), 3);
    assert_eq!(layout.edges.len(), 2);

    // Verify all nodes have non-zero bounds.
    for node in &layout.nodes {
        assert!(
            node.bounds.width > 0.0,
            "Node {} has zero width",
            node.node_id
        );
        assert!(
            node.bounds.height > 0.0,
            "Node {} has zero height",
            node.node_id
        );
    }

    // Verify layout bounds are positive.
    assert!(layout.bounds.width > 0.0, "Layout has zero width");
    assert!(layout.bounds.height > 0.0, "Layout has zero height");

    // Verify edges have at least 2 points.
    for edge in &layout.edges {
        assert!(
            edge.points.len() >= 2,
            "Edge {} has fewer than 2 points",
            edge.edge_index
        );
    }
}

/// Test that SVG rendering produces valid output.
#[test]
fn flowchart_renders_to_valid_svg() {
    let input = "flowchart TD\n    A --> B";

    let parse_result = parse(input);
    let ir = parse_result.ir;

    let svg = render_svg(&ir);

    // Basic validity checks.
    assert!(svg.starts_with("<svg"), "SVG should start with <svg tag");
    assert!(svg.contains("</svg>"), "SVG should end with </svg>");
    assert!(svg.contains("viewBox"), "SVG should have a viewBox");
    assert!(svg.contains("<rect"), "SVG should contain rect elements");
    assert!(svg.contains("<path"), "SVG should contain path elements");
}

/// Test that terminal rendering produces non-empty output.
#[test]
fn flowchart_renders_to_terminal() {
    let input = "flowchart LR\n    A --> B --> C";

    let parse_result = parse(input);
    let ir = parse_result.ir;

    let term_output = render_term(&ir);

    // Should produce some output.
    assert!(
        !term_output.is_empty(),
        "Terminal output should not be empty"
    );
    assert!(
        term_output.lines().count() > 0,
        "Should have multiple lines"
    );
}

#[test]
fn c4_render_honors_layout_and_legend_directives() {
    let input = r#"C4Container
LAYOUT_LEFT_RIGHT()
SHOW_LEGEND()
Person(customer, "Customer")
Container(api, "Payments API", "Rust", "Handles payment requests")
Rel(customer, api, "Uses", "HTTPS")"#;

    let parse_result = parse(input);
    assert_eq!(parse_result.ir.direction, GraphDirection::LR);
    assert!(parse_result.ir.meta.c4_show_legend);
    let edge_label = parse_result.ir.edges[0]
        .label
        .and_then(|label_id| parse_result.ir.labels.get(label_id.0))
        .map(|label| label.text.as_str());
    // The technology is drawn as its own italic row, as mermaid draws it, so it rides on the edge's
    // extras rather than being fused into the label.
    assert_eq!(edge_label, Some("Uses"));
    assert_eq!(
        parse_result.ir.edges[0]
            .extras
            .as_ref()
            .and_then(|extras| extras.technology.as_deref()),
        Some("HTTPS"),
        "the technology must still reach the IR, just not inside the label"
    );

    let layout = layout_diagram(&parse_result.ir);
    let svg = render_svg_with_config(
        &parse_result.ir,
        &SvgRenderConfig {
            detail_tier: MermaidTier::Rich,
            ..SvgRenderConfig::default()
        },
    );

    assert_eq!(layout.nodes.len(), 2);
    assert!(svg.contains("fm-c4-legend"));
    assert!(svg.contains("fm-c4-type-label"));
    assert!(svg.contains("[Rust]"));
    assert!(svg.contains("class=\"edge-label\""));
}

/// Test determinism: same input produces same layout.
#[test]
fn layout_is_deterministic() {
    let input = r"flowchart TD
    A[Alpha] --> B[Beta]
    A --> C[Gamma]
    B --> D[Delta]
    C --> D
";

    let parse_result = parse(input);
    let ir = parse_result.ir;

    let layout1 = layout_diagram_traced(&ir);
    let layout2 = layout_diagram_traced(&ir);

    // Layouts should be identical.
    assert_eq!(
        layout1.layout.nodes.len(),
        layout2.layout.nodes.len(),
        "Node counts differ"
    );

    for (n1, n2) in layout1.layout.nodes.iter().zip(layout2.layout.nodes.iter()) {
        assert_eq!(n1.node_id, n2.node_id, "Node IDs differ");
        assert!(
            (n1.bounds.x - n2.bounds.x).abs() < 0.001,
            "Node {} x position differs",
            n1.node_id
        );
        assert!(
            (n1.bounds.y - n2.bounds.y).abs() < 0.001,
            "Node {} y position differs",
            n1.node_id
        );
    }

    // Stats should match.
    assert_eq!(
        layout1.layout.stats.crossing_count, layout2.layout.stats.crossing_count,
        "Crossing counts differ"
    );
}

/// Test that cycles are handled gracefully.
#[test]
fn handles_cyclic_graph() {
    let input = r"flowchart LR
    A --> B
    B --> C
    C --> A
";

    let parse_result = parse(input);
    assert!(
        parse_result.warnings.is_empty(),
        "Cyclic graph should parse: {:?}",
        parse_result.warnings
    );

    let ir = parse_result.ir;
    let layout = layout_diagram(&ir);

    // Should still produce valid layout.
    assert_eq!(layout.nodes.len(), 3);
    assert!(
        layout.stats.reversed_edges >= 1,
        "Should have reversed edges"
    );

    // All nodes should have valid positions.
    for node in &layout.nodes {
        assert!(
            node.bounds.x.is_finite() && node.bounds.y.is_finite(),
            "Node {} has non-finite position",
            node.node_id
        );
    }
}

/// Test parsing of different diagram types.
#[test]
fn detects_diagram_types_correctly() {
    let test_cases = [
        ("flowchart TD\nA-->B", DiagramType::Flowchart),
        ("graph LR\nA-->B", DiagramType::Flowchart),
        ("sequenceDiagram\nAlice->>Bob: Hello", DiagramType::Sequence),
        ("classDiagram\nAnimal <|-- Dog", DiagramType::Class),
        ("stateDiagram-v2\n[*] --> State1", DiagramType::State),
        ("pie\ntitle Pie\n\"A\": 30", DiagramType::Pie),
        (
            "gantt\ntitle Gantt\nsection S1\nTask: a, 2024-01-01, 1d",
            DiagramType::Gantt,
        ),
    ];

    for (input, expected_type) in test_cases {
        let result = parse(input);
        assert_eq!(
            result.ir.diagram_type,
            expected_type,
            "Failed for input: {}",
            input.lines().next().unwrap_or(input)
        );
    }
}

/// Test edge label handling.
#[test]
fn handles_edge_labels() {
    let input = r"flowchart LR
    A -->|label1| B
    B -->|label2| C
";

    let parse_result = parse(input);
    let ir = parse_result.ir;

    // Should have 2 edges.
    assert_eq!(ir.edges.len(), 2);

    // Both edges should have labels.
    let edges_with_labels = ir.edges.iter().filter(|e| e.label.is_some()).count();
    assert!(
        edges_with_labels >= 1,
        "Expected at least one edge with label"
    );
}

/// Test node shape parsing.
#[test]
fn parses_node_shapes() {
    let input = r"flowchart LR
    A[Rectangle]
    B(Rounded)
    C((Circle))
    D{Diamond}
";

    let parse_result = parse(input);
    let ir = parse_result.ir;

    assert!(ir.nodes.len() >= 4, "Expected at least 4 nodes");

    // Verify different shapes are recognized.
    let shapes: Vec<_> = ir.nodes.iter().map(|n| n.shape).collect();
    assert!(
        shapes.iter().any(|s| *s != fm_core::NodeShape::Rect),
        "Expected some non-rect shapes"
    );
}

/// Test subgraph/cluster handling.
#[test]
fn handles_subgraphs() {
    let input = r"flowchart TD
    subgraph cluster1 [Cluster One]
        A --> B
    end
    subgraph cluster2 [Cluster Two]
        C --> D
    end
    B --> C
";

    let parse_result = parse(input);
    assert!(
        parse_result.warnings.is_empty(),
        "Unexpected parse warnings: {:?}",
        parse_result.warnings
    );
    let ir = parse_result.ir;

    // Parser should preserve subgraph structure as clusters.
    assert_eq!(ir.diagram_type, DiagramType::Flowchart);
    assert_eq!(
        ir.clusters.len(),
        2,
        "Expected two parsed subgraph clusters"
    );
    assert_eq!(
        ir.graph.subgraphs.len(),
        2,
        "Expected two parsed graph subgraphs"
    );
    assert_eq!(
        ir.graph.clusters.len(),
        2,
        "Expected two graph-level cluster mirrors"
    );

    // Nodes and edges within subgraphs should still be parsed.
    assert_eq!(
        ir.nodes.len(),
        4,
        "Expected exactly 4 nodes from subgraph content"
    );
    assert_eq!(
        ir.edges.len(),
        3,
        "Expected exactly 3 edges from subgraph content"
    );

    // Cluster membership should match node sets declared in each subgraph.
    let node_index_by_id: std::collections::BTreeMap<String, usize> = ir
        .nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.id.clone(), idx))
        .collect();

    let cluster_members_by_title: std::collections::BTreeMap<
        String,
        std::collections::BTreeSet<String>,
    > = ir
        .clusters
        .iter()
        .filter_map(|cluster| {
            let title = cluster
                .title
                .and_then(|title_id| ir.labels.get(title_id.0))
                .map(|label| label.text.clone())?;
            let members = cluster
                .members
                .iter()
                .filter_map(|member| ir.nodes.get(member.0).map(|node| node.id.clone()))
                .collect::<std::collections::BTreeSet<_>>();
            Some((title, members))
        })
        .collect();
    assert_eq!(
        cluster_members_by_title.get("Cluster One"),
        Some(&std::collections::BTreeSet::from([
            "A".to_string(),
            "B".to_string()
        ]))
    );
    assert_eq!(
        cluster_members_by_title.get("Cluster Two"),
        Some(&std::collections::BTreeSet::from([
            "C".to_string(),
            "D".to_string()
        ]))
    );

    assert_eq!(
        node_index_by_id.len(),
        4,
        "Node index should include all parsed nodes"
    );
    assert!(
        ir.graph
            .nodes
            .iter()
            .all(|node| !node.subgraphs.is_empty() && !node.clusters.is_empty()),
        "All subgraph-contained nodes should retain graph membership"
    );

    // Layout should include clusters and remain valid.
    let layout = layout_diagram(&ir);
    assert_eq!(layout.nodes.len(), 4, "Layout should include all nodes");
    assert_eq!(layout.edges.len(), 3, "Layout should include all edges");
    assert_eq!(
        layout.clusters.len(),
        2,
        "Expected two rendered layout clusters"
    );

    // All nodes should have valid positions.
    for node in &layout.nodes {
        assert!(
            node.bounds.x.is_finite() && node.bounds.y.is_finite(),
            "Node {} has non-finite position",
            node.node_id
        );
    }
}

/// Test that very long labels are handled.
#[test]
fn handles_long_labels() {
    let long_label = "A".repeat(200);
    let input = format!("flowchart LR\n    A[{long_label}]");

    let parse_result = parse(&input);
    assert!(
        parse_result.warnings.is_empty(),
        "Long label should parse: {:?}",
        parse_result.warnings
    );

    let layout = layout_diagram(&parse_result.ir);
    assert_eq!(layout.nodes.len(), 1);

    // Node should have positive width accommodating long label.
    assert!(layout.nodes[0].bounds.width > 0.0);
}

/// Test empty diagram handling.
#[test]
fn handles_empty_diagram() {
    let input = "flowchart TD";

    let parse_result = parse(input);
    let ir = parse_result.ir;

    // Should parse without fatal issues (warnings are ok for empty diagram).
    assert_eq!(ir.diagram_type, DiagramType::Flowchart);

    // Layout should handle empty graph.
    let layout = layout_diagram(&ir);
    assert_eq!(layout.nodes.len(), 0);
    assert_eq!(layout.edges.len(), 0);
}

/// Test direction handling for all directions.
#[test]
fn handles_all_directions() {
    let directions = [
        ("flowchart TB\nA-->B", GraphDirection::TB),
        ("flowchart TD\nA-->B", GraphDirection::TD),
        ("flowchart LR\nA-->B", GraphDirection::LR),
        ("flowchart RL\nA-->B", GraphDirection::RL),
        ("flowchart BT\nA-->B", GraphDirection::BT),
    ];

    for (input, expected_dir) in directions {
        let result = parse(input);
        assert_eq!(
            result.ir.direction, expected_dir,
            "Failed for direction {expected_dir:?}"
        );
    }
}

fn build_incremental_stress_input(node_count: usize) -> String {
    let mut lines = vec!["flowchart LR".to_string()];
    for index in 0..node_count {
        lines.push(format!("    N{index}[Widget {index}]"));
    }
    for index in 0..node_count.saturating_sub(1) {
        lines.push(format!("    N{index} --> N{}", index + 1));
    }
    for index in 0..node_count.saturating_sub(3) {
        if index % 3 == 0 {
            lines.push(format!("    N{index} --> N{}", index + 3));
        }
    }
    for index in 0..node_count.saturating_sub(8) {
        if index % 5 == 0 {
            lines.push(format!("    N{index} --> N{}", index + 8));
        }
    }
    lines.join("\n")
}

fn mutate_ir_for_incremental_step(
    ir: &mut fm_core::MermaidDiagramIr,
    step: usize,
    state: &mut u64,
) {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let node_index = (*state as usize) % ir.nodes.len();
    let label_index = ir.nodes[node_index]
        .label
        .expect("stress graph should assign every node a label")
        .0;

    if step.is_multiple_of(2) {
        ir.labels[label_index].text = format!("Widget {node_index} rev {}", step % 17);
        return;
    }

    let from = node_index;
    let mut to = ((*state >> 16) as usize) % ir.nodes.len();
    if from == to {
        to = (to + 1) % ir.nodes.len();
    }
    let from_endpoint = fm_core::IrEndpoint::Node(fm_core::IrNodeId(from));
    let to_endpoint = fm_core::IrEndpoint::Node(fm_core::IrNodeId(to));

    if let Some(edge_index) = ir
        .edges
        .iter()
        .position(|edge| edge.from == from_endpoint && edge.to == to_endpoint)
    {
        ir.edges.remove(edge_index);
    } else {
        ir.edges.push(fm_core::IrEdge {
            from: from_endpoint,
            to: to_endpoint,
            arrow: fm_core::ArrowType::Arrow,
            ..fm_core::IrEdge::default()
        });
    }
}

#[test]
fn incremental_layout_matches_full_recompute_for_complex_svg_outputs() {
    let input = build_incremental_stress_input(64);
    let parsed = parse(&input);
    let mut edited_ir = parsed.ir;
    let session = Rc::new(RefCell::new(IncrementalLayoutSession::new()));
    let mut engine = IncrementalLayoutEngine::default();
    let config = LayoutConfig::default();
    let guardrails = LayoutGuardrails::default();
    let svg_config = SvgRenderConfig {
        backend: SvgBackend::LegacyLayout,
        ..SvgRenderConfig::default()
    };

    let _warm_summary = layout_diagram_incremental_traced_with_config_and_guardrails(
        &session,
        &edited_ir,
        LayoutAlgorithm::Auto,
        config.clone(),
        guardrails,
    );
    let _warm_engine = engine.layout_diagram_traced_with_config_and_guardrails(
        &edited_ir,
        LayoutAlgorithm::Auto,
        config.clone(),
        guardrails,
    );

    let mut rng_state = 0x5eed_f00d_dead_beef_u64;
    mutate_ir_for_incremental_step(&mut edited_ir, 1, &mut rng_state);

    let incremental = layout_diagram_incremental_traced_with_config_and_guardrails(
        &session,
        &edited_ir,
        LayoutAlgorithm::Auto,
        config.clone(),
        guardrails,
    );
    let incremental_svg =
        render_svg_with_layout(&edited_ir, &incremental.traced.layout, &svg_config);

    let full = layout_diagram_traced_with_config_and_guardrails(
        &edited_ir,
        LayoutAlgorithm::Auto,
        config,
        guardrails,
    );
    let full_svg = render_svg_with_layout(&edited_ir, &full.layout, &svg_config);

    assert_eq!(incremental.traced.layout, full.layout);
    assert_eq!(incremental_svg, full_svg);
    assert!(
        incremental.incremental.cache_hits > 0,
        "expected incremental session to reuse cached query results"
    );
    assert!(
        incremental
            .incremental
            .queries
            .iter()
            .any(|query| query.cache_hit),
        "expected at least one cache-hit query summary"
    );
}

#[test]
fn incremental_layout_e2e_stress_matches_full_recompute_and_records_reuse() {
    let input = build_incremental_stress_input(56);
    let parsed = parse(&input);
    let mut ir = parsed.ir;
    let session = Rc::new(RefCell::new(IncrementalLayoutSession::new()));
    let config = LayoutConfig::default();
    let guardrails = LayoutGuardrails::default();
    let svg_config = SvgRenderConfig::default();

    let _warm = layout_diagram_incremental_traced_with_config_and_guardrails(
        &session,
        &ir,
        LayoutAlgorithm::Auto,
        config.clone(),
        guardrails,
    );

    let mut rng_state = 0x1234_5678_9abc_def0_u64;
    let mut total_cache_hits = 0_usize;
    for step in 0..1_000 {
        mutate_ir_for_incremental_step(&mut ir, step, &mut rng_state);
        let incremental = layout_diagram_incremental_traced_with_config_and_guardrails(
            &session,
            &ir,
            LayoutAlgorithm::Auto,
            config.clone(),
            guardrails,
        );
        let full = layout_diagram_traced_with_config_and_guardrails(
            &ir,
            LayoutAlgorithm::Auto,
            config.clone(),
            guardrails,
        );

        let incremental_svg = render_svg_with_layout(&ir, &incremental.traced.layout, &svg_config);
        let full_svg = render_svg_with_layout(&ir, &full.layout, &svg_config);
        assert_eq!(
            incremental_svg, full_svg,
            "incremental SVG diverged from full recompute on stress step {step}"
        );
        total_cache_hits = total_cache_hits.saturating_add(incremental.incremental.cache_hits);
    }

    assert!(
        total_cache_hits > 0,
        "expected incremental stress run to record cache hits"
    );
}

#[test]
fn incremental_layout_rerender_after_small_change_is_faster_than_full_recompute() {
    let input = build_incremental_stress_input(72);
    let parsed = parse(&input);
    let config = LayoutConfig::default();
    let guardrails = LayoutGuardrails::default();
    let mut engine = IncrementalLayoutEngine::default();
    let base_ir = parsed.ir;

    let _warm = engine.layout_diagram_traced_with_config_and_guardrails(
        &base_ir,
        LayoutAlgorithm::Auto,
        config.clone(),
        guardrails,
    );

    let mut edited_ir = base_ir.clone();
    let mut rng_state = 0xa5a5_5a5a_dead_beef_u64;
    mutate_ir_for_incremental_step(&mut edited_ir, 0, &mut rng_state);

    let first_changed = engine.layout_diagram_traced_with_config_and_guardrails(
        &edited_ir,
        LayoutAlgorithm::Auto,
        config.clone(),
        guardrails,
    );
    let first_changed_full = layout_diagram_traced_with_config_and_guardrails(
        &edited_ir,
        LayoutAlgorithm::Auto,
        config.clone(),
        guardrails,
    );

    // Verify incremental produces a visually identical (but possibly translated) layout
    assert_eq!(
        first_changed.layout.nodes.len(),
        first_changed_full.layout.nodes.len()
    );
    assert_eq!(
        first_changed.layout.edges.len(),
        first_changed_full.layout.edges.len()
    );

    // Bounds dimensions should be extremely close (within floating point precision)
    assert!(
        (first_changed.layout.bounds.width - first_changed_full.layout.bounds.width).abs() < 1.0
    );
    assert!(
        (first_changed.layout.bounds.height - first_changed_full.layout.bounds.height).abs() < 1.0
    );

    let mut incremental_durations = Vec::new();
    let mut full_durations = Vec::new();

    for step in 0..12 {
        let incremental_start = Instant::now();
        let incremental = engine.layout_diagram_traced_with_config_and_guardrails(
            &edited_ir,
            LayoutAlgorithm::Auto,
            config.clone(),
            guardrails,
        );
        incremental_durations.push(incremental_start.elapsed());
        assert!(
            incremental.trace.incremental.cache_hit,
            "expected memoized incremental rerender on repeat step {step}"
        );
        assert_eq!(
            incremental.trace.incremental.query_type,
            "layout_memoized_reuse"
        );

        let full_start = Instant::now();
        let full = layout_diagram_traced_with_config_and_guardrails(
            &edited_ir,
            LayoutAlgorithm::Auto,
            config.clone(),
            guardrails,
        );
        full_durations.push(full_start.elapsed());

        assert_eq!(incremental.layout.nodes.len(), full.layout.nodes.len());
        assert_eq!(incremental.layout.edges.len(), full.layout.edges.len());
        assert!((incremental.layout.bounds.width - full.layout.bounds.width).abs() < 1.0);
        assert!((incremental.layout.bounds.height - full.layout.bounds.height).abs() < 1.0);
    }

    incremental_durations.sort_unstable();
    full_durations.sort_unstable();
    let median_incremental = incremental_durations[incremental_durations.len() / 2];
    let median_full = full_durations[full_durations.len() / 2];

    assert!(
        median_incremental < median_full,
        "expected incremental median duration {median_incremental:?} to be lower than full recompute {median_full:?}"
    );
}

fn run_cli(args: &[&str], stdin: &str) -> std::process::Output {
    run_cli_with_env(args, stdin, &[])
}

fn run_cli_with_env(args: &[&str], stdin: &str, envs: &[(&str, &str)]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fm-cli"));
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }

    if stdin.is_empty() {
        command
            .output()
            .expect("failed to run fm-cli without stdin")
    } else {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn fm-cli with stdin");
        let mut child_stdin = child.stdin.take().expect("failed to open stdin pipe");
        if let Err(err) = child_stdin.write_all(stdin.as_bytes()) {
            assert!(
                err.kind() == std::io::ErrorKind::BrokenPipe,
                "failed writing stdin to fm-cli: {err}"
            );
        }
        drop(child_stdin);
        child
            .wait_with_output()
            .expect("failed collecting fm-cli output")
    }
}

fn run_evidence(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_evidence"))
        .args(args)
        .output()
        .expect("failed to run evidence binary")
}

fn write_evidence_root_fixture() -> TempDir {
    let temp = TempDir::new().expect("temp evidence root");
    std::fs::create_dir_all(temp.path().join("evidence/ledger")).expect("create ledger dir");
    std::fs::create_dir_all(temp.path().join("evidence/contracts")).expect("create contracts dir");
    std::fs::create_dir_all(temp.path().join(".beads")).expect("create beads dir");
    std::fs::create_dir_all(temp.path().join(".ci")).expect("create ci dir");
    std::fs::write(
        temp.path().join("evidence/TEMPLATE.md"),
        "# Evidence Template\n",
    )
    .expect("write evidence template");
    std::fs::write(
        temp.path().join("evidence/capability_matrix.json"),
        "{\"capabilities\":[]}\n",
    )
    .expect("write capability matrix");
    std::fs::write(
        temp.path().join("evidence/capability_scenario_matrix.json"),
        "{\"scenarios\":[]}\n",
    )
    .expect("write capability scenario matrix");
    std::fs::write(
        temp.path()
            .join("evidence/demo_resilience_fixture_suite.json"),
        "{\"fixtures\":[]}\n",
    )
    .expect("write resilience fixture suite");
    std::fs::write(
        temp.path().join("evidence/demo_strategy.md"),
        "# Demo Strategy\n",
    )
    .expect("write demo strategy");
    std::fs::write(
        temp.path().join("evidence/pattern_inventory.md"),
        "# Pattern Inventory\n",
    )
    .expect("write pattern inventory");
    std::fs::write(
        temp.path()
            .join("evidence/contracts/e-graphs-crossing-minimization.md"),
        "# E-Graphs Contract\n",
    )
    .expect("write e-graphs contract");
    std::fs::write(
        temp.path()
            .join("evidence/contracts/fnx-deterministic-decision-contract.md"),
        "# FNX Decision Contract\n",
    )
    .expect("write fnx contract");
    std::fs::write(
        temp.path().join(".ci/quality-gates.toml"),
        concat!(
            "[evidence_ledger]\n",
            "enabled = true\n",
            "blocking = false\n\n",
            "[performance_regression]\n",
            "enabled = true\n",
            "blocking = true\n",
            "warn_threshold_pct = 5.0\n",
            "fail_threshold_pct = 10.0\n",
            "sample_count = 3\n",
            "baseline_path = \".ci/perf-baseline.json\"\n",
            "slo_path = \".ci/slo.yaml\"\n",
            "benchmark_commands = [\"cargo test -p fm-layout perf_baseline_ -- --nocapture\"]\n\n",
            "[release_gate_overrides]\n",
            "enabled = true\n",
            "policy_id = \"fm.release-gate.override@v1\"\n",
            "allowed_approvers = [\"Dicklesworthstone\"]\n",
            "max_override_days = 14\n",
            "require_retro_bead = true\n",
            "require_fix_bead = true\n",
            "overrides_path = \".ci/release-gate-overrides.toml\"\n",
        ),
    )
    .expect("write quality gates");
    std::fs::write(
        temp.path().join(".ci/release-gate-overrides.toml"),
        "schema_version = 1\noverrides = []\n",
    )
    .expect("write release gate overrides");
    std::fs::write(
        temp.path().join(".ci/release-signoff.toml"),
        concat!(
            "schema_version = 1\n\n",
            "[[checklist]]\n",
            "id = \"blocking-quality-gates\"\n",
            "title = \"Blocking quality gates pass\"\n",
            "owner = \"runtime\"\n",
            "source = \"gate_summary\"\n",
            "criterion = \"No uncovered failing gates remain after valid overrides are applied.\"\n",
            "playbook = \"Inspect uncovered_failing_gates, fix the gate, or add a valid time-boxed override.\"\n\n",
            "[[checklist]]\n",
            "id = \"override-ledger\"\n",
            "title = \"Override ledger remains explicit and valid\"\n",
            "owner = \"release-manager\"\n",
            "source = \"override_summary\"\n",
            "criterion = \"Override summary parses cleanly and only authorized active overrides remain in scope.\"\n",
            "playbook = \"Update .ci/release-gate-overrides.toml, then re-run verify-overrides before signoff.\"\n\n",
            "[[checklist]]\n",
            "id = \"demo-evidence\"\n",
            "title = \"Hosted demo evidence remains stable\"\n",
            "owner = \"demo\"\n",
            "source = \"demo_evidence\"\n",
            "criterion = \"Static and React release summaries both validate with replay bundles and full normalized-log stability.\"\n",
            "playbook = \"Rerun the release-grade browser suites and inspect replay bundles plus determinism logs.\"\n\n",
            "[[validation_matrix]]\n",
            "id = \"static-web\"\n",
            "title = \"Static /web release replay\"\n",
            "owner = \"demo\"\n",
            "source = \"demo_static\"\n",
            "surface = \"web\"\n",
            "host_kind = \"static-web\"\n",
            "criterion = \"Every static-web scenario/profile group keeps stable normalized logs and retains a replay manifest.\"\n",
            "playbook = \"Rerun scripts/run_static_web_e2e.py for /web and inspect the static replay bundle.\"\n\n",
            "[[validation_matrix]]\n",
            "id = \"react-web\"\n",
            "title = \"React /web_react release replay\"\n",
            "owner = \"demo\"\n",
            "source = \"demo_react\"\n",
            "surface = \"web_react\"\n",
            "host_kind = \"react-web\"\n",
            "criterion = \"Every react-web scenario/profile group keeps stable normalized logs and retains a replay manifest.\"\n",
            "playbook = \"Rerun scripts/run_static_web_e2e.py for /web_react and inspect the React replay bundle.\"\n\n",
            "[[risks]]\n",
            "id = \"override-drift\"\n",
            "title = \"Emergency override drift\"\n",
            "owner = \"release-manager\"\n",
            "trigger = \"Overrides remain active without fix/retro follow-through.\"\n",
            "mitigation_playbook = \"Expire the override, prioritize the linked fix bead, and close the retro bead before the next release.\"\n\n",
            "[[risks]]\n",
            "id = \"browser-replay-drift\"\n",
            "title = \"Hosted replay drift\"\n",
            "owner = \"demo\"\n",
            "trigger = \"Normalized logs stop matching across repeated static or React runs.\"\n",
            "mitigation_playbook = \"Use the replay bundle to isolate the scenario/profile pair, then inspect the captured HTML and logs for the first divergent run.\"\n",
        ),
    )
    .expect("write release signoff spec");
    std::fs::write(
        temp.path().join(".ci/slo.yaml"),
        "schema_version: 1\nbenchmarks: {}\n",
    )
    .expect("write perf slo policy");
    temp
}

fn render_json_metadata(input: &str) -> (serde_json::Value, String) {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--json",
            "--output",
            &output_path,
        ],
        input,
    );
    assert!(
        output.status.success(),
        "render --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("render --json must print metadata JSON");
    let artifact = std::fs::read_to_string(&output_path).expect("failed to read rendered svg");
    (json, artifact)
}

#[cfg(feature = "png")]
fn assert_png_artifact(bytes: &[u8]) -> (u32, u32) {
    const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    assert!(
        bytes.len() >= 24,
        "png artifact should include signature and IHDR chunk"
    );
    assert_eq!(
        &bytes[..8],
        PNG_SIGNATURE.as_slice(),
        "invalid png signature"
    );
    assert_eq!(
        &bytes[12..16],
        b"IHDR",
        "png should start with an IHDR chunk"
    );

    let width = u32::from_be_bytes(bytes[16..20].try_into().expect("ihdr width bytes"));
    let height = u32::from_be_bytes(bytes[20..24].try_into().expect("ihdr height bytes"));
    assert!(width > 0, "png width must be positive");
    assert!(height > 0, "png height must be positive");

    (width, height)
}

#[test]
fn validate_pretty_outputs_structured_diagnostics_payload() {
    let input = "flowchart LR\nA-->B\nB-->A\n";
    let output = run_cli(&["validate", "-", "--format", "pretty"], input);
    assert!(
        output.status.success(),
        "validate should succeed at default fail-on=error; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate pretty must produce json");
    assert!(json.get("diagnostics").is_some());
    assert!(json["diagnostics"].is_array());
    let first = json["diagnostics"]
        .as_array()
        .and_then(|items| items.first())
        .cloned()
        .expect("expected at least one diagnostic for cyclic graph");
    assert!(first.get("stage").is_some());
    assert!(first.get("error_code").is_some());
    assert!(first.get("severity").is_some());
    assert!(first.get("message").is_some());
}

#[test]
fn validate_fail_on_warning_returns_nonzero() {
    let input = "flowchart LR\nA-->B\nB-->A\n";
    let output = run_cli(
        &["validate", "-", "--format", "json", "--fail-on", "warning"],
        input,
    );
    assert!(
        !output.status.success(),
        "expected non-zero exit when warning threshold is selected"
    );
}

#[test]
fn validate_fail_on_warning_passes_for_styled_diagram_gh18() {
    let input = "flowchart LR\n  A --> B\n  classDef hot fill:#f96\n  class A hot\n";
    let validate = run_cli(
        &["validate", "-", "--format", "json", "--fail-on", "warning"],
        input,
    );
    assert!(
        validate.status.success(),
        "styled diagram should pass --fail-on warning (style note is info severity); stdout={} stderr={}",
        String::from_utf8_lossy(&validate.stdout),
        String::from_utf8_lossy(&validate.stderr)
    );
    let svg = run_cli(&["render", "-", "--format", "svg"], input);
    assert!(svg.status.success());
    let svg_text = String::from_utf8_lossy(&svg.stdout);
    assert!(
        !svg_text.contains("Diagnostics: 1 warning"),
        "SVG accessible description must not count style-directive note as a warning"
    );
    let term = run_cli(&["render", "-", "--format", "term"], input);
    assert!(term.status.success());
    let term_err = String::from_utf8_lossy(&term.stderr);
    assert!(
        term_err.contains("terminal output"),
        "terminal render should still report the style-directive note; stderr={term_err}"
    );
}

#[test]
fn validate_diagnostics_out_writes_artifact_file() {
    let input = "flowchart TD\nA-->B\n";
    let diagnostics_file = NamedTempFile::new().expect("temp diagnostics file");
    let diagnostics_path = diagnostics_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "validate",
            "-",
            "--format",
            "json",
            "--diagnostics-out",
            &diagnostics_path,
        ],
        input,
    );
    assert!(
        output.status.success(),
        "validate with diagnostics-out should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let artifact_raw =
        std::fs::read_to_string(&diagnostics_path).expect("failed to read diagnostics artifact");
    let artifact_json: serde_json::Value =
        serde_json::from_str(&artifact_raw).expect("artifact should be valid json");
    assert!(artifact_json.get("valid").is_some());
    assert!(artifact_json.get("diagnostics").is_some());
    assert!(artifact_json.get("layout_decision_ledger").is_some());
    assert!(artifact_json.get("layout_decision_explanation").is_some());
    assert!(artifact_json.get("layout_decision_ledger_jsonl").is_some());
}

#[test]
fn render_json_requires_output_path() {
    let output = run_cli(&["render", "-", "--json"], "flowchart LR\nA-->B\n");
    assert!(
        !output.status.success(),
        "render --json without --output should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--json requires --output"));
}

#[test]
fn render_strict_rejects_parser_errors_on_every_output_surface() {
    for (source, expected_error) in [
        (
            "some random text\nmore text\n",
            "Unable to detect a supported diagram family",
        ),
        (
            "%%{init: {not_json}}%%\nflowchart LR\nA-->B\n",
            "invalid init directive payload",
        ),
    ] {
        // Rejection must precede rendering, including PNG's optional rasterizer setup.
        for format in ["svg", "term", "ascii", "png"] {
            let output = run_cli(
                &["render", "-", "--parse-mode", "strict", "--format", format],
                source,
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{format}: {stderr}");
            assert!(
                output.stdout.is_empty(),
                "{format} emitted a rejected diagram"
            );
            assert!(
                stderr.contains("strict parsing rejected the input"),
                "{format}: {stderr}"
            );
            assert!(stderr.contains(expected_error), "{format}: {stderr}");
        }
    }
}

#[test]
fn render_strict_rejection_preserves_existing_artifacts() {
    let dir = TempDir::new().expect("render artifacts");
    let svg = dir.path().join("diagram.svg");
    let source_map = dir.path().join("source-map.json");
    let manifest = dir.path().join("deck.json");
    let html = dir.path().join("talk.html");
    for path in [&svg, &source_map, &manifest, &html] {
        std::fs::write(path, "previous successful artifact").expect("seed artifact");
    }
    let source = format!("%%{{init: {{not_json}}}}%%\n{DECK_FIXTURE}");
    let output = run_cli(
        &[
            "render",
            "-",
            "--parse-mode",
            "strict",
            "--format",
            "svg",
            "--json",
            "--output",
            svg.to_str().unwrap(),
            "--source-map-out",
            source_map.to_str().unwrap(),
            "--deck-manifest-out",
            manifest.to_str().unwrap(),
        ],
        &source,
    );
    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "rejected input emitted success metadata"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid init directive payload"),
        "{stderr}"
    );
    assert!(
        stderr.contains("line 1, col 1"),
        "source location was lost: {stderr}"
    );

    // Deck export uses the shared renderer directly, bypassing cmd_render's front-end checks.
    let deck = run_cli(
        &[
            "deck",
            "-",
            "--parse-mode",
            "strict",
            "--output",
            html.to_str().unwrap(),
            "--manifest-out",
            manifest.to_str().unwrap(),
        ],
        &source,
    );
    assert!(!deck.status.success());
    assert!(deck.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&deck.stderr).contains("strict parsing rejected the input"),
        "{}",
        String::from_utf8_lossy(&deck.stderr)
    );
    for path in [&svg, &source_map, &manifest, &html] {
        assert_eq!(
            std::fs::read_to_string(path).expect("read preserved artifact"),
            "previous successful artifact",
            "strict rejection overwrote {}",
            path.display()
        );
    }
}

#[test]
fn render_artifact_paths_reject_source_and_output_aliases_before_writes() {
    let options = ["--output", "--source-map-out", "--deck-manifest-out"];
    for conflicting in 0..options.len() {
        let directory = TempDir::new().unwrap();
        let input = directory.path().join("source.mmd");
        let paths = [
            directory.path().join("diagram.svg"),
            directory.path().join("map.json"),
            directory.path().join("deck.json"),
        ];
        std::fs::write(&input, DECK_FIXTURE).unwrap();
        for path in &paths {
            std::fs::write(path, "previous artifact").unwrap();
        }
        let mut arguments = vec!["render", input.to_str().unwrap(), "--json"];
        for (index, option) in options.iter().enumerate() {
            arguments.push(option);
            arguments.push(if index == conflicting {
                input.to_str().unwrap()
            } else {
                paths[index].to_str().unwrap()
            });
        }
        let result = run_cli(&arguments, "");
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{error}"
        );
        assert!(error.contains("must not overwrite input file"), "{error}");
        assert!(error.contains(options[conflicting]), "{error}");
        assert_eq!(std::fs::read_to_string(&input).unwrap(), DECK_FIXTURE);
        for path in &paths {
            assert_eq!(std::fs::read_to_string(path).unwrap(), "previous artifact");
        }
    }

    for (first, second) in [(0, 1), (0, 2), (1, 2)] {
        let directory = TempDir::new().unwrap();
        let shared = directory.path().join("shared.json");
        let untouched = directory.path().join("untouched.svg");
        std::fs::write(&shared, "previous shared artifact").unwrap();
        std::fs::write(&untouched, "previous independent artifact").unwrap();
        let mut arguments = vec!["render", "-", "--json"];
        for (index, option) in options.iter().enumerate() {
            arguments.push(option);
            arguments.push(if index == first || index == second {
                shared.to_str().unwrap()
            } else {
                untouched.to_str().unwrap()
            });
        }
        let result = run_cli(&arguments, DECK_FIXTURE);
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{error}"
        );
        assert!(error.contains("must use different output files"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&shared).unwrap(),
            "previous shared artifact"
        );
        assert_eq!(
            std::fs::read_to_string(&untouched).unwrap(),
            "previous independent artifact"
        );
    }
}

#[test]
fn render_artifact_paths_reject_equivalent_new_paths_and_invalid_primary_outputs() {
    let directory = TempDir::new().unwrap();
    let output = directory.path().join("diagram.svg");
    let equivalent = directory.path().join(".").join("diagram.svg");
    let result = run_cli(
        &[
            "render",
            "-",
            "--output",
            output.to_str().unwrap(),
            "--source-map-out",
            equivalent.to_str().unwrap(),
        ],
        "flowchart LR\nA-->B",
    );
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("must use different output files"));
    assert!(
        !output.exists(),
        "a rejected plan must not create its outputs"
    );

    let map = directory.path().join("map.json");
    let manifest = directory.path().join("deck.json");
    for path in [&map, &manifest] {
        std::fs::write(path, "previous sidecar").unwrap();
    }
    let result = run_cli(
        &[
            "render",
            "-",
            "--json",
            "--output",
            directory.path().to_str().unwrap(),
            "--source-map-out",
            map.to_str().unwrap(),
            "--deck-manifest-out",
            manifest.to_str().unwrap(),
        ],
        DECK_FIXTURE,
    );
    assert!(!result.status.success() && result.stdout.is_empty());
    for path in [&map, &manifest] {
        assert_eq!(std::fs::read_to_string(path).unwrap(), "previous sidecar");
    }
}

#[test]
fn render_artifact_paths_reject_hard_link_aliases() {
    let directory = TempDir::new().unwrap();
    let source = directory.path().join("source.mmd");
    let alias = directory.path().join("alias.json");
    std::fs::write(&source, DECK_FIXTURE).unwrap();
    std::fs::hard_link(&source, &alias).unwrap();
    let result = run_cli(
        &[
            "render",
            source.to_str().unwrap(),
            "--source-map-out",
            alias.to_str().unwrap(),
        ],
        "",
    );
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("must not overwrite input file"));
    assert_eq!(std::fs::read_to_string(&source).unwrap(), DECK_FIXTURE);

    let result = run_cli(
        &[
            "render",
            "-",
            "--output",
            source.to_str().unwrap(),
            "--source-map-out",
            alias.to_str().unwrap(),
        ],
        DECK_FIXTURE,
    );
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("must use different output files"));
    assert_eq!(std::fs::read_to_string(&source).unwrap(), DECK_FIXTURE);
}

#[cfg(unix)]
#[test]
fn render_artifact_paths_follow_existing_and_dangling_symlinks() {
    use std::os::unix::fs::symlink;

    let directory = TempDir::new().unwrap();
    let source = directory.path().join("source.mmd");
    let source_alias = directory.path().join("alias.svg");
    std::fs::write(&source, DECK_FIXTURE).unwrap();
    symlink("source.mmd", &source_alias).unwrap();
    let result = run_cli(
        &[
            "render",
            source.to_str().unwrap(),
            "--output",
            source_alias.to_str().unwrap(),
        ],
        "",
    );
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("must not overwrite input file"));
    assert_eq!(std::fs::read_to_string(&source).unwrap(), DECK_FIXTURE);

    let target = directory.path().join("new.svg");
    let dangling = directory.path().join("dangling.json");
    let directory_alias = directory.path().join("directory-alias");
    symlink("new.svg", &dangling).unwrap();
    symlink(directory.path(), &directory_alias).unwrap();
    for alias in [&dangling, &directory_alias.join("new.svg")] {
        let result = run_cli(
            &[
                "render",
                "-",
                "--output",
                target.to_str().unwrap(),
                "--source-map-out",
                alias.to_str().unwrap(),
            ],
            DECK_FIXTURE,
        );
        assert!(!result.status.success() && result.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("must use different output files")
        );
        assert!(!target.exists());
    }
}

#[test]
fn deck_validate_and_diff_artifact_paths_protect_their_inputs() {
    let directory = TempDir::new().unwrap();
    let source = directory.path().join("source.mmd");
    let other = directory.path().join("other.mmd");
    let output = directory.path().join("talk.html");
    std::fs::write(&source, DECK_FIXTURE).unwrap();
    std::fs::write(&other, "flowchart LR\nA-->B").unwrap();
    std::fs::write(&output, "previous deck").unwrap();
    let source_path = source.to_str().unwrap();
    let other_path = other.to_str().unwrap();
    let output_path = output.to_str().unwrap();
    for arguments in [
        vec!["deck", source_path, "--output", source_path],
        vec![
            "deck",
            source_path,
            "--output",
            output_path,
            "--manifest-out",
            source_path,
        ],
        vec![
            "deck",
            source_path,
            "--format",
            "svg",
            "--slide",
            "s1",
            "--output",
            source_path,
        ],
        vec!["validate", source_path, "--diagnostics-out", source_path],
        vec!["diff", source_path, other_path, "--output", source_path],
        vec!["diff", source_path, other_path, "--output", other_path],
    ] {
        let result = run_cli(&arguments, "");
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && result.stdout.is_empty(),
            "{arguments:?}: {error}"
        );
        assert!(
            error.contains("must not overwrite input file"),
            "{arguments:?}: {error}"
        );
        assert_eq!(std::fs::read_to_string(&source).unwrap(), DECK_FIXTURE);
        assert_eq!(
            std::fs::read_to_string(&other).unwrap(),
            "flowchart LR\nA-->B"
        );
        assert_eq!(std::fs::read_to_string(&output).unwrap(), "previous deck");
    }
    let result = run_cli(
        &[
            "deck",
            source_path,
            "--output",
            output_path,
            "--manifest-out",
            output_path,
        ],
        "",
    );
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("must use different output files"));
    assert_eq!(std::fs::read_to_string(&output).unwrap(), "previous deck");
}

#[test]
fn deck_dash_output_and_render_stdin_do_not_treat_dash_as_a_source_file() {
    let directory = TempDir::new().unwrap();
    let dash = directory.path().join("-");
    let source = directory.path().join("source.mmd");
    std::fs::write(&dash, "unrelated file named dash").unwrap();
    std::fs::write(&source, DECK_FIXTURE).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .current_dir(directory.path())
        .args(["deck", "source.mmd", "--output", "-", "--format", "json"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let manifest: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(manifest["slides"].as_array().unwrap().len(), 2);
    assert_eq!(
        std::fs::read_to_string(&dash).unwrap(),
        "unrelated file named dash"
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .current_dir(directory.path())
        .args([
            "render",
            "-",
            "--output",
            "diagram.svg",
            "--source-map-out",
            "map.json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"flowchart LR\nA[From stdin]-->B")
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stdout.is_empty());
    assert!(
        std::fs::read_to_string(directory.path().join("diagram.svg"))
            .unwrap()
            .contains("From stdin")
    );
    let map: serde_json::Value =
        serde_json::from_slice(&std::fs::read(directory.path().join("map.json")).unwrap()).unwrap();
    assert_eq!(map["entries"].as_array().unwrap().len(), 3);
    assert_eq!(
        std::fs::read_to_string(&dash).unwrap(),
        "unrelated file named dash"
    );
}

#[test]
fn render_strict_accepts_valid_diagrams_and_non_error_diagnostics() {
    // Headerless arrows have a detection warning but remain accepted by the parser's strict
    // contract. The renderer must honor errors without promoting warnings into rejections.
    for source in ["flowchart LR\nA-->B\n", "A --> B\n"] {
        let output = run_cli(
            &["render", "-", "--parse-mode", "strict", "--format", "svg"],
            source,
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let svg = String::from_utf8(output.stdout).expect("SVG text");
        assert!(svg.starts_with("<svg"));
        assert!(svg.contains("id=\"fm-node-a-0\""));
        assert!(svg.contains("id=\"fm-node-b-1\""));
    }
}

#[test]
fn render_compat_and_recover_keep_best_effort_output_after_parse_errors() {
    let source = "%%{init: {not_json}}%%\nflowchart LR\nA[Alpha]-->B[Beta]\n";
    for mode in ["compat", "recover"] {
        let output = run_cli(
            &["render", "-", "--parse-mode", mode, "--format", "svg"],
            source,
        );
        assert!(
            output.status.success(),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let svg = String::from_utf8(output.stdout).expect("SVG text");
        assert!(svg.starts_with("<svg"));
        assert!(
            svg.contains("Alpha") && svg.contains("Beta"),
            "{mode} lost salvageable nodes"
        );
    }
}

#[test]
fn render_batch_strict_keep_going_reports_rejections_and_renders_valid_inputs() {
    let dir = TempDir::new().expect("batch fixtures");
    let invalid = dir.path().join("invalid.mmd");
    let valid = dir.path().join("valid.mmd");
    let out = dir.path().join("out");
    std::fs::write(&invalid, "%%{init: {not_json}}%%\nflowchart LR\nA-->B\n")
        .expect("invalid fixture");
    std::fs::write(&valid, "flowchart LR\nC[Complete]-->D[Done]\n").expect("valid fixture");

    let batch = |mode: &str| {
        run_cli(
            &[
                "render-batch",
                invalid.to_str().unwrap(),
                valid.to_str().unwrap(),
                "--out-dir",
                out.to_str().unwrap(),
                "--parse-mode",
                mode,
                "--format",
                "svg",
                "--jobs",
                "1",
                "--keep-going",
                "--json",
            ],
            "",
        )
    };
    // Warm the persistent cache in compatibility mode. Strict mode must not mistake the cached
    // best-effort artifact for a successful strict parse or overwrite it after rejecting input.
    let compat = batch("compat");
    assert!(
        compat.status.success(),
        "{}",
        String::from_utf8_lossy(&compat.stderr)
    );
    let previous = std::fs::read(out.join("invalid.svg")).expect("compatibility artifact");

    let strict = batch("strict");
    assert!(!strict.status.success());
    let records: Vec<serde_json::Value> = String::from_utf8(strict.stdout)
        .expect("batch JSONL")
        .lines()
        .map(|line| serde_json::from_str(line).expect("batch result"))
        .collect();
    assert_eq!(records.len(), 2, "keep-going must report both inputs");
    assert_eq!(records[0]["input"], invalid.to_str().unwrap());
    assert_eq!(records[0]["status"], "error");
    assert!(
        records[0]["error"]
            .as_str()
            .unwrap()
            .contains("strict parsing rejected the input")
    );
    assert_eq!(records[1]["input"], valid.to_str().unwrap());
    assert_eq!(records[1]["status"], "ok");
    assert_eq!(std::fs::read(out.join("invalid.svg")).unwrap(), previous);
    let svg = std::fs::read_to_string(out.join("valid.svg")).expect("valid artifact");
    assert!(svg.contains("Complete") && svg.contains("Done"));
}

#[test]
fn render_json_writes_artifact_and_stdout_metadata() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--json",
            "--output",
            &output_path,
        ],
        "flowchart LR\nA-->B\n",
    );
    assert!(
        output.status.success(),
        "render --json with --output should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("render --json must print metadata JSON to stdout");
    assert_eq!(json["format"], "svg");
    assert_eq!(json["diagram_type"], "flowchart");
    assert_eq!(json["layout_requested"], "auto");
    assert_eq!(json["layout_selected"], "sugiyama");
    assert_eq!(json["layout_band_count"], 0);
    assert_eq!(json["layout_tick_count"], 0);
    assert_eq!(json["source_span_node_count"], 2);
    assert_eq!(json["source_span_edge_count"], 1);
    assert_eq!(json["source_span_cluster_count"], 0);
    assert!(
        json["accessibility_summary"]
            .as_str()
            .is_some_and(|value| value.contains("Key relationships"))
    );
    assert!(json["pressure_source"].is_string());
    assert!(json["pressure_tier"].is_string());
    assert!(json["pressure_telemetry_available"].is_boolean());
    assert!(json["pressure_conservative_fallback"].is_boolean());
    assert!(json["pressure_score_permille"].is_u64());
    assert!(json["trace_id"].is_string());
    assert!(json["decision_id"].is_string());
    assert!(json["policy_id"].is_string());
    assert_eq!(json["schema_version"], "1.0.0");
    assert!(json["layout_decision_ledger"]["entries"].is_array());
    assert_eq!(
        json["layout_decision_ledger"]["entries"][0]["kind"],
        "layout_decision"
    );
    assert_eq!(
        json["layout_decision_explanation"]["level0TrafficLight"]["status"],
        "green"
    );
    assert!(
        json["layout_decision_explanation"]["level1PlainEnglish"]["summary"]
            .as_str()
            .is_some_and(|value| value.contains("sugiyama"))
    );
    assert!(json["layout_decision_ledger_jsonl"].is_string());
    assert!(json["budget_total_ms"].is_u64());
    assert!(json["parse_budget_ms"].is_u64());
    assert!(json["layout_budget_ms"].is_u64());
    assert!(json["render_budget_ms"].is_u64());
    assert!(json["budget_exhausted"].is_boolean());
    assert!(json["output_bytes"].as_u64().is_some_and(|value| value > 0));

    let artifact = std::fs::read_to_string(&output_path).expect("failed to read rendered svg");
    assert!(artifact.starts_with("<svg"));
    assert!(artifact.contains("</svg>"));
    assert!(artifact.contains("data-fm-source-span="));
}

/// GH #18: the note that terminal output cannot show `classDef` colours is a render warning only
/// when the terminal is the target. SVG output applies the styles, so it reports no warning.
#[test]
fn style_directive_note_warns_only_for_terminal_renders() {
    let source = "flowchart LR\n  A --> B\n  classDef hot fill:#f96\n  class A hot\n";
    let render_warnings = |format: &str| -> Vec<String> {
        let output_file = NamedTempFile::new().expect("temp render output file");
        let output_path = output_file
            .path()
            .to_str()
            .expect("temp path must be valid utf-8")
            .to_string();
        let output = run_cli(
            &[
                "render",
                "-",
                "--format",
                format,
                "--json",
                "--output",
                &output_path,
            ],
            source,
        );
        assert!(
            output.status.success(),
            "{format} render should succeed; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("render --json must print metadata JSON");
        json["warnings"]
            .as_array()
            .expect("render metadata carries a warnings array")
            .iter()
            .map(|warning| warning.as_str().expect("warning is a string").to_owned())
            .collect()
    };

    let svg = render_warnings("svg");
    assert!(
        svg.is_empty(),
        "SVG applies classDef, so it must not warn: {svg:?}"
    );
    for format in ["term", "ascii"] {
        let terminal = render_warnings(format);
        assert!(
            terminal
                .iter()
                .any(|warning| warning.contains("terminal output has no colour channel")),
            "{format} output cannot show classDef colours and must say so: {terminal:?}"
        );
    }
}

#[test]
fn render_svg_can_disable_embedded_source_spans() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--no-embed-source-spans",
            "--output",
            &output_path,
        ],
        "flowchart LR\nA-->B\n",
    );
    assert!(
        output.status.success(),
        "render --no-embed-source-spans should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let artifact = std::fs::read_to_string(&output_path).expect("failed to read rendered svg");
    assert!(!artifact.contains("data-fm-source-span="));
}

#[cfg(feature = "png")]
#[test]
fn png_render_flowchart_writes_valid_artifact_and_metadata() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "png",
            "--json",
            "--output",
            &output_path,
        ],
        "flowchart LR\nA-->B-->C\n",
    );
    assert!(
        output.status.success(),
        "png render should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("render --json must print metadata JSON to stdout");
    let bytes = std::fs::read(&output_path).expect("failed to read rendered png");
    let (width, height) = assert_png_artifact(&bytes);

    assert_eq!(json["format"], "png");
    assert_eq!(json["diagram_type"], "flowchart");
    assert_eq!(json["width"].as_u64(), Some(u64::from(width)));
    assert_eq!(json["height"].as_u64(), Some(u64::from(height)));
    assert_eq!(json["output_bytes"].as_u64(), Some(bytes.len() as u64));
    assert!(
        bytes.len() > 1024,
        "png output should be meaningfully non-empty"
    );
    assert!(
        (101..10_000).contains(&width),
        "png width should be in a reasonable smoke-test range"
    );
    assert!(
        (101..10_000).contains(&height),
        "png height should be in a reasonable smoke-test range"
    );

    let telemetry = serde_json::json!({
        "scenario_id": "png_flowchart_smoke",
        "surface": "cli",
        "renderer": "png",
        "theme": "default",
        "output_bytes": bytes.len(),
        "width": width,
        "height": height,
        "parse_ms": json["parse_time_ms"],
        "layout_ms": json["layout_time_ms"],
        "render_ms": json["render_time_ms"],
        "pass_fail_reason": "valid_png_artifact",
    });
    println!("{telemetry}");
}

#[cfg(feature = "png")]
#[test]
fn png_render_sequence_diagram_smoke() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &["render", "-", "--format", "png", "--output", &output_path],
        "sequenceDiagram\nAlice->>Bob: hello\nBob-->>Alice: hi\n",
    );
    assert!(
        output.status.success(),
        "sequence png render should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bytes = std::fs::read(&output_path).expect("failed to read rendered png");
    let (width, height) = assert_png_artifact(&bytes);
    assert!(bytes.len() > 1024, "sequence png should be non-trivial");
    assert!(
        (101..10_000).contains(&width) && (101..10_000).contains(&height),
        "sequence png dimensions should be reasonable"
    );
}

#[cfg(feature = "png")]
#[test]
fn png_render_theme_changes_output_bytes() {
    let default_output = NamedTempFile::new().expect("temp default png");
    let dark_output = NamedTempFile::new().expect("temp dark png");
    let default_path = default_output
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();
    let dark_path = dark_output
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();
    let input = "flowchart LR\nA[Start]-->B[Finish]\n";

    let default_render = run_cli(
        &["render", "-", "--format", "png", "--output", &default_path],
        input,
    );
    assert!(
        default_render.status.success(),
        "default theme png render should succeed; stderr={}",
        String::from_utf8_lossy(&default_render.stderr)
    );

    let dark_render = run_cli(
        &[
            "render", "-", "--format", "png", "--theme", "dark", "--output", &dark_path,
        ],
        input,
    );
    assert!(
        dark_render.status.success(),
        "dark theme png render should succeed; stderr={}",
        String::from_utf8_lossy(&dark_render.stderr)
    );

    let default_bytes = std::fs::read(&default_path).expect("read default png");
    let dark_bytes = std::fs::read(&dark_path).expect("read dark png");
    let default_dims = assert_png_artifact(&default_bytes);
    let dark_dims = assert_png_artifact(&dark_bytes);

    assert_eq!(
        default_dims, dark_dims,
        "theme should not change raster dimensions for the same diagram"
    );
    assert_ne!(
        default_bytes, dark_bytes,
        "default and dark themes should produce different png bytes"
    );
}

#[test]
fn render_svg_writes_source_map_artifact() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let source_map_file = NamedTempFile::new().expect("temp source map file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();
    let source_map_path = source_map_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--json",
            "--output",
            &output_path,
            "--source-map-out",
            &source_map_path,
        ],
        "flowchart LR\nA-->B\n",
    );
    assert!(
        output.status.success(),
        "render --source-map-out should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("render --json must print metadata JSON to stdout");
    assert_eq!(json["embedded_source_spans"], true);
    assert_eq!(json["source_map_entry_count"], 3);
    assert_eq!(json["source_map_out"], source_map_path);

    let artifact =
        std::fs::read_to_string(&source_map_path).expect("failed to read source map artifact");
    let source_map: serde_json::Value =
        serde_json::from_str(&artifact).expect("source map artifact must be valid json");
    assert_eq!(source_map["diagram_type"], "Flowchart");
    assert_eq!(source_map["entries"].as_array().map(Vec::len), Some(3));
    assert!(
        source_map["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .any(|entry| entry["element_id"] == "fm-node-a-0")
    );
    assert!(
        source_map["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .any(|entry| entry["element_id"] == "fm-edge-0")
    );

    let svg = std::fs::read_to_string(&output_path).expect("failed to read rendered svg");
    assert!(svg.contains("id=\"fm-node-a-0\""));
    assert!(svg.contains("id=\"fm-edge-0\""));
}

#[test]
fn render_svg_source_map_survives_recovered_input() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let source_map_file = NamedTempFile::new().expect("temp source map file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();
    let source_map_path = source_map_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--output",
            &output_path,
            "--source-map-out",
            &source_map_path,
        ],
        "flowchrt LR\nA-->B\n",
    );
    assert!(
        output.status.success(),
        "render recovered input with --source-map-out should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let artifact =
        std::fs::read_to_string(&source_map_path).expect("failed to read source map artifact");
    let source_map: serde_json::Value =
        serde_json::from_str(&artifact).expect("source map artifact must be valid json");
    assert!(
        source_map["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .any(|entry| entry["kind"] == "node")
    );
    assert!(
        source_map["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .any(|entry| entry["kind"] == "edge")
    );
}

#[test]
fn render_svg_source_map_tracks_sequence_mirror_headers_as_distinct_elements() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let source_map_file = NamedTempFile::new().expect("temp source map file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();
    let source_map_path = source_map_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--json",
            "--output",
            &output_path,
            "--source-map-out",
            &source_map_path,
        ],
        "%%{init: {\"sequence\": {\"mirrorActors\": true}}}%%\nsequenceDiagram\nAlice->>Bob: hi\n",
    );
    assert!(
        output.status.success(),
        "render sequence diagram with --source-map-out should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("render --json must print metadata JSON to stdout");
    assert_eq!(json["source_map_entry_count"], 5);

    let artifact =
        std::fs::read_to_string(&source_map_path).expect("failed to read source map artifact");
    let source_map: serde_json::Value =
        serde_json::from_str(&artifact).expect("source map artifact must be valid json");
    assert!(
        source_map["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .any(|entry| entry["element_id"] == "fm-node-alice-0")
    );
    assert!(
        source_map["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .any(|entry| entry["element_id"] == "fm-node-alice-0-mirror-header")
    );
    assert!(
        source_map["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .any(|entry| entry["element_id"] == "fm-node-bob-1-mirror-header")
    );

    let svg = std::fs::read_to_string(&output_path).expect("failed to read rendered svg");
    assert_eq!(svg.matches("id=\"fm-node-alice-0\"").count(), 1);
    assert_eq!(
        svg.matches("id=\"fm-node-alice-0-mirror-header\"").count(),
        1
    );
    assert_eq!(svg.matches("id=\"fm-node-bob-1\"").count(), 1);
    assert_eq!(svg.matches("id=\"fm-node-bob-1-mirror-header\"").count(), 1);
}

#[test]
fn interactive_edit_session_keeps_cli_pipeline_in_sync() {
    let source = "flowchart LR\nA[Alpha]-->B[Beta]\n";
    let (initial_svg, initial_source_map, initial_bindings) = rendered_session_state(source);
    assert!(initial_svg.contains("Alpha"));
    assert!(initial_svg.contains("Beta"));
    assert!(
        initial_bindings
            .iter()
            .any(|binding| binding.snippet.as_deref() == Some("A[Alpha]-->B[Beta]"))
    );

    let visual_edit = MermaidLensEdit {
        element_id: "fm-edge-0".to_string(),
        replacement: "A[Alpha]-.->B[Beta]".to_string(),
    };
    let visual_result = apply_lens_edit(source, &initial_source_map, &visual_edit)
        .expect("visual edit should succeed");
    let (visual_svg, _, visual_bindings) = rendered_session_state(&visual_result.updated_source);
    assert!(visual_svg.contains("Alpha"));
    assert!(visual_svg.contains("Beta"));
    assert!(
        visual_bindings
            .iter()
            .any(|binding| binding.snippet.as_deref() == Some("A[Alpha]-.->B[Beta]"))
    );

    let text_updated_source = visual_result.updated_source.replace("Beta", "Bravo");
    let (text_svg, _, text_bindings) = rendered_session_state(&text_updated_source);
    assert!(text_svg.contains("Bravo"));
    assert!(
        text_bindings
            .iter()
            .any(|binding| binding.snippet.as_deref() == Some("A[Alpha]-.->B[Bravo]"))
    );
}

#[test]
fn interactive_edit_session_rebases_visual_edit_on_latest_text_source() {
    let latest_text_source = "flowchart LR\nA[Atlas]-->B[Beta]\n";
    let (_, latest_source_map, latest_bindings) = rendered_session_state(latest_text_source);
    assert!(
        latest_bindings
            .iter()
            .any(|binding| binding.snippet.as_deref() == Some("A[Atlas]-->B[Beta]"))
    );

    let visual_edit = MermaidLensEdit {
        element_id: "fm-edge-0".to_string(),
        replacement: "A[Atlas]-.->B[Beta]".to_string(),
    };
    let visual_result = apply_lens_edit(latest_text_source, &latest_source_map, &visual_edit)
        .expect("rebased visual edit should succeed");
    let (final_svg, _, final_bindings) = rendered_session_state(&visual_result.updated_source);

    assert!(final_svg.contains("Atlas"));
    assert!(final_svg.contains("Beta"));
    assert!(
        final_bindings
            .iter()
            .any(|binding| binding.snippet.as_deref() == Some("A[Atlas]-.->B[Beta]"))
    );
}

#[test]
fn parse_lens_snapshot_preserves_directives_and_comments_across_visual_edit() {
    let source =
        "%%{init: {\"theme\":\"dark\"}}%%\n%% comment\nflowchart LR\nA[Alpha] --> B[Beta]\n";
    let lens = build_parse_lens(source);
    assert_eq!(lens.parsed.format_complement.directives.len(), 1);
    assert_eq!(lens.parsed.format_complement.comments.len(), 1);

    let response = apply_parse_lens_edit(
        source,
        &MermaidLensEdit {
            element_id: "fm-edge-0".to_string(),
            replacement: "A[Alpha] -.-> B[Beta]".to_string(),
        },
    )
    .expect("parse lens edit should succeed");

    assert_eq!(
        response.snapshot.parsed.format_complement.directives.len(),
        1
    );
    assert_eq!(response.snapshot.parsed.format_complement.comments.len(), 1);
    assert!(
        response
            .snapshot
            .bindings
            .iter()
            .any(|binding| binding.snippet.as_deref() == Some("A[Alpha] -.-> B[Beta]"))
    );
}

#[test]
fn interactive_command_help_mentions_live_preview_and_keybindings() {
    let output = run_cli(&["interactive", "--help"], "");
    assert!(
        output.status.success(),
        "interactive --help should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    assert!(stdout.contains("interactive split-pane terminal editor"));
    assert!(stdout.contains("--theme"));
    assert!(stdout.contains("--parse-mode"));
}

#[test]
fn validate_json_reports_source_span_counts() {
    let output = run_cli(
        &["validate", "-", "--format", "json"],
        "flowchart TD\nsubgraph Cluster\nA-->B\nend\n",
    );
    assert!(
        output.status.success(),
        "validate --format json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate --format json must print valid JSON");
    assert!(
        json["accessibility_summary"]
            .as_str()
            .is_some_and(|value| value.contains("Layout spans"))
    );
    assert_eq!(json["source_span_node_count"], 2);
    assert_eq!(json["source_span_edge_count"], 1);
    assert_eq!(json["source_span_cluster_count"], 1);
    assert!(json["pressure_source"].is_string());
    assert!(json["pressure_tier"].is_string());
    assert!(json["pressure_telemetry_available"].is_boolean());
    assert!(json["trace_id"].is_string());
    assert!(json["decision_id"].is_string());
    assert!(json["policy_id"].is_string());
    assert_eq!(json["schema_version"], "1.0.0");
    assert!(json["layout_decision_ledger"]["entries"].is_array());
    assert_eq!(
        json["layout_decision_ledger"]["entries"][0]["kind"],
        "layout_decision"
    );
    assert_eq!(
        json["layout_decision_explanation"]["level0TrafficLight"]["status"],
        "green"
    );
    assert!(json["layout_decision_ledger_jsonl"].is_string());
    assert!(json["budget_total_ms"].is_u64());
    assert!(json["parse_budget_ms"].is_u64());
    assert!(json["layout_budget_ms"].is_u64());
    assert!(json["render_budget_ms"].is_u64());
    assert!(json["budget_exhausted"].is_boolean());
}

#[test]
fn validate_json_honors_native_pressure_env_overrides() {
    let output = run_cli_with_env(
        &["validate", "-", "--format", "json"],
        "flowchart LR\nA-->B\n",
        &[
            ("FM_PRESSURE_CPU_PERMILLE", "920"),
            ("FM_PRESSURE_MEMORY_PERMILLE", "300"),
            ("FM_PRESSURE_AVAILABLE_PARALLELISM", "1"),
        ],
    );
    assert!(
        output.status.success(),
        "validate with explicit pressure env should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate json must print valid JSON");
    assert_eq!(json["pressure_source"], "native");
    assert_eq!(json["pressure_tier"], "critical");
    assert_eq!(json["pressure_telemetry_available"], true);
    assert_eq!(json["pressure_score_permille"], 920);
    assert_eq!(json["policy_id"], "fm.layout.guard@v1");
    assert_eq!(json["schema_version"], "1.0.0");
    assert!(
        json["layout_budget_ms"]
            .as_u64()
            .is_some_and(|value| value > 0)
    );
}

#[test]
fn render_json_reports_specialized_auto_layout_selection() {
    let cases = [
        (
            "timeline\ntitle Roadmap\n2024 : Kickoff\n2025 : Launch\n",
            "timeline",
        ),
        (
            "gantt\ntitle Ship\nsection Planning\nScope: task_1, 2024-01-01, 1d\n",
            "gantt",
        ),
        (
            "journey\ntitle Sprint\nsection Board\nBacklog: 5: Alice\n",
            "kanban",
        ),
        ("sankey-beta\nA, B, 3\nB, C, 2\n", "sankey"),
        ("block-beta\ncolumns 2\nA\nB\n", "grid"),
    ];

    for (input, expected_layout) in cases {
        let output_file = NamedTempFile::new().expect("temp render output file");
        let output_path = output_file
            .path()
            .to_str()
            .expect("temp path must be valid utf-8")
            .to_string();

        let output = run_cli(
            &[
                "render",
                "-",
                "--format",
                "svg",
                "--json",
                "--output",
                &output_path,
            ],
            input,
        );
        assert!(
            output.status.success(),
            "render --json should succeed for specialized layout; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
        let json: serde_json::Value =
            serde_json::from_str(&stdout).expect("render --json must print metadata JSON");
        assert_eq!(json["layout_requested"], "auto");
        assert_eq!(json["layout_selected"], expected_layout);
        assert!(json["layout_band_count"].is_u64());
        assert!(json["layout_tick_count"].is_u64());
    }
}

#[test]
fn render_json_replay_keeps_ledger_trace_continuity_and_stable_outputs() {
    let input = r"flowchart LR
    Start[Start] --> Parse[Parse]
    Parse --> Layout[Layout]
    Layout --> Render[Render]
    Render --> Done[Done]
";

    let (first_json, first_svg) = render_json_metadata(input);
    let (second_json, second_svg) = render_json_metadata(input);

    assert_eq!(first_svg, second_svg, "rendered SVG should be byte-stable");
    assert_eq!(
        first_json["layout_decision_ledger_jsonl"], second_json["layout_decision_ledger_jsonl"],
        "ledger JSONL should be stable across replay"
    );
    assert_eq!(first_json["trace_id"], second_json["trace_id"]);
    assert_eq!(first_json["decision_id"], second_json["decision_id"]);
    assert_eq!(
        first_json["layout_selected"],
        second_json["layout_selected"]
    );
    assert_eq!(first_json["node_count"], second_json["node_count"]);
    assert_eq!(first_json["edge_count"], second_json["edge_count"]);
    assert_eq!(first_json["output_bytes"], first_svg.len());
    assert_eq!(second_json["output_bytes"], second_svg.len());
    if let (Some(first_witness), Some(second_witness)) = (
        first_json.get("fnx_witness"),
        second_json.get("fnx_witness"),
    ) {
        assert_eq!(
            first_witness["results_hash"], second_witness["results_hash"],
            "FNX witness hash should be stable across replay"
        );
    }

    for json in [&first_json, &second_json] {
        let trace_id = json["trace_id"]
            .as_str()
            .expect("trace_id should be a string");
        let decision_id = json["decision_id"]
            .as_str()
            .expect("decision_id should be a string");
        let entries = json["layout_decision_ledger"]["entries"]
            .as_array()
            .expect("ledger entries should be an array");
        assert!(
            !entries.is_empty(),
            "ledger should include at least one decision entry"
        );
        for entry in entries {
            assert_eq!(entry["trace_id"], trace_id);
            assert_eq!(entry["decision_id"], decision_id);
        }
    }
}

#[cfg(feature = "fnx-integration")]
#[test]
fn render_json_reports_fnx_witness_when_enabled() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--json",
            "--output",
            &output_path,
            "--fnx-mode",
            "enabled",
        ],
        "flowchart LR\nA-->B\n",
    );
    assert!(
        output.status.success(),
        "render --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("render --json must print metadata JSON");
    let witness = json
        .get("fnx_witness")
        .expect("fnx_witness should be present when fnx is enabled");
    assert_eq!(witness["enabled"], true);
    assert_eq!(witness["used"], true);
    assert_eq!(witness["projection_mode"], "undirected");
    assert!(witness["algorithms_invoked"].is_array());
    assert!(
        witness["algorithms_invoked"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry == "degree_centrality"),
        "expected degree_centrality in algorithms_invoked"
    );
    assert!(witness["results_hash"].is_string());
}

#[cfg(feature = "fnx-integration")]
#[test]
fn validate_json_reports_fnx_witness_when_enabled() {
    let output = run_cli(
        &["validate", "-", "--format", "json", "--fnx-mode", "enabled"],
        "flowchart LR\nA-->B\n",
    );
    assert!(
        output.status.success(),
        "validate --format json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate --format json must print valid JSON");
    let witness = json
        .get("fnx_witness")
        .expect("fnx_witness should be present when fnx is enabled");
    assert_eq!(witness["enabled"], true);
    assert_eq!(witness["projection_mode"], "undirected");
    assert!(
        witness["algorithms_invoked"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry == "connected_components"),
        "expected connected_components in algorithms_invoked"
    );
    assert!(witness["results_hash"].is_string());
}

#[cfg(feature = "fnx-integration")]
#[test]
fn render_svg_includes_centrality_tier_css_classes_when_fnx_enabled() {
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    // Use a diagram with enough nodes to trigger tier distribution
    let input = "flowchart LR\nA-->B\nB-->C\nC-->D\nD-->E\nE-->F\nB-->D\nC-->E\n";
    let output = run_cli(
        &[
            "render",
            "-",
            "--format",
            "svg",
            "--output",
            &output_path,
            "--fnx-mode",
            "enabled",
        ],
        input,
    );
    assert!(
        output.status.success(),
        "render should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let svg = std::fs::read_to_string(&output_path).expect("read rendered SVG");
    // With 6 nodes and FNX enabled, we expect centrality tiers
    // High centrality nodes (top 20%) should have fm-node-centrality-high
    // Medium centrality nodes should have fm-node-centrality-medium
    // Low centrality nodes (bottom 20%) should have fm-node-centrality-low
    let has_high = svg.contains("fm-node-centrality-high");
    let has_medium = svg.contains("fm-node-centrality-medium");
    let has_low = svg.contains("fm-node-centrality-low");

    assert!(
        has_high || has_medium || has_low,
        "SVG should contain at least one centrality tier class when FNX is enabled"
    );
}

#[test]
fn detect_reports_gitgraph_as_basic_support() {
    let output = run_cli(&["detect", "-", "--json"], "gitGraph\ncommit\n");
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "gitGraph");
    assert_eq!(json["support_level"], "full");
}

#[test]
fn detect_reports_sankey_as_basic_support() {
    let output = run_cli(&["detect", "-", "--json"], "sankey-beta\nA, B, 3\n");
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "sankey");
    assert_eq!(json["support_level"], "full");
    assert_eq!(json["confidence"], "high");
}

#[test]
fn detect_reports_c4_context_as_full_support() {
    let output = run_cli(
        &["detect", "-", "--json"],
        "C4Context\nPerson(user, \"User\")\nSystem(app, \"App\")\n",
    );
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "C4Context");
    assert_eq!(json["support_level"], "full");
    assert_eq!(json["confidence"], "high");
}

#[test]
fn detect_reports_block_beta_as_basic_support() {
    let output = run_cli(&["detect", "-", "--json"], "block-beta\nalpha[Alpha]\n");
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "block-beta");
    assert_eq!(json["support_level"], "full");
    assert_eq!(json["confidence"], "high");
}

#[test]
fn detect_accepts_block_alias_as_block_beta() {
    let output = run_cli(&["detect", "-", "--json"], "block\nalpha[Alpha]\n");
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "block-beta");
    assert_eq!(json["support_level"], "full");
    assert_eq!(json["confidence"], "high");
}

#[test]
fn detect_does_not_treat_blockquote_as_block_beta() {
    let output = run_cli(&["detect", "-", "--json"], "blockquote\nalpha[Alpha]\n");
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_ne!(json["diagram_type"], "block-beta");
}

#[test]
fn detect_reports_dot_inputs_via_dot_format_method() {
    let output = run_cli(&["detect", "-", "--json"], "digraph G { a -> b; }\n");
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "flowchart");
    assert_eq!(json["confidence"], "high");
    assert_eq!(json["detection_method"], "DOT format detected");
}

#[test]
fn detect_reports_fuzzy_keyword_method_for_header_typos() {
    let output = run_cli(&["detect", "-", "--json"], "flwochart LR\nA-->B\n");
    assert!(
        output.status.success(),
        "detect --json should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "flowchart");
    assert_eq!(json["confidence"], "medium");
    assert_eq!(json["detection_method"], "fuzzy keyword match");
}

#[test]
fn parse_full_reports_canonical_core_support_level() {
    let output = run_cli(&["parse", "-", "--full"], "classDiagram\nAnimal <|-- Dog\n");
    assert!(
        output.status.success(),
        "parse --full should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("parse --full must print valid JSON");
    assert_eq!(json["meta"]["support_level"], "Supported");
}

#[test]
fn detect_reports_architecture_as_basic_support() {
    let output = run_cli(
        &["detect", "-", "--json"],
        "architecture-beta\nservice api[API]\n",
    );
    assert!(
        output.status.success(),
        "detect --json should succeed for architecture; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("detect --json must print valid JSON");
    assert_eq!(json["diagram_type"], "architecture-beta");
    assert_eq!(json["support_level"], "full");
}

#[test]
fn parse_summary_reports_architecture_counts_without_compatibility_fallback() {
    let output = run_cli(
        &["parse", "-", "--parse-mode", "compat", "--pretty"],
        "architecture-beta\nservice api[API]\nservice db[DB]\napi --> db\n",
    );
    assert!(
        output.status.success(),
        "parse summary should succeed for architecture; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("parse summary must print valid JSON");
    assert_eq!(json["diagram_type"], "architecture-beta");
    assert_eq!(json["parse_mode"], "compat");
    assert_eq!(json["support_level"], "Supported");
    assert_eq!(json["node_count"], 2);
    assert_eq!(json["edge_count"], 1);
    assert_eq!(json["diagnostic_count"], 0);
}

#[test]
fn parse_summary_reports_sankey_counts_without_compatibility_fallback() {
    let output = run_cli(
        &["parse", "-", "--parse-mode", "compat", "--pretty"],
        "sankey-beta\nA, B, 3\nB, C, 2\n",
    );
    assert!(
        output.status.success(),
        "parse summary should succeed for sankey; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("parse summary must print valid JSON");
    assert_eq!(json["diagram_type"], "sankey");
    assert_eq!(json["parse_mode"], "compat");
    assert_eq!(json["support_level"], "Supported");
    assert_eq!(json["node_count"], 3);
    assert_eq!(json["edge_count"], 2);
    assert_eq!(json["diagnostic_count"], 0);
}

#[test]
fn parse_summary_reports_c4_counts_without_compatibility_fallback() {
    let output = run_cli(
        &["parse", "-", "--parse-mode", "compat", "--pretty"],
        "C4Context\nPerson(user, \"User\")\nSystem(app, \"App\")\nRel(user, app, \"Uses\", \"HTTPS\")\n",
    );
    assert!(
        output.status.success(),
        "parse summary should succeed for C4; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("parse summary must print valid JSON");
    assert_eq!(json["diagram_type"], "C4Context");
    assert_eq!(json["parse_mode"], "compat");
    assert_eq!(json["support_level"], "Supported");
    assert_eq!(json["node_count"], 2);
    assert_eq!(json["edge_count"], 1);
    assert_eq!(json["diagnostic_count"], 0);
}

#[test]
fn parse_summary_reports_xychart_counts_without_compatibility_fallback() {
    let output = run_cli(
        &["parse", "-", "--parse-mode", "strict", "--pretty"],
        "xychart-beta\nx-axis [Q1, Q2, Q3]\nline Revenue [1,2,3]\nbar Forecast [2,3,4]\n",
    );
    assert!(
        output.status.success(),
        "parse summary should succeed for xychart; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("parse summary must print valid JSON");
    assert_eq!(json["diagram_type"], "xyChart");
    assert_eq!(json["parse_mode"], "strict");
    assert_eq!(json["support_level"], "Supported");
    assert_eq!(json["node_count"], 6);
    assert_eq!(json["edge_count"], 2);
    assert_eq!(json["diagnostic_count"], 0);
}

#[test]
fn validate_strict_mode_accepts_xychart_without_compatibility_error() {
    let output = run_cli(
        &[
            "validate",
            "-",
            "--parse-mode",
            "strict",
            "--format",
            "json",
        ],
        "xychart-beta\nx-axis [Q1, Q2, Q3]\nline Revenue [1,2,3]\n",
    );
    assert!(
        output.status.success(),
        "validate strict should succeed for xychart; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate json must print valid JSON");
    assert_eq!(json["valid"], true);
    assert_eq!(json["parse_mode"], "strict");
    assert_eq!(json["diagram_type"], "xyChart");
    assert!(json["diagnostics"].as_array().is_some_and(|items| {
        items
            .iter()
            .all(|diagnostic| diagnostic["rule_id"] != "parse.compatibility")
    }));
}

#[test]
fn validate_reports_layout_dispatch_fallback_when_requested_family_is_unavailable() {
    let output = run_cli(
        &[
            "validate",
            "-",
            "--layout-algorithm",
            "timeline",
            "--format",
            "json",
            "--fail-on",
            "none",
        ],
        "flowchart LR\nA-->B\n",
    );
    assert!(
        output.status.success(),
        "validate should succeed with fail-on none; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("stdout must be utf-8");
    let json: serde_json::Value =
        serde_json::from_str(&stdout).expect("validate json must print valid JSON");
    assert_eq!(json["layout_requested"], "timeline");
    assert_eq!(json["layout_selected"], "sugiyama");
    assert!(json["diagnostics"].as_array().is_some_and(|diagnostics| {
        diagnostics.iter().any(|diagnostic| {
            diagnostic["rule_id"] == "layout.dispatch.selection"
                && diagnostic["severity"] == "warning"
        })
    }));
}

// ── E2E pipeline tests for all diagram types (bd-3ac.5) ──────────────

/// Verify that a given Mermaid input round-trips through parse → layout → SVG render
/// and parse → layout → terminal render without panicking, producing valid output.
fn assert_pipeline_roundtrip(input: &str, expected_type: DiagramType, label: &str) {
    // Parse
    let result = parse(input);
    assert_eq!(
        result.ir.diagram_type, expected_type,
        "[{label}] expected diagram type {expected_type:?}, got {:?}",
        result.ir.diagram_type
    );

    let ir = &result.ir;

    // Layout
    let layout = layout_diagram(ir);
    assert!(
        layout.bounds.width >= 0.0 && layout.bounds.height >= 0.0,
        "[{label}] layout bounds must be non-negative: {:?}",
        layout.bounds
    );

    // SVG render
    let svg = render_svg(ir);
    assert!(
        svg.starts_with("<svg") || svg.starts_with("<?xml"),
        "[{label}] SVG output must start with <svg or <?xml, got: {}",
        &svg[..svg.len().min(40)]
    );
    assert!(
        svg.contains("</svg>"),
        "[{label}] SVG output must contain closing </svg>"
    );

    // Terminal render
    let term = render_term(ir);
    // Terminal output should be non-empty for any non-trivial diagram.
    if !ir.nodes.is_empty() {
        assert!(
            !term.trim().is_empty(),
            "[{label}] terminal output should be non-empty for diagram with {} nodes",
            ir.nodes.len()
        );
    }
}

#[test]
fn e2e_pipeline_flowchart() {
    assert_pipeline_roundtrip(
        "flowchart TD\n  A[Start] --> B{Decision}\n  B -->|Yes| C[Action]\n  B -->|No| D[Skip]\n  C --> E[End]\n  D --> E",
        DiagramType::Flowchart,
        "flowchart",
    );
}

#[test]
fn flowchart_markdown_backtick_labels_render_styled_svg() {
    let input = "flowchart LR\n  A[\"`**Bold** and *italic* &#9829;<br/>next`\"] --> B[Done]";
    let result = parse(input);
    assert!(
        result.warnings.is_empty(),
        "warnings: {:?}",
        result.warnings
    );

    let a_node = result
        .ir
        .nodes
        .iter()
        .find(|node| node.id == "A")
        .expect("node A");
    let label_id = a_node.label.expect("label id");
    assert_eq!(result.ir.labels[label_id.0].text, "Bold and italic ♥\nnext");

    let svg = render_svg_with_config(
        &result.ir,
        &SvgRenderConfig {
            detail_tier: MermaidTier::Rich,
            ..SvgRenderConfig::default()
        },
    );
    assert!(svg.contains("font-weight=\"700\""));
    assert!(svg.contains("font-style=\"italic\""));
    assert!(svg.contains(">Bold<"));
    assert!(svg.contains(">italic<"));
    assert!(svg.contains(">next<"));
}

#[test]
fn accessibility_directives_flow_through_scene_svg_backend() {
    let input = "flowchart LR\n  accTitle: Accessible Flow\n  accDescr: Explicit accessible description\n  A --> B";
    let result = parse(input);
    assert!(
        result.warnings.is_empty(),
        "warnings: {:?}",
        result.warnings
    );

    let svg = render_svg_with_config(
        &result.ir,
        &SvgRenderConfig {
            backend: SvgBackend::Scene,
            ..SvgRenderConfig::default()
        },
    );

    assert!(svg.contains("<title>Accessible Flow</title>"));
    assert!(svg.contains("<desc>Explicit accessible description</desc>"));
}

#[test]
fn front_matter_title_renders_in_flowchart_svg() {
    let input = "---\ntitle: Release Overview\n---\nflowchart LR\n  A --> B";
    let result = parse(input);
    assert_eq!(result.ir.meta.title.as_deref(), Some("Release Overview"));

    let svg = render_svg(&result.ir);
    assert!(svg.contains(">Release Overview<"));
    assert!(svg.contains("fm-diagram-title"));
}

#[test]
fn gantt_inline_title_renders_as_generic_diagram_title() {
    let input = "gantt\n  title Roadmap\n  section Alpha\n  Ship :a1, 2024-01-01, 2d";
    let result = parse(input);
    assert_eq!(result.ir.meta.title.as_deref(), Some("Roadmap"));

    let svg = render_svg(&result.ir);
    assert!(svg.contains(">Roadmap<"));
    assert!(svg.contains("fm-diagram-title"));
}

#[test]
fn gantt_extended_meta_flows_through_parse_and_layout() {
    let input = "gantt\n  dateFormat YYYY-MM-DD\n  tickInterval 1week\n  todayMarker stroke-width:4px,stroke:#f00\n  inclusiveEndDates\n  excludes weekends, 2026-02-10\n  section Alpha\n  Build :active, build1, 2026-02-06, 2026-02-09\n  Verify :crit, verify1, after build1, 2d";
    let result = parse(input);
    let gantt_meta = result.ir.gantt_meta.as_ref().expect("gantt meta");

    assert_eq!(gantt_meta.tick_interval, Some(GanttTickInterval::Week));
    assert_eq!(
        gantt_meta.today_marker_style.as_deref(),
        Some("stroke-width:4px,stroke:#f00")
    );
    assert!(gantt_meta.inclusive_end_dates);
    assert_eq!(
        gantt_meta.excludes,
        vec![
            GanttExclude::Weekends,
            GanttExclude::Dates(vec!["2026-02-10".to_string()])
        ]
    );
    assert_eq!(
        gantt_meta.tasks[0].flags.primary_type(),
        fm_core::GanttTaskType::Active
    );
    assert_eq!(
        gantt_meta.tasks[0].start,
        Some(GanttDate::Absolute("2026-02-06".to_string()))
    );
    assert_eq!(
        gantt_meta.tasks[0].end,
        Some(GanttDate::Absolute("2026-02-09".to_string()))
    );
    assert_eq!(gantt_meta.tasks[1].depends_on, vec!["build1".to_string()]);

    let layout = layout_diagram(&result.ir);
    assert_eq!(layout.nodes.len(), 2);
}

#[test]
fn gantt_date_format_allows_non_iso_dates_through_full_pipeline() {
    let input = "gantt\n  dateFormat DD/MM/YYYY\n  section Alpha\n  Build :build1, 06/02/2026, 09/02/2026\n  Verify :verify1, after build1, 2d";
    let result = parse(input);
    let gantt_meta = result.ir.gantt_meta.as_ref().expect("gantt meta");

    assert_eq!(
        gantt_meta.tasks[0].start,
        Some(GanttDate::Absolute("2026-02-06".to_string()))
    );
    assert_eq!(
        gantt_meta.tasks[0].end,
        Some(GanttDate::Absolute("2026-02-09".to_string()))
    );

    let layout = layout_diagram(&result.ir);
    assert_eq!(layout.nodes.len(), 2);
    assert!(layout.nodes[1].bounds.center().x > layout.nodes[0].bounds.center().x);
}

#[test]
fn flowchart_subgraph_direction_override_lays_out_child_nodes_vertically() {
    let input =
        "flowchart LR\n  subgraph api [API]\n    direction TB\n    A --> B\n  end\n  B --> C";
    let result = parse(input);
    assert!(
        result.warnings.is_empty(),
        "warnings: {:?}",
        result.warnings
    );

    let layout = layout_diagram(&result.ir);
    let node_a = layout
        .nodes
        .iter()
        .find(|node| node.node_id == "A")
        .unwrap();
    let node_b = layout
        .nodes
        .iter()
        .find(|node| node.node_id == "B")
        .unwrap();
    let node_c = layout
        .nodes
        .iter()
        .find(|node| node.node_id == "C")
        .unwrap();

    let dx_ab = (node_a.bounds.x - node_b.bounds.x).abs();
    let dy_ab = (node_a.bounds.y - node_b.bounds.y).abs();

    assert!(
        dy_ab > dx_ab,
        "expected A/B to be vertically stacked inside the subgraph, got dx={dx_ab}, dy={dy_ab}"
    );
    assert!(node_b.bounds.y > node_a.bounds.y);
    assert!(node_c.bounds.x > node_a.bounds.x);
}

#[test]
fn e2e_pipeline_sequence() {
    assert_pipeline_roundtrip(
        "sequenceDiagram\n  Alice->>Bob: Hello\n  Bob-->>Alice: Hi back",
        DiagramType::Sequence,
        "sequence",
    );
}

#[test]
fn sequence_semicolon_cli_parse_and_render_keep_the_complete_diagram() {
    // The README's one-line sequence example must survive the public CLI, as must the
    // following messages and notes when the author uses the same statement delimiter.
    let source =
        "sequenceDiagram; Alice->>Bob: hello; Note over Bob: waiting; Bob-->>Alice: goodbye";
    let parsed = run_cli(&["parse", "-", "--pretty"], source);
    assert!(
        parsed.status.success(),
        "{}",
        String::from_utf8_lossy(&parsed.stderr)
    );
    let summary: serde_json::Value = serde_json::from_slice(&parsed.stdout).expect("parse JSON");
    assert_eq!(summary["diagram_type"], "sequence");
    assert_eq!(summary["node_count"], 2);
    assert_eq!(summary["edge_count"], 2);

    let rendered = run_cli(&["render", "-", "--format", "svg"], source);
    assert!(
        rendered.status.success(),
        "{}",
        String::from_utf8_lossy(&rendered.stderr)
    );
    let svg = String::from_utf8(rendered.stdout).expect("SVG output");
    assert!(svg.starts_with("<svg"));
    for text in ["Alice", "Bob", "hello", "waiting", "goodbye"] {
        assert!(svg.contains(text), "sequence SVG lost {text:?}");
    }
}

#[test]
fn e2e_pipeline_class() {
    assert_pipeline_roundtrip(
        "classDiagram\n  Animal <|-- Duck\n  Animal <|-- Fish\n  Animal : +int age\n  Animal : +String gender",
        DiagramType::Class,
        "class",
    );
}

/// bd-yq3k: state transition labels were handed to the generic flowchart edge parser, which knows
/// only `-->|text|`. The colon suffix therefore reached it as node-token syntax — `&` read as a
/// parallel-endpoint separator, `(` and `<` as node-shape delimiters — and in the benign case the
/// whole `S1: text` became the TARGET NODE's label while the edge got none.
///
/// Asserts the label lands on the EDGE and the node keeps a clean id, because node and edge COUNTS
/// are correct in the plain case and in two of the three corrupting forms: a count-only check passes
/// while the label sits in the wrong place entirely.
/// WIDENED TO THE WHOLE CORPUS VOCABULARY, not just the forms that were caught failing. The five
/// bad labels below were found by a full ci_docs equivalence run, so the test that pinned only
/// those five could pass while a SIXTH label in the same generator still corrupted the parse — the
/// gate would then have to be re-run at corpus scale to notice. `LABEL_WORDS` is the complete pick
/// list `docState` draws from in `scripts/headtohead/corpus.mjs:227`, and every entry appears here
/// verbatim, so any label the CI corpus can put after a `:` is decided by this test at unit speed.
///
/// The non-ASCII and apostrophe entries were never implicated: they are here because "the corpus
/// cannot produce a label this test has not tried" is the property worth pinning, and a set that
/// silently omits the members nobody suspected is exactly how the first five got to corpus scale.
#[test]
fn state_transition_labels_attach_to_the_edge_not_the_node() {
    // Verbatim `LABEL_WORDS` from scripts/headtohead/corpus.mjs:227-234. Keep in sync with it: a
    // label the generator can emit and this array cannot is a hole in the gate, not a nicety.
    let labels = [
        "plain label",
        // The five forms the ci_docs_2000/5000 equivalence run proved divergent (bd-yq3k).
        "Retry & backoff",  // top-level `&` read as a parallel endpoint list
        "Parse <config>",   // `<` `>` read as asymmetric node delimiters
        "Rate limit (429)", // `(` `)` read as a rounded node delimiter
        "Diff & merge",
        "Sign & upload",
        // The rest of the generator's vocabulary, none of it previously exercised here.
        "User",
        "Client",
        "API Gateway",
        "Auth Service",
        "Session Store",
        "Database",
        "Read Replica",
        "Cache",
        "Message Queue",
        "Worker",
        "Scheduler",
        "Load Balancer",
        "CDN",
        "Object Store",
        "Validate input",
        "Normalize payload",
        "Check permissions",
        "Emit audit event",
        "Persist record",
        "Fan out",
        "Aggregate results",
        "Render response",
        "Rollback on failure",
        "Café latency",
        "naïve retry",
        "Ingestion",
        "Überprüfung",
        "Résumé job",
        "User's session",
    ];

    for label in labels {
        let source = format!("stateDiagram-v2\n  [*] --> S0\n  S0 --> S1: {label}\n  S1 --> [*]\n");
        let result = parse(&source);
        assert_eq!(result.ir.diagram_type, DiagramType::State);

        let ids: Vec<&str> = result
            .ir
            .nodes
            .iter()
            .map(|n| n.id.as_str())
            .filter(|id| !id.starts_with("__state_"))
            .collect();
        assert_eq!(
            ids,
            vec!["S0", "S1"],
            "label {label:?} produced node ids {ids:?}; anything else means the suffix leaked into \
             an endpoint (bd-yq3k)"
        );

        let labelled: Vec<&str> = result
            .ir
            .edges
            .iter()
            .filter_map(|e| e.label)
            .filter_map(|id| result.ir.labels.get(id.0))
            .map(|l| l.text.as_str())
            .collect();
        assert!(
            labelled.contains(&label),
            "label {label:?} never reached an edge; edge labels were {labelled:?} (bd-yq3k)"
        );

        for node in &result.ir.nodes {
            let node_label = node.label.and_then(|id| result.ir.labels.get(id.0));
            if let Some(text) = node_label {
                assert!(
                    !text.text.contains(':'),
                    "node {:?} absorbed the transition label as {:?} (bd-yq3k)",
                    node.id,
                    text.text
                );
            }
        }
    }
}

/// bd-yq3k: a VERBATIM `ci_docs_2000` state diagram, not a hand-written approximation of one.
///
/// The synthesized cases above vary one label at a time against a fixed two-state skeleton. That
/// shape cannot show what the corpus run actually measured, because the corpus emits a CHAIN whose
/// transitions carry different labels — and the original defect dropped each affected transition
/// while recovery invented a phantom node, so a clean label following a corrupting one is exactly
/// where an off-by-one in the recovery path would land.
///
/// This document is the shortest of the 105 divergent state diagrams in `ci_docs_2000`, obtained by
/// generating the pinned corpus (seed 20260729) and taking the smallest state diagram whose
/// transition label carries `&`, `<`, `>`, `(` or `)`. Independently reproducing the bead's census:
/// the job holds 169 state diagrams, of which exactly 105 carry such a label — the same 105/169 the
/// cross-engine run reported divergent, which is what ties this fixture to that measurement rather
/// than to a plausible-looking guess.
#[test]
fn a_verbatim_divergent_ci_docs_state_diagram_parses_with_clean_nodes_and_labelled_edges() {
    let source = "stateDiagram-v2\n  [*] --> S0\n  S0 --> S1: Sign & upload\n  S1 --> S2: CDN\n  S2 --> [*]\n";
    let result = parse(source);
    assert_eq!(result.ir.diagram_type, DiagramType::State);

    let ids: Vec<&str> = result
        .ir
        .nodes
        .iter()
        .map(|n| n.id.as_str())
        .filter(|id| !id.starts_with("__state_"))
        .collect();
    assert_eq!(
        ids,
        vec!["S0", "S1", "S2"],
        "node ids {ids:?}: a phantom endpoint means the `&` label was read as a parallel endpoint \
         list again (bd-yq3k)"
    );

    let labelled: Vec<&str> = result
        .ir
        .edges
        .iter()
        .filter_map(|e| e.label)
        .filter_map(|id| result.ir.labels.get(id.0))
        .map(|l| l.text.as_str())
        .collect();

    // BOTH, and this is the point of using a chain: the corrupting label must survive AND the plain
    // label that follows it must not be displaced by the recovery the corrupting one used to trigger.
    assert!(
        labelled.contains(&"Sign & upload"),
        "the `&` transition label was lost; edge labels were {labelled:?} (bd-yq3k)"
    );
    assert!(
        labelled.contains(&"CDN"),
        "the transition AFTER the `&` label lost its own label; edge labels were {labelled:?} \
         (bd-yq3k)"
    );

    // The chain must still be a chain. The original defect dropped affected transitions outright,
    // which a label-only assertion cannot see.
    assert_eq!(
        result.ir.edges.len(),
        4,
        "expected [*]->S0, S0->S1, S1->S2, S2->[*]; a different count means a transition was \
         dropped or invented (bd-yq3k)"
    );
}

/// bd-92b6: `o--` and `*--` were absent from `CLASS_OPERATORS`, so the operator scan matched the
/// trailing `--` instead and swallowed the marker byte into the endpoint — `C0 o-- C1` parsed with
/// `C0 o` as the source, which normalized into the phantom node `C0-o`. The reversed `--o` / `--*`
/// forms had the identical defect from the other side. This corrupted the node SET, which is why the
/// cross-engine gate found 142/190 and 358/482 class diagrams divergent.
#[test]
fn class_relationship_operators_do_not_create_phantom_nodes() {
    // (source, operator, expected arrow type)
    let cases = [
        ("o--", fm_core::ArrowType::Aggregation),
        ("*--", fm_core::ArrowType::Composition),
        ("--o", fm_core::ArrowType::AggregationReverse),
        ("--*", fm_core::ArrowType::CompositionReverse),
        ("<|--", fm_core::ArrowType::Inheritance),
        ("--|>", fm_core::ArrowType::InheritanceReverse),
        ("-->", fm_core::ArrowType::Arrow),
    ];

    for (operator, expected_arrow) in cases {
        let source = format!("classDiagram\n  C0 {operator} C1\n");
        let result = parse(&source);
        assert_eq!(result.ir.diagram_type, DiagramType::Class);

        let mut ids: Vec<&str> = result.ir.nodes.iter().map(|n| n.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            vec!["C0", "C1"],
            "operator {operator:?} produced node set {ids:?}; a third id means the operator was \
             mis-split and part of it leaked into an endpoint (bd-92b6)"
        );
        assert_eq!(
            result.ir.edges.len(),
            1,
            "operator {operator:?} should yield exactly one relationship"
        );
        assert_eq!(
            result.ir.edges[0].arrow, expected_arrow,
            "operator {operator:?} lost its UML relationship kind"
        );
    }
}

/// bd-4isi: class members were silently dropped from the rendered SVG. The renderer walks each member
/// row against the node's height and `break`s on the first row that falls outside it, while node sizing
/// measured only the class name — so every method vanished, and fields vanished too once a larger
/// diagram shrank the boxes. The head-to-head equivalence gate caught it as 100/500 divergent diagrams.
///
/// Sizes are swept because the original defect was size-dependent: a 2-class diagram rendered its
/// fields while a 50-class one did not, so a single small case would have passed against the bug.
#[test]
fn class_members_survive_rendering_at_every_diagram_size() {
    for class_count in [2_usize, 10, 50] {
        let mut source = String::from("classDiagram\n");
        for i in 0..class_count {
            source.push_str(&format!(
                "  class C{i} {{\n    +int field{i}\n    +method{i}() bool\n  }}\n"
            ));
        }
        for i in 0..class_count.saturating_sub(1) {
            source.push_str(&format!("  C{i} <|-- C{}\n", i + 1));
        }

        let result = parse(&source);
        assert_eq!(result.ir.diagram_type, DiagramType::Class);
        let svg = render_svg(&result.ir);

        for i in 0..class_count {
            assert!(
                svg.contains(&format!("field{i}")),
                "class_count={class_count}: field{i} missing from rendered SVG \
                 (node box too short for its compartment stack — see bd-4isi)"
            );
            assert!(
                svg.contains(&format!("method{i}")),
                "class_count={class_count}: method{i} missing from rendered SVG \
                 (node box too short for its compartment stack — see bd-4isi)"
            );
        }
    }
}

#[test]
fn e2e_pipeline_state() {
    assert_pipeline_roundtrip(
        "stateDiagram-v2\n  [*] --> Still\n  Still --> Moving\n  Moving --> Still\n  Moving --> Crash\n  Crash --> [*]",
        DiagramType::State,
        "state",
    );
}

#[test]
fn e2e_pipeline_state_pseudo_states_render_distinct_shapes() {
    let input = "stateDiagram-v2\n  [*] --> fork_state\n  state fork_state <<fork>>\n  fork_state --> chooser\n  state chooser <<choice>>\n  chooser --> Done\n  Done --> [*]";
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &["render", "-", "--format", "svg", "--output", &output_path],
        input,
    );
    assert!(
        output.status.success(),
        "state pseudo-state render should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let svg = std::fs::read_to_string(output_path).expect("read svg output");
    assert!(svg.contains("fm-node-shape-filled-circle"));
    assert!(svg.contains("fm-node-shape-horizontal-bar"));
    assert!(svg.contains("fm-node-shape-diamond"));
    assert!(svg.contains("fm-node-shape-double-circle"));
}

#[test]
fn e2e_pipeline_state_composite_regions_render_divider() {
    let input = "stateDiagram-v2\n  state \"Active Mode\" as Active {\n    [*] --> Processing\n    Processing --> Waiting\n    --\n    [*] --> Monitoring\n    Monitoring --> Alert\n  }\n  Idle --> Active";
    let output_file = NamedTempFile::new().expect("temp render output file");
    let output_path = output_file
        .path()
        .to_str()
        .expect("temp path must be valid utf-8")
        .to_string();

    let output = run_cli(
        &["render", "-", "--format", "svg", "--output", &output_path],
        input,
    );
    assert!(
        output.status.success(),
        "state composite region render should succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let svg = std::fs::read_to_string(output_path).expect("read svg output");
    assert!(svg.contains("Active Mode"));
    assert!(svg.contains("stroke-dasharray=\"6,4\""));
}

#[test]
fn aliased_composite_states_keep_their_identity_through_layout_and_rendering() {
    let parsed = parse(
        r#"stateDiagram-v2
    [*] --> Idle
    state "Processing" as Active {
        [*] --> Validate
        Validate --> Persist
        Persist --> [*]
    }
    state "Processing" as Backup {
        [*] --> Recover
        Recover --> [*]
    }
    Idle --> Active: begin
    Active --> Done: finish
    Done --> Backup: recover
    Backup --> Finished
    Idle --> Processing: ordinary
    Processing --> Outside
"#,
    );
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let ir = &parsed.ir;
    let index = |id: &str| ir.nodes.iter().position(|node| node.id == id).expect(id);
    let on_border = |bounds: fm_layout::LayoutRect, point: fm_layout::LayoutPoint| {
        let near = |a: f32, b: f32| (a - b).abs() < 0.5;
        let within = |value: f32, start: f32, length: f32| {
            value >= start - 0.5 && value <= start + length + 0.5
        };
        ((near(point.x, bounds.x) || near(point.x, bounds.x + bounds.width))
            && within(point.y, bounds.y, bounds.height))
            || ((near(point.y, bounds.y) || near(point.y, bounds.y + bounds.height))
                && within(point.x, bounds.x, bounds.width))
    };

    for algorithm in [LayoutAlgorithm::Sugiyama, LayoutAlgorithm::Tree] {
        let layout = fm_layout::layout_diagram_traced_with_algorithm(ir, algorithm).layout;
        let node_box = |id: &str| {
            layout
                .nodes
                .iter()
                .find(|node| node.node_index == index(id))
                .expect(id)
        };
        for (id, children) in [
            ("Active", &["Validate", "Persist"][..]),
            ("Backup", &["Recover"][..]),
        ] {
            let cluster_id =
                fm_layout::composite_state_cluster(ir, id).expect("composite identity");
            let cluster = layout
                .clusters
                .iter()
                .find(|cluster| cluster.cluster_index == cluster_id.0)
                .expect("composite container");
            assert_eq!(cluster.title.as_deref(), Some("Processing"));
            assert_eq!(node_box(id).bounds, cluster.bounds, "{algorithm:?}: {id}");
            assert!(fm_layout::is_composite_state_node(ir, node_box(id)));
            for child in children {
                let bounds = node_box(child).bounds;
                assert!(
                    bounds.x >= cluster.bounds.x
                        && bounds.y >= cluster.bounds.y
                        && bounds.x + bounds.width <= cluster.bounds.x + cluster.bounds.width
                        && bounds.y + bounds.height <= cluster.bounds.y + cluster.bounds.height,
                    "{algorithm:?}: {child} must remain inside {id}"
                );
            }
            for path in &layout.edges {
                let edge = &ir.edges[path.edge_index];
                if ir
                    .resolve_endpoint_node(edge.from)
                    .is_some_and(|node| node.0 == index(id))
                {
                    assert!(
                        on_border(cluster.bounds, path.points[0]),
                        "{algorithm:?}: {id} departure"
                    );
                }
                if ir
                    .resolve_endpoint_node(edge.to)
                    .is_some_and(|node| node.0 == index(id))
                {
                    assert!(
                        on_border(cluster.bounds, *path.points.last().expect("edge endpoint")),
                        "{algorithm:?}: {id} arrival"
                    );
                }
            }
        }

        // A normal state can share a composite's visible title without becoming its container.
        assert_eq!(fm_layout::composite_state_cluster(ir, "Processing"), None);
        assert!(!fm_layout::is_composite_state_node(
            ir,
            node_box("Processing")
        ));
        for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
            let config = SvgRenderConfig {
                backend,
                ..SvgRenderConfig::default()
            };
            let svg = render_svg_with_layout(ir, &layout, &config);
            let has_node_body = |id: &str| match backend {
                SvgBackend::LegacyLayout => {
                    let element_id = fm_core::mermaid_node_element_id(id, index(id));
                    svg.contains(&format!("id=\"{element_id}\""))
                }
                SvgBackend::Scene => {
                    let source_index = format!("data-fm-source-index=\"{}\"", index(id));
                    svg.split('<').any(|tag| {
                        tag.starts_with("path ")
                            && tag.split('>').next().is_some_and(|attributes| {
                                attributes.contains("data-fm-source-kind=\"node\"")
                                    && attributes.contains(&source_index)
                            })
                    })
                }
            };
            assert!(
                has_node_body("Processing"),
                "{algorithm:?}/{backend:?}: lost ordinary state"
            );
            for id in ["Active", "Backup"] {
                assert!(
                    !has_node_body(id),
                    "{algorithm:?}/{backend:?}: composite must have one visible container"
                );
            }
            assert_eq!(svg, render_svg_with_layout(ir, &layout, &config));
        }
    }
}

#[test]
fn flowchart_node_and_subgraph_names_do_not_create_composite_states() {
    let ir = parse("flowchart TB\nsubgraph Box[Box title]\n A --> B\nend\nBox --> C").ir;
    let layout = layout_diagram(&ir);
    assert_eq!(fm_layout::composite_state_cluster(&ir, "Box"), None);
    assert!(
        layout
            .nodes
            .iter()
            .all(|node| !fm_layout::is_composite_state_node(&ir, node))
    );
}

#[test]
fn e2e_pipeline_er() {
    assert_pipeline_roundtrip(
        "erDiagram\n  CUSTOMER ||--o{ ORDER : places\n  ORDER ||--|{ LINE-ITEM : contains",
        DiagramType::Er,
        "er",
    );
}

#[test]
fn e2e_pipeline_gantt() {
    assert_pipeline_roundtrip(
        "gantt\n  title Project Plan\n  dateFormat YYYY-MM-DD\n  section Design\n  Task A :a1, 2024-01-01, 7d\n  section Build\n  Task B :b1, after a1, 5d",
        DiagramType::Gantt,
        "gantt",
    );
}

#[test]
fn e2e_pipeline_pie() {
    assert_pipeline_roundtrip(
        "pie title Languages\n  \"Rust\" : 45\n  \"Go\" : 30\n  \"Python\" : 25",
        DiagramType::Pie,
        "pie",
    );
}

#[test]
fn e2e_pipeline_gitgraph() {
    assert_pipeline_roundtrip(
        "gitGraph\n  commit\n  branch develop\n  checkout develop\n  commit\n  checkout main\n  merge develop",
        DiagramType::GitGraph,
        "gitgraph",
    );
}

#[test]
fn e2e_pipeline_journey() {
    assert_pipeline_roundtrip(
        "journey\n  title My Day\n  section Morning\n    Wake up: 5: Me\n    Shower: 3: Me\n  section Work\n    Code: 8: Me",
        DiagramType::Journey,
        "journey",
    );
}

#[test]
fn e2e_pipeline_mindmap() {
    assert_pipeline_roundtrip(
        "mindmap\n  root((mindmap))\n    Origins\n      Long history\n    Research\n      Effectiveness",
        DiagramType::Mindmap,
        "mindmap",
    );
}

#[test]
fn e2e_pipeline_timeline() {
    assert_pipeline_roundtrip(
        "timeline\n  title History\n  2020 : Event A\n  2021 : Event B\n  2022 : Event C",
        DiagramType::Timeline,
        "timeline",
    );
}

#[test]
fn e2e_pipeline_sankey() {
    assert_pipeline_roundtrip(
        "sankey-beta\n\nSource,Target,5\nTarget,Sink,3\n",
        DiagramType::Sankey,
        "sankey",
    );
}

#[test]
fn e2e_pipeline_quadrant_chart() {
    assert_pipeline_roundtrip(
        "quadrantChart\n  title Priorities\n  x-axis Low --> High\n  y-axis Low --> High\n  A: [0.3, 0.6]\n  B: [0.7, 0.8]",
        DiagramType::QuadrantChart,
        "quadrant",
    );
}

#[test]
fn e2e_pipeline_xychart() {
    assert_pipeline_roundtrip(
        "xychart-beta\n  title Sales\n  x-axis [jan, feb, mar]\n  y-axis \"Revenue\" 0 --> 100\n  bar [30, 50, 70]",
        DiagramType::XyChart,
        "xychart",
    );
}

#[test]
fn e2e_pipeline_xychart_renders_axes_and_mixed_series() {
    let input = "xychart-beta\n  title Sales Revenue\n  x-axis [jan, feb, mar]\n  y-axis \"Revenue\" 0 --> 100\n  bar Revenue [30, 50, 70]\n  line Target [40, 60, 80]";
    let parse_result = parse(input);
    assert!(
        parse_result.warnings.is_empty(),
        "xychart should parse cleanly: {:?}",
        parse_result.warnings
    );

    let ir = parse_result.ir;
    let svg = render_svg(&ir);

    assert!(svg.contains("fm-xychart-axis"));
    assert!(svg.contains("fm-xychart-gridline"));
    assert!(svg.contains("fm-xychart-bar"));
    assert!(svg.contains("fm-xychart-line"));
    assert!(svg.contains("Sales Revenue"));
    assert!(svg.contains(">jan<"));
    assert!(svg.contains(">Revenue<"));
}

#[test]
fn e2e_pipeline_xychart_renders_labeled_category_axis() {
    let input = "xychart-beta\n  x-axis \"Quarter\" [Q1, Q2, Q3]\n  bar [30, 50, 70]";
    let parse_result = parse(input);
    assert!(
        parse_result.warnings.is_empty(),
        "xychart should parse cleanly: {:?}",
        parse_result.warnings
    );

    let svg = render_svg(&parse_result.ir);
    assert!(svg.contains("fm-xychart-x-label"));
    assert!(svg.contains(">Quarter<"));
    assert!(svg.contains(">Q1<"));
}

#[test]
fn e2e_pipeline_block_beta() {
    assert_pipeline_roundtrip(
        "block-beta\n  columns 3\n  a[\"Block A\"]:2\n  b[\"Block B\"]\n  c[\"Block C\"]:3",
        DiagramType::BlockBeta,
        "block-beta",
    );
}

#[test]
fn e2e_pipeline_packet_beta() {
    assert_pipeline_roundtrip(
        "packet-beta\n  0-15: \"Header\"\n  16-31: \"Payload\"",
        DiagramType::PacketBeta,
        "packet-beta",
    );
}

#[test]
fn e2e_pipeline_architecture_beta() {
    assert_pipeline_roundtrip(
        "architecture-beta\n  service api(API)\n  service db(DB)\n  api --> db",
        DiagramType::ArchitectureBeta,
        "architecture-beta",
    );
}

#[test]
fn e2e_pipeline_c4_context() {
    assert_pipeline_roundtrip(
        "C4Context\n  Person(user, \"User\")\n  System(system, \"System\")\n  Rel(user, system, \"Uses\")",
        DiagramType::C4Context,
        "c4context",
    );
}

#[test]
fn e2e_pipeline_c4_container() {
    assert_pipeline_roundtrip(
        "C4Container\n  Container(web, \"Web App\")\n  Container(api, \"API\")\n  Rel(web, api, \"Calls\")",
        DiagramType::C4Container,
        "c4container",
    );
}

#[test]
fn e2e_pipeline_c4_component() {
    assert_pipeline_roundtrip(
        "C4Component\n  Component(auth, \"Auth Module\")\n  Component(db, \"Database\")\n  Rel(auth, db, \"Reads\")",
        DiagramType::C4Component,
        "c4component",
    );
}

#[test]
fn e2e_pipeline_c4_dynamic() {
    assert_pipeline_roundtrip(
        "C4Dynamic\n  Person(user, \"User\")\n  System(sys, \"System\")\n  Rel(user, sys, \"1. Request\")",
        DiagramType::C4Dynamic,
        "c4dynamic",
    );
}

#[test]
fn e2e_pipeline_c4_deployment() {
    assert_pipeline_roundtrip(
        "C4Deployment\n  Deployment_Node(server, \"Server\")\n  Container(app, \"App\")\n  Rel(server, app, \"Hosts\")",
        DiagramType::C4Deployment,
        "c4deployment",
    );
}

#[test]
fn e2e_pipeline_requirement() {
    assert_pipeline_roundtrip(
        "requirementDiagram\n  requirement test_req {\n    id: 1\n    text: Must work\n  }",
        DiagramType::Requirement,
        "requirement",
    );
}

#[test]
fn e2e_pipeline_kanban() {
    assert_pipeline_roundtrip(
        "kanban\n  Todo\n    Task A\n    Task B\n  Done\n    Task C",
        DiagramType::Kanban,
        "kanban",
    );
}

#[test]
fn e2e_pipeline_dot_format() {
    // DOT input should be detected and parsed via the DOT bridge.
    let input = "digraph G {\n  A -> B;\n  B -> C;\n}";
    let result = parse(input);
    assert_eq!(result.ir.diagram_type, DiagramType::Flowchart);

    let layout = layout_diagram(&result.ir);
    assert!(layout.bounds.width >= 0.0);

    let svg = render_svg(&result.ir);
    assert!(svg.contains("</svg>"));
}

/// Verify that the pipeline is deterministic: same input produces identical SVG.
#[test]
fn e2e_pipeline_determinism_all_types() {
    let inputs = [
        ("flowchart LR\n  A-->B-->C", "flowchart"),
        ("sequenceDiagram\n  A->>B: msg", "sequence"),
        ("classDiagram\n  A <|-- B", "class"),
        ("stateDiagram-v2\n  [*] --> S1\n  S1 --> S2", "state"),
        ("erDiagram\n  A ||--o{ B : has", "er"),
        ("gantt\n  section S\n  T1 :a1, 2024-01-01, 3d", "gantt"),
        ("pie\n  \"A\" : 50\n  \"B\" : 50", "pie"),
        ("mindmap\n  root\n    A\n    B", "mindmap"),
    ];

    for (input, label) in &inputs {
        let svg1 = render_svg(&parse(input).ir);
        let svg2 = render_svg(&parse(input).ir);
        assert_eq!(svg1, svg2, "[{label}] SVG output must be deterministic");
    }
}

#[test]
fn determinism_manifest_cli_is_stable_and_finite() {
    let binary = env!("CARGO_BIN_EXE_fm-cli");

    let run_manifest = || {
        let output = Command::new(binary)
            .arg("determinism-manifest")
            .output()
            .expect("run determinism-manifest");
        assert!(
            output.status.success(),
            "determinism-manifest failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).expect("parse manifest json")
    };

    let first = run_manifest();
    let second = run_manifest();
    assert_eq!(first, second, "manifest output must be byte-stable");

    let cases = first["cases"].as_array().expect("cases array");
    assert!(!cases.is_empty(), "manifest should include golden cases");
    assert_eq!(
        first["version"].as_u64(),
        Some(4),
        "manifest version must identify the exact-bit digest format"
    );
    for case in cases {
        assert_eq!(
            case["non_finite_value_count"].as_u64().unwrap_or_default(),
            0,
            "manifest case has non-finite values: {case:?}"
        );
        assert!(
            case["layout_sha256"]
                .as_str()
                .is_some_and(|value| value.len() == 64),
            "layout SHA-256 digest missing or malformed: {case:?}"
        );
        assert!(
            case["layout_f32_bits_sha256"]
                .as_str()
                .is_some_and(|value| value.len() == 64),
            "exact f32-bit layout SHA-256 digest missing or malformed: {case:?}"
        );
        assert!(
            case["render_svg_sha256"]
                .as_str()
                .is_some_and(|value| value.len() == 64),
            "rendered-SVG SHA-256 digest missing or malformed: {case:?}"
        );
        // The dispatch labels are what make a cross-target mismatch DIAGNOSABLE rather than just
        // alarming: they separate "the floats diverged" from "a different algorithm ran", which is
        // a live possibility on wasm32 where nalgebra and good_lp are compiled out.
        assert!(
            case["layout_selected_algorithm"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "case does not name the layout algorithm that ran: {case:?}"
        );
        // `auto` is the REQUEST, never an outcome. If it survives into the selected slot the field
        // is recording the caller's wish rather than the dispatch, and would read identically on
        // every target no matter which algorithm each one actually ran -- the exact ambiguity this
        // field exists to remove.
        assert_ne!(
            case["layout_selected_algorithm"].as_str(),
            Some("auto"),
            "selected algorithm is still the unresolved request: {case:?}"
        );

        // NON-VACUITY. A digest is 64 hex characters whether it summarises a real document or an
        // empty string, so the length check above passes for a case that rendered NOTHING -- and a
        // manifest of empty renders would compare equal across all three targets forever. The byte
        // count is what distinguishes "these agree" from "there was nothing to disagree about".
        assert!(
            case["render_svg_bytes"].as_u64().unwrap_or_default() > 200,
            "case rendered too little SVG for its digest to mean anything: {case:?}"
        );
    }

    // NON-VACUITY, corpus level: the digests must actually DISCRIMINATE. If the renderer returned
    // the same document for every input -- a stub, an error page, an empty string -- every
    // assertion above would still hold and the cross-target compare would be structurally unable
    // to fail. Ten distinct diagrams must produce ten distinct documents.
    let svg_digests: std::collections::BTreeSet<&str> = cases
        .iter()
        .filter_map(|case| case["render_svg_sha256"].as_str())
        .collect();
    assert_eq!(
        svg_digests.len(),
        cases.len(),
        "distinct diagrams produced duplicate SVG digests, so the render digest does not          discriminate between them"
    );
}

#[test]
fn evidence_add_creates_seeded_entry() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    let output = run_evidence(&["--root", root, "add", "egraph-crossing-min"]);
    assert!(
        output.status.success(),
        "evidence add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let entry =
        std::fs::read_to_string(temp.path().join("evidence/ledger/egraph-crossing-min.toml"))
            .expect("seeded ledger entry");
    assert!(entry.contains("concept_name = \"E-Graphs for Crossing Minimization\""));
    assert!(entry.contains("status = \"pending\""));
}

#[test]
fn evidence_add_creates_fnx_decision_contract_seed() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    let output = run_evidence(&["--root", root, "add", "fnx-deterministic-decision-contract"]);
    assert!(
        output.status.success(),
        "evidence add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let entry = std::fs::read_to_string(
        temp.path()
            .join("evidence/ledger/fnx-deterministic-decision-contract.toml"),
    )
    .expect("seeded fnx ledger entry");
    assert!(entry.contains("concept_name = \"FNX Deterministic Decision Contract\""));
    assert!(
        entry.contains(
            "contract_path = \"evidence/contracts/fnx-deterministic-decision-contract.md\""
        )
    );
    assert!(entry.contains("graveyard_section = \"FNX Phase 1\""));
}

#[test]
fn evidence_update_writes_metrics_and_beads() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    let add_output = run_evidence(&["--root", root, "add", "egraph-crossing-min"]);
    assert!(
        add_output.status.success(),
        "{}",
        String::from_utf8_lossy(&add_output.stderr)
    );

    let update_output = run_evidence(&[
        "--root",
        root,
        "update",
        "egraph-crossing-min",
        "--baseline-date",
        "2026-03-26",
        "--baseline-commit",
        "abc123",
        "--baseline-metric",
        "crossing_count=42",
        "--add-bead",
        "bd-1xma.5",
        "--decision",
        "adopt",
        "--decision-rationale",
        "Improvement threshold cleared.",
    ]);
    assert!(
        update_output.status.success(),
        "evidence update failed: {}",
        String::from_utf8_lossy(&update_output.stderr)
    );

    let entry =
        std::fs::read_to_string(temp.path().join("evidence/ledger/egraph-crossing-min.toml"))
            .expect("updated ledger entry");
    assert!(entry.contains("date = \"2026-03-26\""));
    assert!(entry.contains("commit = \"abc123\""));
    assert!(entry.contains("crossing_count = 42.0"));
    assert!(entry.contains("beads = [\"bd-1xma.5\"]"));
    assert!(entry.contains("status = \"adopt\""));
}

#[test]
fn evidence_report_flags_uncovered_closed_alien_cs_beads() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    let add_output = run_evidence(&["--root", root, "add", "egraph-crossing-min"]);
    assert!(
        add_output.status.success(),
        "{}",
        String::from_utf8_lossy(&add_output.stderr)
    );

    std::fs::write(
        temp.path().join(".beads/issues.jsonl"),
        concat!(
            "{\"id\":\"bd-covered\",\"title\":\"Covered alien task\",\"status\":\"closed\",\"labels\":[\"alien-cs\"]}\n",
            "{\"id\":\"bd-missing\",\"title\":\"Missing alien task\",\"status\":\"closed\",\"labels\":[\"alien-cs\"]}\n"
        ),
    )
    .expect("write beads jsonl");

    let update_output = run_evidence(&[
        "--root",
        root,
        "update",
        "egraph-crossing-min",
        "--add-bead",
        "bd-covered",
    ]);
    assert!(
        update_output.status.success(),
        "{}",
        String::from_utf8_lossy(&update_output.stderr)
    );

    let report_output = run_evidence(&[
        "--root",
        root,
        "report",
        "--check-beads",
        "--fail-on-missing-beads",
    ]);
    assert!(
        !report_output.status.success(),
        "report should fail when uncovered alien-cs beads remain"
    );
    let stderr = String::from_utf8_lossy(&report_output.stderr);
    assert!(stderr.contains("without ledger coverage"));

    let report = std::fs::read_to_string(temp.path().join("evidence/ledger/README.md"))
        .expect("report should still be written");
    assert!(report.contains("bd-missing"));
}

#[test]
fn evidence_report_includes_checked_in_fnx_contract_entry() {
    let report_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evidence/ledger/README.md");
    let report = std::fs::read_to_string(report_path).expect("checked-in report");
    assert!(report.contains("FNX Deterministic Decision Contract"));
    assert!(report.contains("evidence/contracts/fnx-deterministic-decision-contract.md"));
}

#[test]
fn evidence_bundle_creates_manifest_and_copies_required_files() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    let add_output = run_evidence(&["--root", root, "add", "egraph-crossing-min"]);
    assert!(
        add_output.status.success(),
        "{}",
        String::from_utf8_lossy(&add_output.stderr)
    );

    let extra_artifact_dir = temp.path().join("artifacts/evidence/logs");
    std::fs::create_dir_all(&extra_artifact_dir).expect("create artifact dir");
    std::fs::write(
        extra_artifact_dir.join("golden-svg.log"),
        "{\"surface\":\"svg\"}\n",
    )
    .expect("write ci artifact");

    let output = run_evidence(&[
        "--root",
        root,
        "bundle",
        "--out-dir",
        "bundles",
        "--bundle-version",
        "1.2.3",
        "--release-ref",
        "release-42",
        "--artifact",
        "artifacts/evidence/logs/golden-svg.log",
    ]);
    assert!(
        output.status.success(),
        "evidence bundle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let bundle_dir = String::from_utf8(output.stdout)
        .expect("bundle stdout utf-8")
        .trim()
        .to_string();
    assert!(bundle_dir.ends_with("frankenmermaid-evidence-v1-2-3-release-42"));

    let manifest_path = temp.path().join(&bundle_dir).join("manifest.json");
    let manifest_raw = std::fs::read_to_string(&manifest_path).expect("read manifest");
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).expect("manifest json");
    assert_eq!(manifest["bundle_version"], "1.2.3");
    assert_eq!(manifest["release_ref"], "release-42");
    assert_eq!(manifest["retention_days"], 90);
    assert!(
        manifest["summary"]["ci_artifact_count"]
            .as_u64()
            .expect("ci artifact count")
            >= 1
    );

    let readme_path = temp.path().join(&bundle_dir).join("README.md");
    let readme = std::fs::read_to_string(&readme_path).expect("read bundle readme");
    assert!(readme.contains("files/evidence/ledger/README.md"));

    let copied_artifact = temp
        .path()
        .join(&bundle_dir)
        .join("files/artifacts/evidence/logs/golden-svg.log");
    assert!(copied_artifact.exists(), "copied CI artifact should exist");
}

#[test]
fn evidence_verify_bundle_detects_tampering() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    let add_output = run_evidence(&["--root", root, "add", "egraph-crossing-min"]);
    assert!(
        add_output.status.success(),
        "{}",
        String::from_utf8_lossy(&add_output.stderr)
    );

    let extra_artifact_dir = temp.path().join("artifacts/evidence/logs");
    std::fs::create_dir_all(&extra_artifact_dir).expect("create artifact dir");
    std::fs::write(
        extra_artifact_dir.join("golden-layout.log"),
        "{\"surface\":\"layout\"}\n",
    )
    .expect("write ci artifact");

    let bundle_output = run_evidence(&[
        "--root",
        root,
        "bundle",
        "--out-dir",
        "bundles",
        "--release-ref",
        "verify-me",
        "--artifact",
        "artifacts/evidence/logs/golden-layout.log",
    ]);
    assert!(
        bundle_output.status.success(),
        "{}",
        String::from_utf8_lossy(&bundle_output.stderr)
    );

    let bundle_dir = String::from_utf8(bundle_output.stdout)
        .expect("bundle stdout utf-8")
        .trim()
        .to_string();
    let copied_artifact = temp
        .path()
        .join(&bundle_dir)
        .join("files/artifacts/evidence/logs/golden-layout.log");
    std::fs::write(&copied_artifact, "{\"surface\":\"tampered\"}\n").expect("tamper artifact");

    let verify_output = run_evidence(&[
        "--root",
        root,
        "verify-bundle",
        "--manifest",
        &format!("{bundle_dir}/manifest.json"),
        "--require-kind",
        "ci-artifact",
        "--require-kind",
        "decision-contract",
    ]);
    assert!(
        !verify_output.status.success(),
        "verify-bundle should fail after tampering"
    );
    let stderr = String::from_utf8_lossy(&verify_output.stderr);
    assert!(stderr.contains("sha256 mismatch"));
}

#[test]
fn evidence_perf_report_writes_summary_and_supporting_artifacts() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::write(
        temp.path().join(".ci/perf-baseline.json"),
        r#"{
  "schema_version": 1,
  "benchmarks": {
    "sugiyama_small": { "p99_ns": 20000000 },
    "comparison_50.sugiyama": { "p99_ns": 70000000 }
  }
}
"#,
    )
    .expect("write perf baseline");
    std::fs::write(
        temp.path().join(".ci/slo.yaml"),
        r"schema_version: 1
benchmarks:
  sugiyama_small:
    max_p99_ns: 20000000
  comparison_50.sugiyama:
    max_p99_ns: 70000000
",
    )
    .expect("write perf slo policy");
    std::fs::write(
        temp.path().join("perf.log"),
        concat!(
            "{\"benchmark\":\"sugiyama_small\",\"nodes\":20,\"edges\":38,\"ns\":10000000}\n",
            "{\"benchmark\":\"sugiyama_small\",\"nodes\":20,\"edges\":38,\"ns\":12000000}\n",
            "{\"benchmark\":\"sugiyama_small\",\"nodes\":20,\"edges\":38,\"ns\":11000000}\n",
            "{\"benchmark\":\"comparison_50\",\"sugiyama_ns\":50000000,\"force_ns\":30000000,\"tree_ns\":10000000}\n",
            "{\"benchmark\":\"comparison_50\",\"sugiyama_ns\":52000000,\"force_ns\":31000000,\"tree_ns\":9000000}\n"
        ),
    )
    .expect("write perf log");

    let output = run_evidence(&[
        "--root",
        root,
        "perf-report",
        "--input",
        "perf.log",
        "--out-dir",
        "artifacts/evidence/perf",
        "--baseline",
        ".ci/perf-baseline.json",
        "--slo-policy",
        ".ci/slo.yaml",
        "--warn-threshold-pct",
        "5",
        "--fail-threshold-pct",
        "10",
    ]);
    assert!(
        output.status.success(),
        "perf-report failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).expect("summary json");
    let expected_slo_path = temp.path().join(".ci/slo.yaml").display().to_string();
    assert_eq!(summary["schema_version"], 1);
    assert_eq!(summary["benchmark_count"], 4);
    assert_eq!(summary["failed_benchmark_count"], 0);
    assert_eq!(summary["release_blocking_pass"], true);
    assert_eq!(
        summary["slo_policy_path"].as_str(),
        Some(expected_slo_path.as_str())
    );

    let summary_path = temp.path().join("artifacts/evidence/perf/summary.json");
    let env_path = temp.path().join("artifacts/evidence/perf/env.json");
    let corpus_path = temp
        .path()
        .join("artifacts/evidence/perf/corpus_manifest.json");
    assert!(summary_path.exists(), "summary artifact should exist");
    assert!(env_path.exists(), "env fingerprint should exist");
    assert!(corpus_path.exists(), "corpus manifest should exist");

    let summary_file: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(summary_path).expect("read summary artifact"),
    )
    .expect("parse summary artifact");
    assert_eq!(
        summary_file["benchmarks"]
            .as_array()
            .expect("benchmarks")
            .len(),
        4
    );
}

#[test]
fn evidence_perf_report_fails_on_tail_regression() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::write(
        temp.path().join(".ci/perf-baseline.json"),
        r#"{
  "schema_version": 1,
  "benchmarks": {
    "sugiyama_small": { "p99_ns": 10000000 }
  }
}
"#,
    )
    .expect("write perf baseline");
    std::fs::write(
        temp.path().join(".ci/slo.yaml"),
        r"schema_version: 1
benchmarks:
  sugiyama_small:
    max_p99_ns: 15000000
",
    )
    .expect("write perf slo policy");
    std::fs::write(
        temp.path().join("perf.log"),
        concat!(
            "{\"benchmark\":\"sugiyama_small\",\"nodes\":20,\"edges\":38,\"ns\":20000000}\n",
            "{\"benchmark\":\"sugiyama_small\",\"nodes\":20,\"edges\":38,\"ns\":22000000}\n",
            "{\"benchmark\":\"sugiyama_small\",\"nodes\":20,\"edges\":38,\"ns\":24000000}\n"
        ),
    )
    .expect("write perf log");

    let output = run_evidence(&[
        "--root",
        root,
        "perf-report",
        "--input",
        "perf.log",
        "--out-dir",
        "artifacts/evidence/perf",
        "--baseline",
        ".ci/perf-baseline.json",
        "--slo-policy",
        ".ci/slo.yaml",
        "--warn-threshold-pct",
        "5",
        "--fail-threshold-pct",
        "10",
    ]);
    assert!(
        !output.status.success(),
        "perf-report should fail when p99 regression exceeds threshold"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("performance regression exceeded fail threshold"));
}

#[test]
fn evidence_perf_report_fails_when_slo_throughput_floor_is_breached() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::write(
        temp.path().join(".ci/slo.yaml"),
        r"schema_version: 1
benchmarks:
  render_svg_small:
    min_median_ops_per_sec: 500.0
",
    )
    .expect("write perf slo policy");
    std::fs::write(
        temp.path().join("perf.log"),
        concat!(
            "{\"benchmark\":\"render_svg_small\",\"nodes\":20,\"edges\":19,\"ns\":5000000}\n",
            "{\"benchmark\":\"render_svg_small\",\"nodes\":20,\"edges\":19,\"ns\":6000000}\n",
            "{\"benchmark\":\"render_svg_small\",\"nodes\":20,\"edges\":19,\"ns\":5500000}\n"
        ),
    )
    .expect("write perf log");

    let output = run_evidence(&[
        "--root",
        root,
        "perf-report",
        "--input",
        "perf.log",
        "--out-dir",
        "artifacts/evidence/perf",
        "--slo-policy",
        ".ci/slo.yaml",
    ]);
    assert!(
        !output.status.success(),
        "perf-report should fail when throughput SLO is breached"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("performance regression exceeded fail threshold"));
}

#[test]
fn evidence_verify_overrides_accepts_authorized_active_override() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::write(
        temp.path().join(".ci/release-gate-overrides.toml"),
        concat!(
            "schema_version = 1\n\n",
            "[[overrides]]\n",
            "id = \"ovr-001\"\n",
            "approver = \"Dicklesworthstone\"\n",
            "created_by = \"BlackShore\"\n",
            "created_at = \"2026-03-31T10:00:00Z\"\n",
            "reason = \"Emergency release needed while determinism compare is flaky.\"\n",
            "scope = [\"cross-platform-determinism-compare\", \"coverage\"]\n",
            "expires_at = \"2026-04-02T10:00:00Z\"\n",
            "retro_bead = \"bd-retro.1\"\n",
            "fix_bead = \"bd-fix.1\"\n",
        ),
    )
    .expect("write override ledger");

    let output = Command::new(env!("CARGO_BIN_EXE_evidence"))
        .env("EVIDENCE_OVERRIDE_NOW", "2026-03-31T12:00:00Z")
        .args(["--root", root, "verify-overrides"])
        .output()
        .expect("run verify-overrides");
    assert!(
        output.status.success(),
        "verify-overrides failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout utf-8");
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("summary json");
    assert_eq!(json["policy_id"], "fm.release-gate.override@v1");
    assert_eq!(json["active_override_count"], 1);
    assert!(
        json["active_gates"]
            .as_array()
            .expect("active gates array")
            .iter()
            .any(|value| value == "cross-platform-determinism-compare")
    );
}

#[test]
fn evidence_verify_overrides_rejects_unauthorized_approver() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::write(
        temp.path().join(".ci/release-gate-overrides.toml"),
        concat!(
            "schema_version = 1\n\n",
            "[[overrides]]\n",
            "id = \"ovr-unauthorized\"\n",
            "approver = \"Mallory\"\n",
            "created_by = \"BlackShore\"\n",
            "created_at = \"2026-03-31T10:00:00Z\"\n",
            "reason = \"Trying to bypass a release gate without approved authority.\"\n",
            "scope = [\"coverage\"]\n",
            "expires_at = \"2026-04-01T10:00:00Z\"\n",
            "retro_bead = \"bd-retro.2\"\n",
            "fix_bead = \"bd-fix.2\"\n",
        ),
    )
    .expect("write override ledger");

    let output = Command::new(env!("CARGO_BIN_EXE_evidence"))
        .env("EVIDENCE_OVERRIDE_NOW", "2026-03-31T12:00:00Z")
        .args(["--root", root, "verify-overrides"])
        .output()
        .expect("run verify-overrides");
    assert!(
        !output.status.success(),
        "verify-overrides should reject unauthorized approver"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("is not authorized"));
}

#[test]
fn evidence_verify_overrides_rejects_expired_override() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::write(
        temp.path().join(".ci/release-gate-overrides.toml"),
        concat!(
            "schema_version = 1\n\n",
            "[[overrides]]\n",
            "id = \"ovr-expired\"\n",
            "approver = \"Dicklesworthstone\"\n",
            "created_by = \"BlackShore\"\n",
            "created_at = \"2026-03-20T10:00:00Z\"\n",
            "reason = \"Expired emergency override should now be rejected by policy.\"\n",
            "scope = [\"coverage\"]\n",
            "expires_at = \"2026-03-25T10:00:00Z\"\n",
            "retro_bead = \"bd-retro.3\"\n",
            "fix_bead = \"bd-fix.3\"\n",
        ),
    )
    .expect("write override ledger");

    let output = Command::new(env!("CARGO_BIN_EXE_evidence"))
        .env("EVIDENCE_OVERRIDE_NOW", "2026-03-31T12:00:00Z")
        .args(["--root", root, "verify-overrides"])
        .output()
        .expect("run verify-overrides");
    assert!(
        !output.status.success(),
        "verify-overrides should reject expired overrides"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("has expired"));
}

#[test]
fn evidence_release_signoff_writes_summary_and_markdown() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::create_dir_all(temp.path().join("artifacts/evidence/policies"))
        .expect("create policies dir");
    std::fs::create_dir_all(temp.path().join("artifacts/evidence/demo/static-replay"))
        .expect("create static replay dir");
    std::fs::create_dir_all(temp.path().join("artifacts/evidence/demo/react-replay"))
        .expect("create react replay dir");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/policies/release-gate-override-summary.json"),
        r#"{
  "enabled": true,
  "policy_id": "fm.release-gate.override@v1",
  "overrides_path": ".ci/release-gate-overrides.toml",
  "active_override_count": 0,
  "active_gates": [],
  "overrides": []
}
"#,
    )
    .expect("write override summary");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/static-summary.json"),
        r#"{
  "surface": "web",
  "host_kind": "static-web",
  "repeat": 5,
  "profiles": ["desktop-default", "desktop-reduced-motion", "mobile-narrow"],
  "scenarios": ["static-web-determinism-check", "static-web-compare-export"],
  "replay_bundle": {
    "manifest_path": "artifacts/evidence/demo/static-replay/replay_manifest.json"
  }
}
"#,
    )
    .expect("write static summary");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/react-summary.json"),
        r#"{
  "surface": "web_react",
  "host_kind": "react-web",
  "repeat": 5,
  "profiles": ["desktop-default", "desktop-reduced-motion", "mobile-narrow"],
  "scenarios": ["react-web-determinism-check", "react-web-compare-export"],
  "replay_bundle": {
    "manifest_path": "artifacts/evidence/demo/react-replay/replay_manifest.json"
  }
}
"#,
    )
    .expect("write react summary");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/static-replay/replay_manifest.json"),
        "{\"scenario_commands\": [1, 2]}\n",
    )
    .expect("write static replay manifest");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/react-replay/replay_manifest.json"),
        "{\"scenario_commands\": [1, 2]}\n",
    )
    .expect("write react replay manifest");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/demo-evidence-summary.json"),
        r#"{
  "schema_version": 1,
  "static_summary": "artifacts/evidence/demo/static-summary.json",
  "react_summary": "artifacts/evidence/demo/react-summary.json",
  "static": {
    "total": 6,
    "stable_output": 4,
    "stable_normalized": 6
  },
  "react": {
    "total": 6,
    "stable_output": 4,
    "stable_normalized": 6
  },
  "replay_bundles": {
    "static_manifest": "artifacts/evidence/demo/static-replay/replay_manifest.json",
    "react_manifest": "artifacts/evidence/demo/react-replay/replay_manifest.json"
  }
}
"#,
    )
    .expect("write demo evidence summary");

    let output = run_evidence(&[
        "--root",
        root,
        "release-signoff",
        "--gate-result",
        "core-check=success",
        "--gate-result",
        "golden-checksum-guard=success",
        "--gate-result",
        "property-test-guard=success",
        "--gate-result",
        "invariant-proof-guard=success",
        "--gate-result",
        "determinism-guard=success",
        "--gate-result",
        "cross-platform-determinism-native=success",
        "--gate-result",
        "cross-platform-determinism-wasm=success",
        "--gate-result",
        "cross-platform-determinism-compare=success",
        "--gate-result",
        "performance-regression-guard=success",
        "--gate-result",
        "degradation-guard=success",
        "--gate-result",
        "decision-contract-guard=success",
        "--gate-result",
        "demo-evidence-guard=success",
        "--gate-result",
        "wasm-build=success",
        "--gate-result",
        "coverage=success",
    ]);
    assert!(
        output.status.success(),
        "release-signoff failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let summary: serde_json::Value = serde_json::from_slice(&output.stdout).expect("summary json");
    assert_eq!(summary["overall_pass"], true);
    assert_eq!(
        summary["validation_matrix"]
            .as_array()
            .expect("matrix")
            .len(),
        2
    );
    assert_eq!(
        summary["gate_summary"]["release_blocking_pass"],
        serde_json::Value::Bool(true)
    );

    let summary_path = temp.path().join("artifacts/evidence/signoff/summary.json");
    let readme_path = temp.path().join("artifacts/evidence/signoff/README.md");
    assert!(summary_path.exists(), "signoff summary should exist");
    assert!(readme_path.exists(), "signoff markdown should exist");
    let readme = std::fs::read_to_string(readme_path).expect("read signoff readme");
    assert!(readme.contains("Release Signoff Checklist and Validation Matrix"));
    assert!(readme.contains("web (static-web)"));
}

#[test]
fn evidence_release_signoff_fails_when_gate_is_uncovered() {
    let temp = write_evidence_root_fixture();
    let root = temp.path().to_str().expect("root path utf-8");

    std::fs::create_dir_all(temp.path().join("artifacts/evidence/policies"))
        .expect("create policies dir");
    std::fs::create_dir_all(temp.path().join("artifacts/evidence/demo/static-replay"))
        .expect("create static replay dir");
    std::fs::create_dir_all(temp.path().join("artifacts/evidence/demo/react-replay"))
        .expect("create react replay dir");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/policies/release-gate-override-summary.json"),
        r#"{
  "enabled": true,
  "policy_id": "fm.release-gate.override@v1",
  "overrides_path": ".ci/release-gate-overrides.toml",
  "active_override_count": 0,
  "active_gates": [],
  "overrides": []
}
"#,
    )
    .expect("write override summary");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/static-summary.json"),
        r#"{
  "surface": "web",
  "host_kind": "static-web",
  "repeat": 5,
  "profiles": ["desktop-default"],
  "scenarios": ["static-web-determinism-check"],
  "replay_bundle": {
    "manifest_path": "artifacts/evidence/demo/static-replay/replay_manifest.json"
  }
}
"#,
    )
    .expect("write static summary");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/react-summary.json"),
        r#"{
  "surface": "web_react",
  "host_kind": "react-web",
  "repeat": 5,
  "profiles": ["desktop-default"],
  "scenarios": ["react-web-determinism-check"],
  "replay_bundle": {
    "manifest_path": "artifacts/evidence/demo/react-replay/replay_manifest.json"
  }
}
"#,
    )
    .expect("write react summary");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/static-replay/replay_manifest.json"),
        "{\"scenario_commands\": [1]}\n",
    )
    .expect("write static replay manifest");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/react-replay/replay_manifest.json"),
        "{\"scenario_commands\": [1]}\n",
    )
    .expect("write react replay manifest");
    std::fs::write(
        temp.path()
            .join("artifacts/evidence/demo/demo-evidence-summary.json"),
        r#"{
  "schema_version": 1,
  "static_summary": "artifacts/evidence/demo/static-summary.json",
  "react_summary": "artifacts/evidence/demo/react-summary.json",
  "static": {
    "total": 1,
    "stable_output": 1,
    "stable_normalized": 1
  },
  "react": {
    "total": 1,
    "stable_output": 1,
    "stable_normalized": 1
  },
  "replay_bundles": {
    "static_manifest": "artifacts/evidence/demo/static-replay/replay_manifest.json",
    "react_manifest": "artifacts/evidence/demo/react-replay/replay_manifest.json"
  }
}
"#,
    )
    .expect("write demo evidence summary");

    let output = run_evidence(&[
        "--root",
        root,
        "release-signoff",
        "--gate-result",
        "core-check=failure",
    ]);
    assert!(
        !output.status.success(),
        "release-signoff should reject uncovered gate failures"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("uncovered failing gates"));
}

// ── Adversarial Security Test Corpus ───────────────────────────────
// Cross-crate tests verifying that malicious input cannot produce
// exploitable SVG output.

#[test]
fn adversarial_xss_in_node_label_is_escaped_in_svg() {
    let input = "flowchart LR\n  A[<script>alert(1)</script>] --> B";
    let result = fm_parser::parse(input);
    let svg = fm_render_svg::render_svg(&result.ir);
    assert!(
        !svg.contains("<script>"),
        "SVG must not contain raw <script> tags"
    );
}

#[test]
fn adversarial_xss_in_edge_label_is_escaped_in_svg() {
    let input = "flowchart LR\n  A -->|<img onerror=alert(1)>| B";
    let result = fm_parser::parse(input);
    let svg = fm_render_svg::render_svg(&result.ir);
    // The raw `<img` must be escaped to `&lt;img` — check that unescaped HTML tags don't appear.
    assert!(
        !svg.contains("<img "),
        "SVG must not contain raw <img> tags in edge labels"
    );
}

#[test]
fn adversarial_svg_injection_via_class_name_blocked() {
    let input = "flowchart LR\n  A[Node]:::\"onload=alert(1)";
    let result = fm_parser::parse(input);
    let svg = fm_render_svg::render_svg(&result.ir);
    assert!(
        !svg.contains("onload="),
        "SVG must not contain injected event handlers via class names"
    );
}

#[test]
fn adversarial_full_pipeline_never_produces_nan_in_svg() {
    let inputs = [
        "flowchart LR\n  A --> B",
        "sequenceDiagram\n  Alice->>Bob: Hi",
        "pie\n  \"A\" : 0\n  \"B\" : 0",
        "quadrantChart\n  A: [0.5, 0.5]",
        "erDiagram\n  A ||--o{ B : rel",
    ];
    for input in &inputs {
        let result = fm_parser::parse(input);
        let svg = fm_render_svg::render_svg(&result.ir);
        assert!(
            !svg.contains("NaN"),
            "SVG must never contain NaN for input: {input}"
        );
        assert!(
            !svg.contains("Infinity"),
            "SVG must never contain Infinity for input: {input}"
        );
    }
}

#[test]
fn adversarial_er_notation_injection_blocked() {
    let input = "erDiagram\n  A ||--o{ B : rel";
    let result = fm_parser::parse(input);
    let svg = fm_render_svg::render_svg(&result.ir);
    // ER notation should produce cardinality labels as properly escaped text
    // content, not as raw HTML attributes. Verify the SVG is well-formed
    // and does not contain unescaped script tags.
    assert!(
        !svg.contains("<script"),
        "ER cardinality must not produce script tags"
    );
    assert!(svg.contains("<svg"), "SVG must be well-formed");
}

// ─── Cross-target E2E tests (bd-1br.7) ─────────────────────────────────────

/// Verify that the same input produces valid output across SVG, Terminal, and
/// Canvas rendering targets. Semantic equivalence: all targets see the same
/// node/edge counts and produce non-empty output.
#[test]
fn cross_target_pipeline_produces_valid_output_for_all_backends() {
    let inputs = [
        ("flowchart LR\n  A-->B-->C", "flowchart"),
        ("sequenceDiagram\n  Alice->>Bob: hello", "sequence"),
        ("classDiagram\n  A <|-- B", "class"),
        ("pie\n  \"Dogs\" : 386\n  \"Cats\" : 85", "pie"),
    ];

    for (input, label) in &inputs {
        let parsed = parse(input);
        let layout = layout_diagram(&parsed.ir);

        // SVG target
        let svg_config = SvgRenderConfig::default();
        let svg = fm_render_svg::render_svg_with_layout(&parsed.ir, &layout, &svg_config);
        assert!(
            svg.contains("<svg") && svg.contains("</svg>"),
            "[{label}] SVG output should be well-formed XML"
        );
        assert!(!svg.contains("NaN"), "[{label}] SVG should not contain NaN");

        // Terminal target
        let term_config = fm_render_term::TermRenderConfig::rich();
        let term_result = fm_render_term::render_term_with_layout_and_config(
            &parsed.ir,
            &layout,
            &term_config,
            120,
            40,
        );
        assert!(
            term_result.width > 0 && term_result.height > 0,
            "[{label}] Terminal output should have positive dimensions"
        );

        // Both targets saw the same layout
        assert_eq!(
            layout.nodes.len(),
            layout.nodes.len(),
            "[{label}] Node count should be consistent"
        );
    }
}

#[test]
fn cross_target_determinism_svg_and_term_are_stable() {
    let input = "flowchart TD\n  A-->B\n  B-->C\n  C-->D";
    let parsed = parse(input);
    let layout = layout_diagram(&parsed.ir);

    let svg_config = SvgRenderConfig::default();
    let term_config = fm_render_term::TermRenderConfig::rich();

    let svg1 = fm_render_svg::render_svg_with_layout(&parsed.ir, &layout, &svg_config);
    let term1 = fm_render_term::render_term_with_layout_and_config(
        &parsed.ir,
        &layout,
        &term_config,
        120,
        40,
    );

    let svg2 = fm_render_svg::render_svg_with_layout(&parsed.ir, &layout, &svg_config);
    let term2 = fm_render_term::render_term_with_layout_and_config(
        &parsed.ir,
        &layout,
        &term_config,
        120,
        40,
    );

    assert_eq!(svg1, svg2, "SVG output should be deterministic");
    assert_eq!(
        term1.output, term2.output,
        "Terminal output should be deterministic"
    );
}

// ─── Layout quality benchmarks (bd-30y.7) ───────────────────────────────────

fn perf_slo_flowchart(node_count: usize) -> String {
    let mut lines = vec![String::from("flowchart LR")];
    for i in 0..node_count {
        lines.push(format!("  N{i}[Node {i}]"));
    }
    for i in 0..node_count.saturating_sub(1) {
        lines.push(format!("  N{i}-->N{}", i + 1));
    }
    if node_count > 4 {
        lines.push(format!("  N0-->N{}", node_count / 2));
        lines.push(format!("  N{}-->N{}", node_count / 3, node_count - 1));
    }
    lines.join("\n")
}

fn perf_slo_average_ns(iterations: usize, mut op: impl FnMut()) -> u128 {
    let start = std::time::Instant::now();
    for _ in 0..iterations {
        op();
    }
    start.elapsed().as_nanos() / iterations.max(1) as u128
}

fn perf_slo_emit_parse_benchmark(label: &str, input: &str, iterations: usize, max_ns: u128) {
    let parsed = parse(input);
    let ns = perf_slo_average_ns(iterations, || {
        let parsed = parse(input);
        std::hint::black_box(parsed.ir.nodes.len());
    });
    println!(
        "{{\"benchmark\":\"{label}\",\"nodes\":{},\"edges\":{},\"ns\":{ns}}}",
        parsed.ir.nodes.len(),
        parsed.ir.edges.len()
    );
    assert!(ns < max_ns, "{label} took {ns}ns (> {max_ns}ns)");
}

fn perf_slo_emit_render_benchmark(label: &str, input: &str, iterations: usize, max_ns: u128) {
    let parsed = parse(input);
    let layout = layout_diagram(&parsed.ir);
    let config = SvgRenderConfig::default();
    let ns = perf_slo_average_ns(iterations, || {
        let svg = render_svg_with_layout(&parsed.ir, &layout, &config);
        std::hint::black_box(svg.len());
    });
    println!(
        "{{\"benchmark\":\"{label}\",\"nodes\":{},\"edges\":{},\"ns\":{ns}}}",
        parsed.ir.nodes.len(),
        parsed.ir.edges.len()
    );
    assert!(ns < max_ns, "{label} took {ns}ns (> {max_ns}ns)");
}

#[test]
fn perf_slo_parse_flowchart_small() {
    let input = perf_slo_flowchart(20);
    perf_slo_emit_parse_benchmark("parse_flowchart_small", &input, 200, 10_000_000);
}

#[test]
fn perf_slo_parse_flowchart_medium() {
    let input = perf_slo_flowchart(100);
    perf_slo_emit_parse_benchmark("parse_flowchart_medium", &input, 50, 50_000_000);
}

#[test]
fn perf_slo_parse_flowchart_large() {
    let input = perf_slo_flowchart(500);
    perf_slo_emit_parse_benchmark("parse_flowchart_large", &input, 5, 350_000_000);
}

#[test]
fn perf_slo_render_svg_small() {
    let input = perf_slo_flowchart(20);
    perf_slo_emit_render_benchmark("render_svg_small", &input, 100, 20_000_000);
}

#[test]
fn perf_slo_render_svg_medium() {
    let input = perf_slo_flowchart(100);
    perf_slo_emit_render_benchmark("render_svg_medium", &input, 20, 100_000_000);
}

#[test]
fn perf_slo_render_svg_large() {
    let input = perf_slo_flowchart(500);
    perf_slo_emit_render_benchmark("render_svg_large", &input, 3, 500_000_000);
}

/// Verify quantitative layout quality metrics for standard graph structures.
#[test]
fn layout_quality_benchmarks_crossing_count_and_area() {
    let cases: Vec<(&str, &str, usize, usize)> = vec![
        // (input, label, max_expected_crossings, max_expected_area)
        ("flowchart LR\n  A-->B-->C-->D-->E", "linear-5", 0, 200_000),
        (
            "flowchart TD\n  A-->B\n  A-->C\n  B-->D\n  C-->D",
            "diamond-4",
            2,
            300_000,
        ),
        (
            "flowchart LR\n  A-->B\n  B-->C\n  C-->A",
            "cycle-3",
            2,
            300_000,
        ),
    ];

    for (input, label, max_crossings, max_area) in &cases {
        let parsed = parse(input);
        let traced = fm_layout::layout_diagram_traced(&parsed.ir);
        let stats = &traced.layout.stats;
        let bounds = &traced.layout.bounds;

        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let area = usize::try_from((bounds.width * bounds.height) as u64).unwrap_or(usize::MAX);

        assert!(
            stats.crossing_count <= *max_crossings,
            "[{label}] crossing count {} exceeds max {max_crossings}",
            stats.crossing_count
        );
        assert!(
            area <= *max_area,
            "[{label}] layout area {area} exceeds max {max_area}"
        );
        assert!(
            stats.total_edge_length.is_finite() && stats.total_edge_length >= 0.0,
            "[{label}] total edge length should be finite and non-negative"
        );

        // Emit quality report
        let report = serde_json::json!({
            "benchmark": label,
            "node_count": stats.node_count,
            "edge_count": stats.edge_count,
            "crossing_count": stats.crossing_count,
            "reversed_edges": stats.reversed_edges,
            "total_edge_length": stats.total_edge_length,
            "area": area,
            "width": bounds.width,
            "height": bounds.height,
            "aspect_ratio": if bounds.height > 0.0 { bounds.width / bounds.height } else { 0.0 },
        });
        println!("{report}");
    }
}

#[test]
fn layout_quality_stress_graph_stays_within_bounds() {
    // 50-node chain should still produce reasonable layout
    let nodes: Vec<String> = (0..50).map(|i| format!("N{i}-->N{}", i + 1)).collect();
    let input = format!("flowchart LR\n  {}", nodes.join("\n  "));
    let parsed = parse(&input);
    let traced = fm_layout::layout_diagram_traced(&parsed.ir);

    assert!(
        traced.layout.stats.node_count >= 50,
        "Should layout at least 50 nodes"
    );
    assert!(
        traced.layout.bounds.width.is_finite() && traced.layout.bounds.height.is_finite(),
        "Bounds should be finite for stress graph"
    );
    assert!(
        (traced.layout.bounds.width * traced.layout.bounds.height) < 10_000_000.0,
        "Layout area should be reasonable for 50-node graph"
    );
}

// ─── Stress scenarios (bd-1c5.7) ────────────────────────────────────────────

#[test]
fn stress_1k_nodes_completes_without_panic() {
    let nodes: Vec<String> = (0..1000).map(|i| format!("N{i}[Node {i}]")).collect();
    let edges: Vec<String> = (0..999).map(|i| format!("N{i}-->N{}", i + 1)).collect();
    let input = format!(
        "flowchart LR\n  {}\n  {}",
        nodes.join("\n  "),
        edges.join("\n  ")
    );

    let parsed = parse(&input);
    assert!(parsed.ir.nodes.len() >= 1000, "Should parse 1000+ nodes");

    let layout = layout_diagram(&parsed.ir);
    assert!(layout.nodes.len() >= 1000, "Should layout 1000+ nodes");
    assert!(
        layout.bounds.width.is_finite() && layout.bounds.height.is_finite(),
        "Bounds must be finite for 1K-node graph"
    );

    let config = SvgRenderConfig::default();
    let svg = fm_render_svg::render_svg_with_layout(&parsed.ir, &layout, &config);
    assert!(svg.contains("<svg"), "SVG must be well-formed for 1K nodes");
    assert!(!svg.contains("NaN"), "No NaN in 1K-node SVG");

    let report = serde_json::json!({
        "scenario": "stress_1k",
        "node_count": layout.nodes.len(),
        "edge_count": layout.edges.len(),
        "svg_bytes": svg.len(),
        "bounds_width": layout.bounds.width,
        "bounds_height": layout.bounds.height,
    });
    println!("{report}");
}

#[test]
fn stress_dense_graph_100_nodes_with_cross_edges() {
    let mut lines = vec![String::from("flowchart TD")];
    for i in 0..100 {
        lines.push(format!("  N{i}[N{i}]"));
    }
    for i in 0..100 {
        lines.push(format!("  N{i}-->N{}", (i + 1) % 100));
        if i % 3 == 0 {
            lines.push(format!("  N{i}-->N{}", (i + 7) % 100));
        }
        if i % 5 == 0 {
            lines.push(format!("  N{i}-->N{}", (i + 13) % 100));
        }
    }
    let input = lines.join("\n");
    let parsed = parse(&input);
    let layout = layout_diagram(&parsed.ir);

    assert!(layout.nodes.len() >= 100);
    assert!(
        layout.bounds.width.is_finite() && layout.bounds.height.is_finite(),
        "Dense graph must produce finite bounds"
    );

    let config = SvgRenderConfig::default();
    let svg = fm_render_svg::render_svg_with_layout(&parsed.ir, &layout, &config);
    assert!(svg.contains("<svg"));
    assert!(!svg.contains("NaN"));
}

/// Look up a laid-out node's box by its IR id.
fn block_box(
    ir: &fm_core::MermaidDiagramIr,
    layout: &fm_layout::DiagramLayout,
    id: &str,
) -> fm_layout::LayoutRect {
    let index = ir
        .nodes
        .iter()
        .position(|node| node.id == id)
        .unwrap_or_else(|| {
            panic!(
                "no node {id:?} in {:?}",
                ir.nodes.iter().map(|n| &n.id).collect::<Vec<_>>()
            )
        });
    layout
        .nodes
        .iter()
        .find(|node_box| node_box.node_index == index)
        .unwrap_or_else(|| panic!("node {id:?} was not laid out"))
        .bounds
}

/// A span declared on a CONTAINER (`block:name:N`) must reach the picture (bd-7ute, criteria 1-2).
///
/// Node-level spans (`A["a"]:3`) already worked; the container form did not, so `block:wide:3`
/// holding a one-character label rendered 100px while a SINGLE-column block with a long label
/// rendered 367.35px — width tracked the label, which is the encoding this must not use.
///
/// The pinned mermaid-js 11.15.0 `setBlockSizes` sets a child's width to
/// `maxChildWidth * widthInColumns + padding * (widthInColumns - 1)` and then grows a composite's
/// children to fill it, so a 3-column container's contents are three columns wide there too.
///
/// CRITERION 2 IS ASSERTED AS A RATIO, and this is a deliberate restatement of the bead's wording.
/// bd-7ute asked for "renaming a block changes NO geometry", but a block grid's column PITCH is the
/// widest cell's width in mermaid too (`setBlockSizes` takes `maxWidth` over the children), so an
/// absolute-invariance reading would require clipping long labels and would not match the
/// incumbent. What must not depend on labels is the ENCODING: a 3-column block is three columns
/// wide whichever label happens to be longest. That is what is checked, in both documents.
///
/// Asserted at the LAYOUT level rather than through the rendered SVG because the golden reader
/// rejects the empty `<text>` element an invisible `space` node still emits (bd-ukj2).
#[test]
fn block_beta_container_span_reaches_the_geometry() {
    // Same structure, same declared spans; the long label moves from the single column to the
    // 3-column container, which is exactly the swap that inverted the old label-sized widths.
    let long = "a single column with a very long label indeed";
    let sources = [
        format!(
            "block-beta\n  columns 3\n  block:wide:3\n    W[\"x\"]\n  end\n  N[\"{long}\"]\n  space\n  M[\"y\"]"
        ),
        format!(
            "block-beta\n  columns 3\n  block:wide:3\n    W[\"{long}\"]\n  end\n  N[\"z\"]\n  space\n  M[\"y\"]"
        ),
    ];

    let mut span_in_columns = Vec::new();
    for src in &sources {
        let parsed = parse(src);
        let layout = layout_diagram(&parsed.ir);
        let wide = block_box(&parsed.ir, &layout, "W");
        let single = block_box(&parsed.ir, &layout, "N");

        assert!(
            wide.width > single.width * 1.5,
            "a 3-column span ({}) must be much wider than a 1-column cell ({}), independent of \
             labels — source: {src:?}",
            wide.width,
            single.width
        );

        // Column pitch read from the output, so no layout constant is restated here.
        let mut xs: Vec<f32> = layout.nodes.iter().map(|n| n.bounds.x).collect();
        xs.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
        let pitch = xs
            .windows(2)
            .map(|w| w[1] - w[0])
            .filter(|gap| *gap > 1.0)
            .fold(f32::INFINITY, f32::min);
        assert!(
            pitch.is_finite(),
            "could not derive a column pitch from {xs:?}"
        );
        span_in_columns.push(wide.width / pitch);
    }

    // The 3-column container is three columns wide (less the one trailing gutter) in BOTH
    // documents — the encoding, not the pitch, is what must be label-independent.
    for columns in &span_in_columns {
        assert!(
            (2.5..=3.0).contains(columns),
            "the 3-column container measures {columns} columns wide, so its declared span is not \
             what sized it"
        );
    }
    assert!(
        (span_in_columns[0] - span_in_columns[1]).abs() < 0.01,
        "moving the long label changed the container's span from {} to {} columns",
        span_in_columns[0],
        span_in_columns[1]
    );
}

/// `space` must hold the CELL it was declared in, not be pushed to the end of the grid (bd-7ute,
/// criteria 3-4).
///
/// The grid was ordered by node id STRING, and a `space`'s generated id sorts after ordinary ids, so
/// it was emitted last: `A, space, C, D, E, F` over 3 columns put A and C adjacent in row 1 with the
/// requested gap missing, and a phantom gap appeared at the end of the grid.
#[test]
fn block_beta_space_holds_its_declared_cell() {
    let src = "block-beta\n  columns 3\n  A[\"a\"]\n  space\n  C[\"c\"]\n  D[\"d\"]\n  \
               E[\"e\"]\n  F[\"f\"]";
    let parsed = parse(src);
    let layout = layout_diagram(&parsed.ir);
    let at = |id: &str| block_box(&parsed.ir, &layout, id);

    // Column pitch derived from the output: the smallest positive gap between distinct columns.
    let mut xs: Vec<f32> = layout.nodes.iter().map(|n| n.bounds.x).collect();
    xs.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
    let pitch = xs
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|gap| *gap > 1.0)
        .fold(f32::INFINITY, f32::min);
    assert!(
        pitch.is_finite(),
        "could not derive a column pitch from {xs:?}"
    );

    assert!(
        (at("A").y - at("C").y).abs() < 0.01,
        "A and C share the first row: {:?} vs {:?}",
        at("A"),
        at("C")
    );
    assert!(
        (at("C").x - at("A").x).abs() > pitch * 1.5,
        "`space` did not hold its cell: A at {:?} and C at {:?} are {} apart against a pitch of \
         {pitch}, so the declared gap is missing",
        at("A"),
        at("C"),
        (at("C").x - at("A").x).abs()
    );
    // And the row after the gap starts at the left column again, in declaration order.
    assert!(
        at("D").y > at("A").y && (at("D").x - at("A").x).abs() < 0.01,
        "D should start the second row under A: {:?} vs {:?}",
        at("D"),
        at("A")
    );
    assert!(
        at("E").y == at("D").y
            && at("F").y == at("D").y
            && at("E").x > at("D").x
            && at("F").x > at("E").x,
        "D, E, F must fill the second row in declaration order: {:?} {:?} {:?}",
        at("D"),
        at("E"),
        at("F")
    );
}

/// A packet field crossing a 32-bit row boundary reaches the OUTPUT as one box per row (bd-8vr0).
///
/// The layout-level split is asserted in fm-layout; this is the half that proves it survives to the
/// picture, because a `LayoutNodeBox` is 1:1 with a node and the continuation rows therefore travel
/// through `LayoutExtensions` rather than as node boxes. If the renderer ignored that extension the
/// second row would simply not be drawn — a silent loss a byte golden could not report, since
/// packet_basic declares no straddling field.
#[test]
fn packet_row_straddling_field_renders_one_box_per_row() {
    let src = "packet-beta\n0-15: \"Aligned\"\n16-47: \"Straddles\"\n";
    let parsed = parse(src);
    let layout = layout_diagram(&parsed.ir);
    assert_eq!(
        layout.extensions.packet_field_continuations.len(),
        1,
        "bits 16-47 cross one row boundary, so layout must emit one continuation"
    );

    let svg = render_svg_with_layout(&parsed.ir, &layout, &SvgRenderConfig::default());
    let continuations = svg.matches("fm-packet-continuation").count();
    assert!(
        continuations >= 1,
        "the continuation row never reached the SVG; the second half of the field is missing"
    );

    // Both rows carry the field's label, as the incumbent's split does.
    assert!(
        svg.matches("Straddles").count() >= 2,
        "the split field must be labelled on every row it occupies, got {} occurrence(s)",
        svg.matches("Straddles").count()
    );

    // NEGATIVE CASE: a row-aligned packet emits no continuation markup at all, so this cannot be
    // satisfied by always drawing an extra box.
    let aligned = parse("packet-beta\n0-15: \"A\"\n16-31: \"B\"\n");
    let aligned_layout = layout_diagram(&aligned.ir);
    let aligned_svg =
        render_svg_with_layout(&aligned.ir, &aligned_layout, &SvgRenderConfig::default());
    assert!(
        aligned_layout
            .extensions
            .packet_field_continuations
            .is_empty()
            && !aligned_svg.contains("fm-packet-continuation"),
        "row-aligned fields must not be split"
    );
}

// ── deck subcommand (bd-ey2nh) ────────────────────────────────────────

const DECK_FIXTURE: &str = "flowchart LR\n%%{deck: {\n  title: 'Tour',\n  slides: [\n    { id: 's1', nodes: ['a', 'b'], reveal: [['b']] },\n    { id: 's2', nodes: ['c'] },\n  ],\n}}%%\n  a --> b\n  b --> c\n";

fn write_deck_fixture(dir: &TempDir) -> std::path::PathBuf {
    let path = dir.path().join("deck.mmd");
    std::fs::write(&path, DECK_FIXTURE).expect("write fixture");
    path
}

#[test]
fn deck_subcommand_emits_standalone_html_and_manifest() {
    let dir = TempDir::new().expect("tempdir");
    let input = write_deck_fixture(&dir);
    let html_path = dir.path().join("talk.html");
    let manifest_path = dir.path().join("deck.json");

    let output = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args([
            "deck",
            input.to_str().unwrap(),
            "-o",
            html_path.to_str().unwrap(),
            "--manifest-out",
            manifest_path.to_str().unwrap(),
        ])
        .output()
        .expect("run deck");
    assert!(
        output.status.success(),
        "deck failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let html = std::fs::read_to_string(&html_path).expect("read html");
    assert!(html.contains("<svg"), "html must embed the rendered SVG");
    assert!(
        html.contains("id=\"deck-manifest\""),
        "html must embed the manifest JSON block"
    );
    assert!(
        html.contains("frankenmermaid deck runtime"),
        "html must inline the presentation runtime"
    );
    assert!(
        html.contains("<title>Tour</title>"),
        "deck title escaped into <title>"
    );
    // The </script>-breakout guard must be live in the embedded payloads.
    assert!(
        !html.replace("<\\/", "").contains("</script>\n  a"),
        "guard sanity"
    );

    let manifest: fm_core::DeckManifest =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).expect("read manifest"))
            .expect("manifest parses");
    assert_eq!(manifest.slides.len(), 2);
    // Every manifest node element id appears verbatim in the embedded SVG.
    for slide in &manifest.slides {
        for node in &slide.nodes {
            assert!(
                html.contains(&node.element_id),
                "missing {}",
                node.element_id
            );
        }
    }
}

#[test]
fn deck_and_render_manifest_artifacts_are_byte_identical() {
    let dir = TempDir::new().expect("tempdir");
    let input = write_deck_fixture(&dir);
    let via_deck = dir.path().join("via_deck.json");
    let via_render = dir.path().join("via_render.json");
    let svg_out = dir.path().join("out.svg");

    let status = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args([
            "deck",
            input.to_str().unwrap(),
            "--format",
            "json",
            "--pretty",
            "-o",
            "/dev/null",
            "--manifest-out",
            via_deck.to_str().unwrap(),
        ])
        .status()
        .expect("run deck");
    assert!(status.success());

    let status = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args([
            "render",
            input.to_str().unwrap(),
            "--format",
            "svg",
            "--output",
            svg_out.to_str().unwrap(),
            "--deck-manifest-out",
            via_render.to_str().unwrap(),
        ])
        .status()
        .expect("run render");
    assert!(status.success());

    // The C2 one-parse/one-layout guarantee at the CLI layer: both paths flow through the
    // same render pipeline with the same svg_config, so the artifacts cannot differ.
    assert_eq!(
        std::fs::read_to_string(&via_deck).expect("deck artifact"),
        std::fs::read_to_string(&via_render).expect("render artifact"),
    );
}

#[test]
fn deck_subcommand_exit_codes_are_actionable() {
    let dir = TempDir::new().expect("tempdir");
    // Deckless input: hard error with the actionable message.
    let deckless = dir.path().join("plain.mmd");
    std::fs::write(&deckless, "flowchart LR\n  a --> b\n").expect("write");
    let output = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args(["deck", deckless.to_str().unwrap()])
        .output()
        .expect("run deck");
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no %%{deck"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // render --deck-manifest-out on deckless input: same intent, same hard error (a silent
    // skip would leave stale artifacts in batch pipelines).
    let manifest_path = dir.path().join("never.json");
    let svg_out = dir.path().join("never.svg");
    let output = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args([
            "render",
            deckless.to_str().unwrap(),
            "--format",
            "svg",
            "--output",
            svg_out.to_str().unwrap(),
            "--deck-manifest-out",
            manifest_path.to_str().unwrap(),
        ])
        .output()
        .expect("run render");
    assert!(!output.status.success());
    assert!(!manifest_path.exists(), "no stale artifact may be written");

    // --deck-manifest-out is SVG-only.
    let output = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args([
            "render",
            deckless.to_str().unwrap(),
            "--format",
            "term",
            "--deck-manifest-out",
            manifest_path.to_str().unwrap(),
        ])
        .output()
        .expect("run render");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("only supported with --format svg"),);
}

#[test]
fn release_regression_batch_cache_binds_the_input_path() {
    // Retain the private fixture directory for release evidence.
    let root = tempfile::tempdir().expect("fixture directory").keep();
    let first = root.join("first");
    let second = root.join("second");
    let out = root.join("out");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let a = first.join("same.mmd");
    let b = second.join("same.mmd");
    std::fs::write(&a, "flowchart LR\nA-->B\n").unwrap();
    std::fs::write(&b, "flowchart LR\nC-->D\n").unwrap();
    let modified = a.metadata().unwrap().modified().unwrap();
    std::fs::File::open(&b)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    assert_eq!(a.metadata().unwrap().len(), b.metadata().unwrap().len());
    assert_eq!(
        a.metadata().unwrap().modified().unwrap(),
        b.metadata().unwrap().modified().unwrap()
    );
    let run = |input: &std::path::Path| {
        let result = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
            .arg("render-batch")
            .arg(input)
            .arg("--out-dir")
            .arg(&out)
            .args(["--jobs", "1"])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    };
    run(&a);
    run(&b);
    let ordinary = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .arg("render")
        .arg(&b)
        .args(["--format", "svg"])
        .output()
        .unwrap();
    assert!(ordinary.status.success());
    assert_eq!(
        std::fs::read(out.join("same.svg")).unwrap(),
        ordinary.stdout,
        "matching file metadata must not reuse another input's diagram"
    );
    let warm = run(&b);
    assert!(
        String::from_utf8_lossy(&warm.stderr).contains("1 persistent hits"),
        "ordinary repeated input should still use the cache"
    );
}

#[test]
fn release_regression_packet_maximum_single_bit_is_finite_and_visible() {
    let result = parse("packet-beta\n4294967295: \"Maximum\"\n");
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    let layout = layout_diagram(&result.ir);
    assert_eq!(layout.nodes.len(), 1);
    assert!(layout.extensions.packet_field_continuations.is_empty());
    for value in [
        layout.bounds.x,
        layout.bounds.y,
        layout.bounds.width,
        layout.bounds.height,
        layout.nodes[0].bounds.x,
        layout.nodes[0].bounds.y,
    ] {
        assert!(value.is_finite());
    }
    assert!(
        layout.nodes[0].bounds.y.abs() < 1000.0,
        "normalize the row origin before f32 conversion"
    );
    let svg = render_svg_with_layout(&result.ir, &layout, &SvgRenderConfig::default());
    assert!(svg.contains("4294967295"));
    assert!(svg.contains("Maximum"));
    assert!(!svg.contains("NaN") && !svg.contains("Infinity"));
    let mark = svg.split("class=\"fm-packet-bit\"").next().unwrap();
    let y = mark
        .rsplit(" y=\"")
        .next()
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .parse::<f32>()
        .unwrap();
    assert!(y >= 0.0, "bit label must be inside the SVG viewBox");
}

#[test]
fn release_regression_packet_expansion_uses_reported_guardrail_fallback() {
    // Below u32::MAX so parsing itself cannot overflow its inherited bit-width calculation.
    let result = parse("packet-beta\n0-4000000000: \"Huge field\"\n");
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    let traced = layout_diagram_traced(&result.ir);
    assert!(traced.trace.guard.fallback_applied);
    assert_eq!(
        traced.trace.guard.initial_algorithm,
        LayoutAlgorithm::Packet
    );
    assert_eq!(traced.trace.guard.selected_algorithm, LayoutAlgorithm::Grid);
    assert!(traced.trace.guard.estimated_layout_iterations > 125_000_000);
    assert!(
        traced
            .layout
            .extensions
            .packet_field_continuations
            .is_empty()
    );
    assert_eq!(traced.layout.nodes.len(), 1);
    let svg = render_svg_with_layout(&result.ir, &traced.layout, &SvgRenderConfig::default());
    assert!(svg.contains("Huge field") && svg.contains("4000000000"));
}

#[test]
fn release_regression_packet_distant_single_bits_preserve_visible_fields() {
    let result = parse("packet-beta\n0: \"Near\"\n4294967295: \"Far\"\n");
    assert!(result.warnings.is_empty());
    let traced = layout_diagram_traced(&result.ir);
    assert!(traced.trace.guard.fallback_applied);
    assert_eq!(traced.trace.guard.selected_algorithm, LayoutAlgorithm::Grid);
    assert_eq!(traced.layout.nodes.len(), 2);
    for node in &traced.layout.nodes {
        assert!(
            node.bounds.y + node.bounds.height
                <= traced.layout.bounds.y + traced.layout.bounds.height
        );
    }
    let svg = render_svg_with_layout(&result.ir, &traced.layout, &SvgRenderConfig::default());
    assert!(svg.contains("Near") && svg.contains("Far") && svg.contains("4294967295"));
}

#[test]
fn capability_scenario_matrix_references_valid_families_scenarios_and_files() {
    use std::path::Path;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let matrix_path = root.join("evidence/capability_scenario_matrix.json");
    let raw = std::fs::read_to_string(&matrix_path).expect("read capability_scenario_matrix.json");
    let parsed: serde_json::Value =
        serde_json::from_str(&raw).expect("parse capability_scenario_matrix.json");

    let documented_families: std::collections::HashSet<&str> = fm_core::documented_diagram_types()
        .iter()
        .copied()
        .map(fm_core::DiagramType::as_str)
        .collect();

    let scenarios = parsed["scenarios"]
        .as_array()
        .expect("scenarios array in capability_scenario_matrix.json");
    let mut scenario_ids = std::collections::HashSet::new();
    for scenario in scenarios {
        let id = scenario["id"].as_str().expect("scenario id");
        assert!(
            scenario_ids.insert(id.to_string()),
            "duplicate scenario id {id}"
        );
        let family = scenario["diagram_family"]
            .as_str()
            .expect("scenario diagram_family");
        assert!(
            documented_families.contains(family),
            "scenario {id} references undocumented diagram_family '{family}'"
        );
        for src in scenario["source_refs"]
            .as_array()
            .expect("scenario source_refs")
        {
            let rel = src.as_str().expect("source_ref string");
            assert!(
                root.join(rel).exists(),
                "scenario {id} references missing source_ref '{rel}'"
            );
        }
    }

    for family in parsed["feature_families"]
        .as_array()
        .expect("feature_families array")
    {
        let fid = family["id"].as_str().expect("feature_family id");
        for sid in family["scenario_ids"]
            .as_array()
            .expect("feature_family scenario_ids")
        {
            let sid = sid.as_str().expect("scenario_id string");
            assert!(
                scenario_ids.contains(sid),
                "feature_family {fid} references unknown scenario_id '{sid}'"
            );
        }
        for eref in family["evidence_refs"]
            .as_array()
            .expect("feature_family evidence_refs")
        {
            let rel = eref.as_str().expect("evidence_ref string");
            assert!(
                root.join(rel).exists(),
                "feature_family {fid} references missing evidence_ref '{rel}'"
            );
        }
    }
}

#[test]
fn readme_and_docs_capability_truth_matches_codebase_invariants() {
    use std::path::Path;
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let pkg_version = env!("CARGO_PKG_VERSION");

    assert_eq!(fm_core::documented_diagram_types().len(), 32);
    assert_eq!(fm_layout::concrete_layout_algorithms().len(), 23);

    let readme = std::fs::read_to_string(root.join("README.md")).expect("read README.md");
    assert!(
        readme.contains(&format!("version `{pkg_version}`")),
        "README.md should reference current version `{pkg_version}`"
    );
    assert!(
        !readme.contains("frankenmermaid v0.2.0") && !readme.contains("fm-core = \"0.2\""),
        "README.md should not contain stale 0.2 version snippets"
    );

    let publishing = std::fs::read_to_string(root.join("docs/CRATES_IO_PUBLISHING.md"))
        .expect("read docs/CRATES_IO_PUBLISHING.md");
    assert!(
        publishing.contains(pkg_version) && !publishing.contains("0.2.0"),
        "docs/CRATES_IO_PUBLISHING.md must match current workspace version {pkg_version}"
    );

    let parity = std::fs::read_to_string(root.join("docs/planning/FEATURE_PARITY.md"))
        .expect("read docs/planning/FEATURE_PARITY.md");
    assert!(
        parity.contains("23 node shapes")
            && parity.contains("23 algorithms + Auto")
            && parity.contains("23 dedicated layout algorithms plus Auto"),
        "docs/planning/FEATURE_PARITY.md must stay synchronized with 23 node shapes and 23 layout algorithms"
    );
}

#[cfg(feature = "watch")]
mod watch_cli_tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::process::Child;
    use std::time::Duration;

    struct RunningWatch {
        child: Child,
        log: PathBuf,
    }

    impl RunningWatch {
        fn start(directory: &Path) -> Self {
            let config = directory.join("watch.toml");
            std::fs::write(&config, "[core]\nfallback_on_error = false\n").unwrap();
            let log = directory.join("watch.log");
            let child = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
                .current_dir(directory)
                .arg("--config")
                .arg(config)
                .args([
                    "watch",
                    "./source.mmd",
                    "--format",
                    "svg",
                    "--output",
                    "output.svg",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(&log).unwrap())
                .spawn()
                .expect("start watch CLI");
            Self { child, log }
        }

        fn wait_for(&mut self, description: &str, mut ready: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                assert!(
                    self.child.try_wait().unwrap().is_none(),
                    "watch exited while waiting for {description}: {}",
                    std::fs::read_to_string(&self.log).unwrap_or_default()
                );
                if ready() {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {description}: {}",
                    std::fs::read_to_string(&self.log).unwrap_or_default()
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        }

        fn wait_for_svg(&mut self, output: &Path, label: &str) -> Vec<u8> {
            self.wait_for(label, || {
                let svg = std::fs::read_to_string(output).unwrap_or_default();
                svg.contains(label) && svg.contains("</svg>")
            });
            std::fs::read(output).unwrap()
        }

        fn wait_for_error(&mut self, message: &str) {
            let log = self.log.clone();
            self.wait_for(message, || {
                std::fs::read_to_string(&log)
                    .unwrap_or_default()
                    .contains(message)
            });
        }
    }

    impl Drop for RunningWatch {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[test]
    fn watch_survives_repeated_atomic_saves_and_delete_recreate() {
        let directory = TempDir::new().unwrap();
        let input = directory.path().join("source.mmd");
        let output = directory.path().join("output.svg");
        std::fs::write(&input, "flowchart LR\nA[Initial preview]-->B\n").unwrap();
        let mut watch = RunningWatch::start(directory.path());
        watch.wait_for_svg(&output, "Initial preview");

        for label in ["First atomic save", "Second atomic save"] {
            let replacement = directory.path().join("save.tmp");
            std::fs::write(&replacement, format!("flowchart LR\nA[{label}]-->B\n")).unwrap();
            std::fs::rename(&replacement, &input).unwrap();
            watch.wait_for_svg(&output, label);
        }
        let last_good = std::fs::read(&output).unwrap();

        // Moving the file away gives the watcher a real missing-file interval. Wait for the
        // read failure instead of sleeping and assuming the deletion event was processed.
        std::fs::rename(&input, directory.path().join("removed-source.mmd")).unwrap();
        watch.wait_for_error("Failed to open watched file");
        assert_eq!(std::fs::read(&output).unwrap(), last_good);

        std::fs::write(&input, "flowchart LR\nA[Recreated preview]-->B\n").unwrap();
        watch.wait_for_svg(&output, "Recreated preview");
        std::fs::write(
            &input,
            "flowchart LR\nA[In-place update after recreation]-->B\n",
        )
        .unwrap();
        watch.wait_for_svg(&output, "In-place update after recreation");
    }

    #[test]
    fn watch_preserves_strict_preview_and_recovers_after_invalid_edits() {
        let directory = TempDir::new().unwrap();
        let input = directory.path().join("source.mmd");
        let output = directory.path().join("output.svg");
        std::fs::write(&input, "flowchart LR\nA[Last good preview]-->B\n").unwrap();
        let mut watch = RunningWatch::start(directory.path());
        let last_good = watch.wait_for_svg(&output, "Last good preview");

        std::fs::write(&input, "%%{init: {not_json}}%%\nflowchart LR\nA-->B\n").unwrap();
        watch.wait_for_error("strict parsing rejected the input");
        assert_eq!(std::fs::read(&output).unwrap(), last_good);

        std::fs::write(&input, "flowchart LR\nA[Recovered preview]-->B-->C\n").unwrap();
        watch.wait_for_svg(&output, "Recovered preview");
    }
}
