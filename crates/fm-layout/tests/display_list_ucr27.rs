//! Acceptance tests for UCR-27 bounded, renderer-independent Mermaid display lists (#22).

use fm_core::{
    DiagramType, FontMetricsConfig, FontPreset, IrCluster, IrClusterId, IrEdge, IrEndpoint,
    IrNodeId, MermaidDiagramIr, MermaidParseMode,
};
use fm_layout::{
    AxisDirection, BudgetResource, CoordinateOrigin, CoordinateSystem, CoordinateUnit,
    DISPLAY_LIST_SCHEMA_VERSION, DisplayCommand, DisplayDiagnosticCode, DisplayListBudget,
    DisplayListConfig, DisplayListError, DisplayRole, DisplaySource, TextMetricsInput,
    emit_display_list, emit_display_list_from_layout, layout_diagram_with_config,
};

const SAMPLE_FLOWCHART: &str = "\
flowchart LR
  subgraph Services
    A[Gateway] -->|route| B[Worker]
    B -->|write| C[(Store)]
  end
  classDef hot fill:#ffedd5,stroke:#ea580c,color:#9a3412
  class B hot
";

#[test]
fn emitter_produces_ordered_bounded_display_list_with_explicit_units_and_clips() {
    let parsed = fm_parser::parse_with_mode(SAMPLE_FLOWCHART, MermaidParseMode::Strict);
    let config = DisplayListConfig::default();
    let list = emit_display_list(&parsed.ir, &config).expect("valid flowchart should emit");

    assert_eq!(list.schema_version, DISPLAY_LIST_SCHEMA_VERSION);
    assert_eq!(list.diagram_type, DiagramType::Flowchart);
    assert_eq!(
        list.coordinate_system,
        CoordinateSystem {
            unit: CoordinateUnit::LogicalPx,
            origin: CoordinateOrigin::TopLeft,
            x_axis: AxisDirection::PositiveRight,
            y_axis: AxisDirection::PositiveDown,
        }
    );
    assert!(list.bounds.width > 0.0 && list.bounds.height > 0.0);
    assert!(list.bounds.x.is_finite() && list.bounds.y.is_finite());

    // Strict monotonic paint/text ordering and balanced group/clip stacks.
    let mut group_depth = 0_usize;
    let mut clip_depth = 0_usize;
    let mut saw_root_clip = false;
    for (idx, item) in list.items.iter().enumerate() {
        assert_eq!(
            item.order as usize, idx,
            "display-list order must be strictly sequential"
        );
        match &item.command {
            DisplayCommand::PushGroup { .. } => group_depth += 1,
            DisplayCommand::PopGroup => {
                assert!(group_depth > 0, "PopGroup without matching PushGroup");
                group_depth -= 1;
            }
            DisplayCommand::PushClip { .. } => {
                saw_root_clip = true;
                clip_depth += 1;
            }
            DisplayCommand::PopClip => {
                assert!(clip_depth > 0, "PopClip without matching PushClip");
                clip_depth -= 1;
            }
            DisplayCommand::DrawPath { .. } | DisplayCommand::DrawText { .. } => {}
        }
    }
    assert_eq!(group_depth, 0, "group stack must close cleanly");
    assert_eq!(clip_depth, 0, "clip stack must close cleanly");
    assert!(saw_root_clip, "root clip rect must be emitted");

    // Verify canonical layer order: clusters before edges before nodes before labels.
    let first_cluster = list.items.iter().position(|item| {
        matches!(
            item.command,
            DisplayCommand::DrawPath {
                role: DisplayRole::Cluster,
                ..
            }
        )
    });
    let first_edge = list.items.iter().position(|item| {
        matches!(
            item.command,
            DisplayCommand::DrawPath {
                role: DisplayRole::Edge,
                ..
            }
        )
    });
    let first_node = list.items.iter().position(|item| {
        matches!(
            item.command,
            DisplayCommand::DrawPath {
                role: DisplayRole::Node,
                ..
            }
        )
    });
    let first_label = list
        .items
        .iter()
        .position(|item| matches!(item.command, DisplayCommand::DrawText { .. }));

    assert!(first_cluster < first_edge, "clusters paint before edges");
    assert!(first_edge < first_node, "edges paint before nodes");
    assert!(first_node < first_label, "nodes paint before text labels");

    // Verify all authored labels are present with measured bounds.
    let texts: Vec<&str> = list
        .text_items()
        .filter_map(|item| match &item.command {
            DisplayCommand::DrawText {
                text,
                measured_width,
                measured_height,
                bounds,
                ..
            } => {
                assert!(*measured_width > 0.0 && *measured_height > 0.0);
                assert!(bounds.width > 0.0 && bounds.height > 0.0);
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    for expected in ["Services", "Gateway", "Worker", "Store", "route", "write"] {
        assert!(
            texts.iter().any(|t| t.contains(expected)),
            "expected text `{expected}` in emitted display list: {texts:?}"
        );
    }

    // Verify JSON round-trip preserves exact structure.
    let json = list.canonical_json().expect("serialize display list");
    let decoded: fm_layout::DisplayList =
        serde_json::from_str(&json).expect("deserialize display list");
    assert_eq!(decoded, list);
}

#[test]
fn emitter_is_bit_for_bit_deterministic_across_repeated_runs() {
    let parsed = fm_parser::parse_with_mode(SAMPLE_FLOWCHART, MermaidParseMode::Strict);
    let config = DisplayListConfig::default();

    let run1 = emit_display_list(&parsed.ir, &config).expect("run 1");
    let run2 = emit_display_list(&parsed.ir, &config).expect("run 2");

    assert_eq!(run1, run2);
    assert_eq!(
        run1.canonical_json().expect("json 1"),
        run2.canonical_json().expect("json 2")
    );
    assert_eq!(run1.digest_fnv1a64(), run2.digest_fnv1a64());
}

#[test]
fn alternate_text_metrics_change_layout_and_measured_text_deterministically() {
    let parsed = fm_parser::parse_with_mode(SAMPLE_FLOWCHART, MermaidParseMode::Strict);

    let default_list =
        emit_display_list(&parsed.ir, &DisplayListConfig::default()).expect("default metrics");
    let large_mono_config = DisplayListConfig {
        text_metrics: TextMetricsInput::from(FontMetricsConfig {
            preset: FontPreset::Monospace,
            font_size: 24.0,
            line_height: 1.6,
            fallback_chain: Vec::new(),
            trace_fallbacks: false,
        }),
        ..DisplayListConfig::default()
    };
    let large_run1 = emit_display_list(&parsed.ir, &large_mono_config).expect("large mono run 1");
    let large_run2 = emit_display_list(&parsed.ir, &large_mono_config).expect("large mono run 2");

    assert_eq!(large_run1, large_run2);
    assert_eq!(large_run1.text_metrics, large_mono_config.text_metrics);
    assert!(
        large_run1.bounds.width > default_list.bounds.width
            || large_run1.bounds.height > default_list.bounds.height,
        "larger monospace metrics should expand layout bounds: default={:?}, large={:?}",
        default_list.bounds,
        large_run1.bounds
    );

    // Same semantic text sequence despite different metrics.
    let extract_texts = |list: &fm_layout::DisplayList| -> Vec<String> {
        list.text_items()
            .filter_map(|item| match &item.command {
                DisplayCommand::DrawText { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(extract_texts(&default_list), extract_texts(&large_run1));
}

#[test]
fn caller_can_strip_paints_while_retaining_semantic_roles_and_geometry() {
    let parsed = fm_parser::parse_with_mode(SAMPLE_FLOWCHART, MermaidParseMode::Strict);
    let painted = emit_display_list(&parsed.ir, &DisplayListConfig::default()).expect("painted");
    let unstyled = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            include_resolved_paints: false,
            ..DisplayListConfig::default()
        },
    )
    .expect("unstyled");

    assert_eq!(painted.bounds, unstyled.bounds);
    assert_eq!(painted.items.len(), unstyled.items.len());
    assert!(unstyled.background.is_none());
    for item in &unstyled.items {
        match &item.command {
            DisplayCommand::DrawPath { fill, stroke, .. } => {
                assert!(fill.is_none(), "caller-owned mode must strip path fill");
                assert!(stroke.is_none(), "caller-owned mode must strip path stroke");
            }
            DisplayCommand::DrawText { fill, .. } => {
                assert!(fill.is_none(), "caller-owned mode must strip text fill");
            }
            _ => {}
        }
    }
    assert!(
        unstyled.items.iter().any(|item| matches!(
            &item.command,
            DisplayCommand::DrawPath {
                source: DisplaySource::Node { classes, .. },
                ..
            } if classes.iter().any(|c| c == "hot")
        )),
        "semantic class provenance must survive even when paints are stripped"
    );
}

#[test]
fn rejects_malformed_graphs_and_invalid_geometry_without_partial_list() {
    // 1. Strict parse error (malformed init directive / broken syntax).
    let bad_init = fm_parser::parse_with_mode(
        "%%{init: {broken json}%% \nflowchart LR\n  A --> B\n",
        MermaidParseMode::Strict,
    );
    let err = emit_display_list(&bad_init.ir, &DisplayListConfig::default())
        .expect_err("malformed init directive must fail closed");
    assert!(matches!(err, DisplayListError::MalformedInput { .. }));
    assert!(
        err.diagnostics()
            .iter()
            .any(|d| d.code == DisplayDiagnosticCode::ParseError)
    );

    // 2. Empty diagram.
    let empty_ir = MermaidDiagramIr::empty(DiagramType::Flowchart);
    let err = emit_display_list(&empty_ir, &DisplayListConfig::default())
        .expect_err("empty graph must fail closed");
    assert!(matches!(err, DisplayListError::MalformedInput { .. }));
    assert!(
        err.diagnostics()
            .iter()
            .any(|d| d.code == DisplayDiagnosticCode::EmptyDiagram)
    );

    // 3. Dangling edge endpoint.
    let mut dangling_edge =
        fm_parser::parse_with_mode("flowchart LR\n  A --> B\n", MermaidParseMode::Strict).ir;
    dangling_edge.edges.push(IrEdge {
        from: IrEndpoint::Node(IrNodeId(0)),
        to: IrEndpoint::Unresolved,
        ..IrEdge::default()
    });
    let err = emit_display_list(&dangling_edge, &DisplayListConfig::default())
        .expect_err("unresolved edge endpoint must fail closed");
    assert!(matches!(err, DisplayListError::MalformedInput { .. }));
    assert!(
        err.diagnostics()
            .iter()
            .any(|d| d.code == DisplayDiagnosticCode::DanglingReference)
    );

    // 4. Dangling cluster member.
    let mut dangling_cluster =
        fm_parser::parse_with_mode("flowchart LR\n  A --> B\n", MermaidParseMode::Strict).ir;
    dangling_cluster.clusters.push(IrCluster {
        id: IrClusterId(0),
        members: vec![IrNodeId(999)],
        ..IrCluster::default()
    });
    let err = emit_display_list(&dangling_cluster, &DisplayListConfig::default())
        .expect_err("out-of-bounds cluster member must fail closed");
    assert!(matches!(err, DisplayListError::MalformedInput { .. }));

    // 5. Invalid precomputed layout geometry (NaN / negative width).
    let parsed = fm_parser::parse_with_mode("flowchart LR\n  A --> B\n", MermaidParseMode::Strict);
    let mut bad_layout = layout_diagram_with_config(&parsed.ir, fm_layout::LayoutConfig::default());
    bad_layout.nodes[0].bounds.width = f32::NAN;
    let err = emit_display_list_from_layout(&parsed.ir, &bad_layout, &DisplayListConfig::default())
        .expect_err("NaN layout bounds must fail closed");
    assert!(matches!(err, DisplayListError::InvalidGeometry { .. }));

    // 6. Invalid text metrics config.
    let err = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            text_metrics: TextMetricsInput {
                font_size: 0.0,
                ..TextMetricsInput::default()
            },
            ..DisplayListConfig::default()
        },
    )
    .expect_err("zero font_size must be rejected");
    assert!(matches!(err, DisplayListError::InvalidConfig { .. }));
}

#[test]
fn rejects_over_budget_inputs_and_outputs_atomically() {
    let parsed = fm_parser::parse_with_mode(SAMPLE_FLOWCHART, MermaidParseMode::Strict);
    let baseline = emit_display_list(&parsed.ir, &DisplayListConfig::default()).expect("baseline");

    // Exhaust node budget.
    let err = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            budget: DisplayListBudget {
                max_nodes: 1,
                ..DisplayListBudget::default()
            },
            ..DisplayListConfig::default()
        },
    )
    .expect_err("exceeding max_nodes must fail atomically");
    assert!(matches!(
        err,
        DisplayListError::BudgetExceeded {
            resource: BudgetResource::Nodes,
            limit: 1,
            observed,
            ..
        } if observed >= 3
    ));

    // Exhaust edge budget.
    let err = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            budget: DisplayListBudget {
                max_edges: 1,
                ..DisplayListBudget::default()
            },
            ..DisplayListConfig::default()
        },
    )
    .expect_err("exceeding max_edges must fail atomically");
    assert!(matches!(
        err,
        DisplayListError::BudgetExceeded {
            resource: BudgetResource::Edges,
            limit: 1,
            observed,
            ..
        } if observed >= 2
    ));

    // Exhaust command budget (one less than baseline command count).
    let cmd_limit = baseline.stats.command_count.saturating_sub(1);
    let err = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            budget: DisplayListBudget {
                max_commands: cmd_limit,
                ..DisplayListBudget::default()
            },
            ..DisplayListConfig::default()
        },
    )
    .expect_err("exceeding max_commands must fail atomically");
    assert!(matches!(
        err,
        DisplayListError::BudgetExceeded {
            resource: BudgetResource::Commands,
            limit,
            ..
        } if limit == cmd_limit
    ));

    // Exhaust path-command budget.
    let path_limit = baseline.stats.path_command_count.saturating_sub(1);
    let err = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            budget: DisplayListBudget {
                max_path_commands: path_limit,
                ..DisplayListBudget::default()
            },
            ..DisplayListConfig::default()
        },
    )
    .expect_err("exceeding max_path_commands must fail atomically");
    assert!(matches!(
        err,
        DisplayListError::BudgetExceeded {
            resource: BudgetResource::PathCommands,
            ..
        }
    ));

    // Exhaust text-byte budget.
    let text_limit = baseline.stats.text_bytes.saturating_sub(1);
    let err = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            budget: DisplayListBudget {
                max_text_bytes: text_limit,
                ..DisplayListBudget::default()
            },
            ..DisplayListConfig::default()
        },
    )
    .expect_err("exceeding max_text_bytes must fail atomically");
    assert!(matches!(
        err,
        DisplayListError::BudgetExceeded {
            resource: BudgetResource::TextBytes,
            ..
        }
    ));

    // Exhaust nesting-depth budget.
    let err = emit_display_list(
        &parsed.ir,
        &DisplayListConfig {
            budget: DisplayListBudget {
                max_nesting_depth: 1,
                ..DisplayListBudget::default()
            },
            ..DisplayListConfig::default()
        },
    )
    .expect_err("exceeding max_nesting_depth must fail atomically");
    assert!(matches!(
        err,
        DisplayListError::BudgetExceeded {
            resource: BudgetResource::NestingDepth,
            limit: 1,
            ..
        }
    ));
}
