//! A sequence `note` must be recognised whatever case it is written in (bd-am6a2).
//!
//! The parser required a capital `Note `, so `note right of Bob: text` — the spelling mermaid's own
//! docs use, and the one the STATE parser in the same file already accepts — was SILENTLY DROPPED.
//! No note box, no text, no warning, on all four placements. A silent drop is the worst failure mode
//! for a keyword whose case an author has no reason to think matters.
//!
//! Three independent lines of evidence, none of them a style preference:
//!
//!   - THE PINNED INCUMBENT returns a clean `PARSED` for `note`, `NOTE` and even `Note Right Of`.
//!   - THIS REPO'S OWN state parser accepts lowercase `note` and renders it, so two diagram types
//!     disagreed about the same keyword.
//!   - The failure was silent, so nothing in the corpus could have caught it by going red.
//!
//! An actor NAMED `note` needs no protection: mermaid rejects `note->>Bob: hi` as a syntax error, so
//! the word is reserved on both sides. That is asserted below rather than assumed.
//!
//! Found by sweeping every diagram type for declared text that never reaches a rendered `<text>` run
//! — the family behind bd-u3fo, bd-jgco, bd-rk14 and bd-59o4.

/// Text drawn in `<text>`/`<tspan>` runs. Deliberately NOT `svg.contains`: the accessibility
/// `<desc>` repeats labels, so a whole-document check reports a dropped note as present.
fn drawn(svg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = svg;
    while let Some(start) = rest.find("<text").or_else(|| rest.find("<tspan")) {
        rest = &rest[start..];
        let Some(open_end) = rest.find('>') else {
            break;
        };
        rest = &rest[open_end + 1..];
        let Some(end) = rest.find('<') else { break };
        let text = rest[..end].trim();
        if !text.is_empty() {
            out.push(text.to_string());
        }
    }
    out
}

fn render(statement: &str) -> String {
    let source = format!("sequenceDiagram\n  Alice->>Bob: hi\n  {statement}\n");
    fm_render_svg::render_svg(&fm_parser::parse(&source).ir)
}

/// EVERY CASING of the keyword and its position words reaches the diagram.
#[test]
fn a_sequence_note_is_recognised_in_any_case() {
    for statement in [
        "Note right of Bob: seqNote",
        "note right of Bob: seqNote",
        "NOTE right of Bob: seqNote",
        "Note Right Of Bob: seqNote",
        "nOtE RiGhT oF Bob: seqNote",
    ] {
        let svg = render(statement);
        assert!(
            drawn(&svg).iter().any(|run| run == "seqNote"),
            "{statement:?} produced no note text; drawn runs were {:?}",
            drawn(&svg)
        );
        assert!(
            svg.contains("fm-sequence-note"),
            "{statement:?} produced no note box"
        );
    }
}

/// ALL FOUR PLACEMENTS work in lowercase, not just the one the bug was found with.
#[test]
fn every_note_placement_works_in_lowercase() {
    for statement in [
        "note left of Alice: seqNote",
        "note right of Bob: seqNote",
        "note over Bob: seqNote",
        "note over Alice,Bob: seqNote",
    ] {
        assert!(
            drawn(&render(statement)).iter().any(|run| run == "seqNote"),
            "{statement:?} produced no note text"
        );
    }
}

/// CONTROL: the capital spelling that always worked still works.
///
/// The fix widens a match; this is what proves it widened rather than moved.
#[test]
fn the_capital_spelling_still_works() {
    let svg = render("Note over Alice,Bob: seqNote");
    assert!(drawn(&svg).iter().any(|run| run == "seqNote"));
    // NON-VACUITY: the rest of the diagram is still there.
    for expected in ["Alice", "Bob", "hi"] {
        assert!(
            drawn(&svg).iter().any(|run| run == expected),
            "CONTROL FAILED: {expected:?} is missing, so the diagram did not render"
        );
    }
}

/// CONTROL: a line that merely BEGINS with the keyword is not swallowed as a note.
///
/// `parse_sequence_note` returns `None` unless a position keyword follows, so a message from an
/// actor whose name starts with `note` stays a message. Without this, making the keyword
/// case-insensitive could have widened the match into ordinary content — the shape of the bd-ij0f
/// regression this repo already paid for once.
#[test]
fn a_message_is_not_swallowed_by_the_widened_keyword() {
    let svg =
        fm_render_svg::render_svg(&fm_parser::parse("sequenceDiagram\n  notebook->>Bob: hi\n").ir);
    let runs = drawn(&svg);
    assert!(
        runs.iter().any(|run| run == "notebook"),
        "an actor named `notebook` was swallowed: {runs:?}"
    );
    assert!(
        runs.iter().any(|run| run == "hi"),
        "the message text was lost: {runs:?}"
    );
}

#[test]
fn note_only_sequences_draw_their_implicit_participants_and_complete_notes() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig, render_svg_with_layout};

    for statement in [
        "Note left of Alice: Standalone note",
        "Note right of Alice: Standalone note",
        "Note over Alice: Standalone note",
        "Note over Alice,Bob: Standalone note",
    ] {
        let parsed = fm_parser::parse(&format!("sequenceDiagram\n{statement}\n"));
        let layout = fm_layout::layout_diagram(&parsed.ir);
        assert!(layout.edges.is_empty());
        assert!(layout.bounds.width > 0.0 && layout.bounds.height > 0.0);
        assert_eq!(layout.extensions.sequence_notes.len(), 1);
        let note = &layout.extensions.sequence_notes[0];
        assert!(note.bounds.x >= layout.bounds.x);
        assert!(note.bounds.y >= layout.bounds.y);
        assert!(note.bounds.x + note.bounds.width <= layout.bounds.x + layout.bounds.width);
        assert!(note.bounds.y + note.bounds.height <= layout.bounds.y + layout.bounds.height);

        for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
            let config = SvgRenderConfig {
                backend,
                ..SvgRenderConfig::default()
            };
            let svg = render_svg_with_layout(&parsed.ir, &layout, &config);
            let runs = drawn(&svg);
            for expected in ["Alice", "Standalone note"] {
                assert!(
                    runs.iter().any(|run| run == expected),
                    "{statement:?}, {backend:?}: {expected:?} is absent from drawn text {runs:?}"
                );
            }
            if statement.contains("Alice,Bob") {
                assert!(runs.iter().any(|run| run == "Bob"));
            }
            assert_eq!(svg, render_svg_with_layout(&parsed.ir, &layout, &config));
        }
    }
}

#[test]
fn a_forward_note_stays_with_its_participant_after_alias_declaration() {
    let source = "sequenceDiagram\nparticipant A as Client\n\
        Note right of B: Before declaration\nparticipant B as Backend\nA->>B: Request\n";
    let parsed = fm_parser::parse(source);
    let layout = fm_layout::layout_diagram(&parsed.ir);
    let backend = layout
        .nodes
        .iter()
        .find(|node| node.node_id == "B")
        .unwrap();
    let note = &layout.extensions.sequence_notes[0];
    assert!(note.bounds.x > backend.bounds.x + backend.bounds.width);
    assert!(note.bounds.y + note.bounds.height < layout.edges[0].points[0].y);
    for backend in [
        fm_render_svg::SvgBackend::LegacyLayout,
        fm_render_svg::SvgBackend::Scene,
    ] {
        let svg = fm_render_svg::render_svg_with_layout(
            &parsed.ir,
            &layout,
            &fm_render_svg::SvgRenderConfig {
                backend,
                ..Default::default()
            },
        );
        let runs = drawn(&svg);
        for expected in ["Client", "Backend", "Before declaration", "Request"] {
            assert!(
                runs.iter().any(|run| run == expected),
                "{backend:?}: {runs:?}"
            );
        }
        assert!(!runs.iter().any(|run| run == "B"));
    }
}

#[test]
fn participant_boxes_enclose_members_in_any_declaration_order() {
    for declarations in [
        "participant B\nparticipant A\nparticipant C",
        "participant C\nparticipant B\nparticipant A",
        "participant B\nparticipant C\nparticipant A",
    ] {
        let source = format!(
            "sequenceDiagram\nNote over A,C: Introduction\nparticipant B\n\
             box Blue Services\n{declarations}\nend\nA->>C: Request\n"
        );
        let parsed = fm_parser::parse(&source);
        let layout = fm_layout::layout_diagram(&parsed.ir);
        let group = &layout.clusters[0];
        assert!(group.bounds.width > 0.0);
        for node in &layout.nodes {
            assert!(group.bounds.x < node.bounds.x, "{declarations}: {node:?}");
            assert!(
                group.bounds.x + group.bounds.width > node.bounds.x + node.bounds.width,
                "{declarations}: group {group:?} excludes {node:?}"
            );
        }
    }
}

fn sequence_svg_attribute<'a>(tag: &'a str, name: &str) -> &'a str {
    tag.split_once(&format!(" {name}=\""))
        .unwrap_or_else(|| panic!("missing {name} in {tag}"))
        .1
        .split_once('"')
        .expect("closed attribute")
        .0
}

/// Verify the painted geometry, not the accessibility description or stylesheet. Both backends
/// must keep exactly the layout's activation extent around source-ordered notes and fragments.
#[test]
fn activation_timeline_geometry_reaches_both_svg_backends() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig, render_svg_with_layout};

    for body in [
        "activate A\nNote right of A: Working\ndeactivate A\n",
        "activate A\nNote right of A: Working\ndeactivate A\nA->>B: Complete\n",
        "A->>B: Begin\nactivate A\nNote right of A: Working\ndeactivate A\n",
        "A->>B: Begin\nNote right of A: Before\nactivate A\n\
         Note right of A: Working\ndeactivate A\nB->>A: Complete\n",
        "activate A\nNote right of A: Before\nactivate A\nloop Retry\n\
         Note right of A: Working\nend\ndeactivate A\n\
         Note right of A: After\ndeactivate A\n",
        "A->>+A: Begin\nNote right of A: Working\nA-->>-A: Complete\n",
    ] {
        let source = format!("sequenceDiagram\nparticipant A\nparticipant B\n{body}");
        let ir = fm_parser::parse(&source).ir;
        let layout = fm_layout::layout_diagram(&ir);
        let bars = &layout.extensions.activation_bars;
        assert!(!bars.is_empty());
        let note = layout
            .extensions
            .sequence_notes
            .iter()
            .find(|note| note.text == "Working")
            .expect("working note");
        assert!(bars.iter().all(|bar| {
            bar.bounds.y < note.bounds.y
                && bar.bounds.y + bar.bounds.height >= note.bounds.y + note.bounds.height
        }));

        for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
            let config = SvgRenderConfig {
                backend,
                padding: 0.0,
                ..SvgRenderConfig::default()
            };
            let svg = render_svg_with_layout(&ir, &layout, &config);
            assert!(drawn(&svg).iter().any(|text| text == "Working"));
            let actual: Vec<[f32; 4]> = match backend {
                SvgBackend::LegacyLayout => svg
                    .split("<rect")
                    .filter_map(|tail| tail.split_once('>').map(|(tag, _)| tag))
                    .filter(|tag| tag.contains("class=\"fm-activation-bar"))
                    .map(|tag| {
                        let number = |name| {
                            sequence_svg_attribute(tag, name)
                                .parse::<f32>()
                                .expect("numeric rectangle attribute")
                        };
                        [
                            number("x") + layout.bounds.x,
                            number("y") + layout.bounds.y,
                            number("width"),
                            number("height"),
                        ]
                    })
                    .collect(),
                SvgBackend::Scene => {
                    let group = svg
                        .split_once("id=\"sequence-activations\"")
                        .expect("activation scene group")
                        .1
                        .split_once("</g>")
                        .expect("closed activation group")
                        .0;
                    group
                        .split("<path")
                        .skip(1)
                        .map(|tail| {
                            let tag = tail.split_once('>').expect("path element").0;
                            let coordinates: Vec<f32> = sequence_svg_attribute(tag, "d")
                                .split(|ch: char| {
                                    ch.is_ascii_whitespace() || matches!(ch, 'M' | 'L' | 'Z' | ',')
                                })
                                .filter(|value| !value.is_empty())
                                .map(|value| value.parse().expect("numeric path coordinate"))
                                .collect();
                            assert_eq!(coordinates.len(), 8, "activation rectangle: {tag}");
                            assert_eq!(coordinates[1], coordinates[3]);
                            assert_eq!(coordinates[2], coordinates[4]);
                            assert_eq!(coordinates[5], coordinates[7]);
                            assert_eq!(coordinates[6], coordinates[0]);
                            [
                                coordinates[0],
                                coordinates[1],
                                coordinates[2] - coordinates[0],
                                coordinates[5] - coordinates[1],
                            ]
                        })
                        .collect()
                }
            };
            assert_eq!(actual.len(), bars.len(), "{backend:?}: {source}");
            for (actual, bar) in actual.iter().zip(bars) {
                let expected = [
                    bar.bounds.x,
                    bar.bounds.y,
                    bar.bounds.width,
                    bar.bounds.height,
                ];
                for (actual, expected) in actual.iter().zip(expected) {
                    assert!((actual - expected).abs() < 0.03, "{backend:?}: {source}");
                }
            }
            assert_eq!(svg, render_svg_with_layout(&ir, &layout, &config));
        }
    }
}

#[test]
fn mixed_case_sequence_directives_preserve_the_complete_rendered_diagram() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig, render_svg_with_layout};

    let canonical = "sequenceDiagram\n\
        participant Client as Client App\n\
        box Services\n\
        participant Server as API Backend\n\
        end\n\
        autonumber 7 2\n\
        activate Server\n\
        alt Valid Request\n\
        Client->>Server: MixedCase Payload\n\
        else Retry Request\n\
        Client->>Server: Retry Payload\n\
        end\n\
        Server-->>Client: Reply Body\n\
        deactivate Server\n\
        destroy Server\n\
        Client->>Server: Shutdown\n";
    let mixed_case = "sequenceDiagram\n\
        PaRtIcIpAnT Client AS Client App\n\
        BoX Services\n\
        PARTICIPANT Server As API Backend\n\
        EnD\n\
        AUTONUMBER 7 2\n\
        AcTiVaTe Server\n\
        ALT Valid Request\n\
        Client->>Server: MixedCase Payload\n\
        ElSe Retry Request\n\
        Client->>Server: Retry Payload\n\
        END\n\
        Server-->>Client: Reply Body\n\
        DEACTIVATE Server\n\
        DeStRoY Server\n\
        Client->>Server: Shutdown\n";
    let reference = fm_parser::parse(canonical);
    let parsed = fm_parser::parse(mixed_case);
    assert!(reference.warnings.is_empty(), "{:?}", reference.warnings);
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let layout = fm_layout::layout_diagram(&parsed.ir);
    let reference_layout = fm_layout::layout_diagram(&reference.ir);
    assert_eq!(layout.nodes.len(), 2);
    assert_eq!(layout.edges.len(), 4);
    assert_eq!(layout.clusters.len(), 1);
    assert_eq!(layout.extensions.activation_bars.len(), 1);
    assert_eq!(layout.extensions.sequence_lifecycle_markers.len(), 1);
    assert_eq!(layout.extensions.sequence_fragments.len(), 1);
    assert_eq!(layout.extensions, reference_layout.extensions);
    assert_eq!(layout.bounds, reference_layout.bounds);

    for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
        let config = SvgRenderConfig {
            backend,
            ..SvgRenderConfig::default()
        };
        let svg = render_svg_with_layout(&parsed.ir, &layout, &config);
        let reference_svg = render_svg_with_layout(&reference.ir, &reference_layout, &config);
        assert_eq!(svg, reference_svg, "{backend:?}");
        let text = drawn(&svg);
        for expected in [
            "Client App",
            "API Backend",
            "Services",
            "Valid Request",
            "Retry Request",
            "MixedCase Payload",
            "Retry Payload",
            "Reply Body",
            "Shutdown",
        ] {
            assert!(
                text.iter().any(|run| run.contains(expected)),
                "{backend:?} dropped {expected:?}: {text:?}"
            );
        }
    }
}

#[test]
fn forward_lifecycle_directives_reach_layout_and_both_svg_backends() {
    use fm_render_svg::{SvgBackend, SvgRenderConfig, render_svg_with_layout};

    for (body, activation_count, destroy_count) in [
        (
            "activate Server\nClient->>Server: Request\n\
             Server-->>Client: Response\ndeactivate Server\n",
            1,
            0,
        ),
        ("destroy Server\nClient->>Server: Shutdown\n", 0, 1),
    ] {
        let parsed = fm_parser::parse(&format!("sequenceDiagram\n{body}"));
        let declared = fm_parser::parse(&format!(
            "sequenceDiagram\nparticipant Client\nparticipant Server\n{body}"
        ));
        assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        assert!(declared.warnings.is_empty(), "{:?}", declared.warnings);
        assert_eq!(
            parsed
                .ir
                .nodes
                .iter()
                .map(|node| node.id.as_str())
                .collect::<Vec<_>>(),
            ["Client", "Server"],
            "a forward directive must not reorder the participant columns"
        );
        let layout = fm_layout::layout_diagram(&parsed.ir);
        let reference = fm_layout::layout_diagram(&declared.ir);
        assert_eq!(layout.extensions.activation_bars.len(), activation_count);
        assert_eq!(
            layout.extensions.sequence_lifecycle_markers.len(),
            destroy_count
        );
        assert_eq!(
            layout.extensions.activation_bars,
            reference.extensions.activation_bars
        );
        assert_eq!(
            layout.extensions.sequence_lifecycle_markers,
            reference.extensions.sequence_lifecycle_markers
        );
        for (actual, expected) in layout.nodes.iter().zip(&reference.nodes) {
            assert_eq!(actual.node_id, expected.node_id);
            assert_eq!(actual.bounds, expected.bounds);
        }

        for backend in [SvgBackend::LegacyLayout, SvgBackend::Scene] {
            let config = SvgRenderConfig {
                backend,
                ..SvgRenderConfig::default()
            };
            let svg = render_svg_with_layout(&parsed.ir, &layout, &config);
            let text = drawn(&svg);
            for participant in ["Client", "Server"] {
                assert!(text.iter().any(|run| run == participant), "{backend:?}");
            }
            if activation_count > 0 {
                let marker = match backend {
                    SvgBackend::LegacyLayout => "class=\"fm-activation-bar\"",
                    SvgBackend::Scene => "id=\"sequence-activations\"",
                };
                assert!(svg.contains(marker), "{backend:?}: {body}");
            }
            if destroy_count > 0 {
                let marker = match backend {
                    SvgBackend::LegacyLayout => "class=\"fm-sequence-destroy-marker\"",
                    SvgBackend::Scene => "id=\"sequence-lifecycle\"",
                };
                assert!(svg.contains(marker), "{backend:?}: {body}");
            }
            assert_eq!(svg, render_svg_with_layout(&parsed.ir, &layout, &config));
        }
    }
}
