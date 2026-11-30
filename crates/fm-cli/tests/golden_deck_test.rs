//! Golden deck-manifest corpus + property suites (bd-xj5nc, epic bd-z7g6k).
//!
//! The manifest is an EXTERNAL contract (schema 1.1.0, additive-only within 1.x): third-party
//! players build against its field semantics, and the showcase/CLI embed it verbatim. These
//! goldens pin full manifest JSON per fixture — discovered from disk with a minimum-count
//! floor (the `golden_layout_test` lesson: hand-listed corpora rot silently) — plus one full
//! `talk.html` byte golden so template drift (escaping regressions, a lost `<\/script` guard)
//! fails as a red diff instead of shipping as an XSS-adjacent bug.
//!
//! Regenerate with `BLESS_DECK=1 cargo test -p frankenmermaid-cli --test golden_deck_test`.

use fm_core::DeckManifest;
use fm_layout::layout_diagram;
use fm_parser::parse;
use fm_render_svg::{SvgRenderConfig, deck_manifest, render_svg_with_deck};
use proptest::prelude::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn deck_golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("golden")
        .join("deck")
}

/// Disk-discovered fixture ids, with a floor so a vanished fixture cannot silently stop
/// being checked.
fn case_ids() -> Vec<String> {
    let mut ids: Vec<String> = fs::read_dir(deck_golden_dir())
        .expect("read deck golden directory")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension()?.to_str()? != "mmd" {
                return None;
            }
            Some(path.file_stem()?.to_str()?.to_string())
        })
        .collect();
    ids.sort();
    assert!(
        ids.len() >= 8,
        "the deck golden corpus has shrunk to {} fixtures; cases are discovered from disk, so \
         a vanished fixture silently stops being checked",
        ids.len()
    );
    ids
}

fn manifest_for_case(case: &str) -> (String, DeckManifest, String) {
    let source =
        fs::read_to_string(deck_golden_dir().join(format!("{case}.mmd"))).expect("read fixture");
    let parsed = parse(&source);
    let layout = layout_diagram(&parsed.ir);
    let config = SvgRenderConfig::default();
    let (svg, manifest) = render_svg_with_deck(&parsed.ir, &layout, &config);
    let manifest = manifest.unwrap_or_else(|| panic!("fixture {case} must produce a manifest"));
    (source, manifest, svg)
}

#[test]
fn speaker_notes_travel_in_the_manifest_without_becoming_audience_content() {
    let source = r#"%%{deck: {slides: [{id: "one", nodes: ["A"], caption: "Audience", notes: "Cue: 雪"}, {id: "two", nodes: ["B"]}]}}%%
flowchart LR
A --> B"#;
    let parsed = parse(source);
    let layout = layout_diagram(&parsed.ir);
    let (svg, manifest) = render_svg_with_deck(&parsed.ir, &layout, &SvgRenderConfig::default());
    let manifest = manifest.expect("a graph deck");
    assert_eq!(manifest.slides[0].caption, "Audience");
    assert_eq!(manifest.slides[0].notes, "Cue: 雪");
    assert!(!svg.contains("Cue: 雪"));
    let json = serde_json::to_value(&manifest).unwrap();
    assert_eq!(json["slides"][0]["notes"], "Cue: 雪");
    assert!(json["slides"][1].get("notes").is_none());
    let decoded: DeckManifest = serde_json::from_value(json).unwrap();
    assert_eq!(decoded.slides[1].notes, "");
}

#[test]
fn deck_manifests_match_checked_in_goldens() {
    let bless = std::env::var("BLESS_DECK").is_ok();
    for case in case_ids() {
        let (_, manifest, svg) = manifest_for_case(&case);
        let actual = serde_json::to_string_pretty(&manifest).expect("serialize manifest") + "\n";
        let golden_path = deck_golden_dir().join(format!("{case}.deck.json"));
        if bless {
            fs::write(&golden_path, &actual).expect("bless deck golden");
        }
        let expected = fs::read_to_string(&golden_path).unwrap_or_else(|_| {
            panic!("missing golden {case}.deck.json; run with BLESS_DECK=1 to create it")
        });
        assert_eq!(
            actual, expected,
            "deck manifest drift for {case}; if intentional, re-bless with BLESS_DECK=1 and \
             review the diff"
        );

        // The cross-artifact join-key contract, on every golden: each manifest element id
        // exists verbatim in the paired SVG.
        for slide in &manifest.slides {
            for node in &slide.nodes {
                assert!(
                    svg.contains(&format!("id=\"{}\"", node.element_id)),
                    "{case}: node {} missing from SVG",
                    node.element_id
                );
            }
            for edge in &slide.edges {
                assert!(
                    svg.contains(&format!("id=\"{}\"", edge.element_id)),
                    "{case}: edge {} missing from SVG",
                    edge.element_id
                );
            }
            for cluster in &slide.clusters {
                assert!(
                    svg.contains(&format!("id=\"{}\"", cluster.element_id)),
                    "{case}: cluster {} missing from SVG",
                    cluster.element_id
                );
            }
        }
        // Schema 1.1 also exposes whole-diagram geometry and endpoint joins, including edges
        // that belong to no slide. Browser namespacing validates these before playback too.
        for id in manifest.node_geometry.keys() {
            assert!(
                svg.contains(&format!("id=\"{id}\"")),
                "{case}: geometry {id} missing from SVG"
            );
        }
        for (id, endpoints) in &manifest.edge_endpoints {
            for joined_id in [id, &endpoints.from_element_id, &endpoints.to_element_id] {
                assert!(
                    svg.contains(&format!("id=\"{joined_id}\"")),
                    "{case}: endpoint join {joined_id} missing from SVG"
                );
            }
        }

        // ViewBox equality (closes the D5 loop): the manifest's viewBox equals the rendered
        // SVG's viewBox attribute NUMERICALLY — the SVG prints full float precision while
        // the manifest rounds to two decimals, so the comparison is within 0.01.
        let svg_viewbox: Vec<f32> = svg
            .split("viewBox=\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .map(|numbers| {
                numbers
                    .split_whitespace()
                    .filter_map(|token| token.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(svg_viewbox.len(), 4, "{case}: SVG viewBox unparsable");
        for (manifest_value, svg_value) in [
            manifest.view_box.x,
            manifest.view_box.y,
            manifest.view_box.width,
            manifest.view_box.height,
        ]
        .into_iter()
        .zip(&svg_viewbox)
        {
            assert!(
                (manifest_value - svg_value).abs() <= 0.01,
                "{case}: manifest viewBox {manifest_value} vs SVG {svg_value}"
            );
        }
    }
}

/// Semantic invariants every golden must satisfy — checked against the FRESH manifest so a
/// bad bless cannot grandfather a violation in.
#[test]
fn deck_golden_corpus_satisfies_manifest_invariants() {
    for case in case_ids() {
        let (_, manifest, _) = manifest_for_case(&case);
        assert_eq!(manifest.schema_version, "1.1.0");
        for slide in &manifest.slides {
            // Bounds within the viewBox (small epsilon for 2dp rounding).
            assert!(slide.bounds.x >= manifest.view_box.x - 0.01, "{case}");
            assert!(slide.bounds.y >= manifest.view_box.y - 0.01, "{case}");
            assert!(
                slide.bounds.x + slide.bounds.width
                    <= manifest.view_box.x + manifest.view_box.width + 0.01,
                "{case}/{}",
                slide.id
            );
            assert!(
                slide.bounds.y + slide.bounds.height
                    <= manifest.view_box.y + manifest.view_box.height + 0.01,
                "{case}/{}",
                slide.id
            );
            assert_manifest_step_invariants(&case, slide);
            // Morph joins (1.1.0): every slide member has home geometry.
            for node in &slide.nodes {
                assert!(
                    manifest.node_geometry.contains_key(&node.element_id),
                    "{case}/{}: {} missing from nodeGeometry",
                    slide.id,
                    node.element_id
                );
            }
        }
        // Every edge endpoint names a node the geometry map covers.
        for (edge_id, endpoints) in &manifest.edge_endpoints {
            assert!(
                manifest
                    .node_geometry
                    .contains_key(&endpoints.from_element_id)
                    && manifest
                        .node_geometry
                        .contains_key(&endpoints.to_element_id),
                "{case}: {edge_id} endpoints missing from nodeGeometry"
            );
        }
    }
}

fn assert_manifest_step_invariants(case: &str, slide: &fm_core::DeckManifestSlide) {
    let max = slide.max_step;
    // steps[] lists exactly 1..=maxStep, each non-empty, in the engine stagger order.
    assert_eq!(slide.steps.len(), max, "{case}/{}", slide.id);
    for (index, step) in slide.steps.iter().enumerate() {
        assert_eq!(step.step, index + 1, "{case}/{}", slide.id);
        assert!(!step.element_ids.is_empty(), "{case}/{}", slide.id);
    }
    // nodes[].step / edges[].step / clusters[].step are mutually consistent with steps[]:
    // an element with step k>0 appears in exactly steps[k], and nowhere else.
    let mut by_step: Vec<BTreeSet<&str>> = vec![BTreeSet::new(); max + 1];
    for node in &slide.nodes {
        assert!(node.step <= max, "{case}/{}", slide.id);
        if node.step > 0 {
            by_step[node.step].insert(node.element_id.as_str());
        }
    }
    for edge in &slide.edges {
        assert!(edge.step <= max, "{case}/{}", slide.id);
        if edge.step > 0 {
            by_step[edge.step].insert(edge.element_id.as_str());
        }
    }
    for cluster in &slide.clusters {
        assert!(cluster.step <= max, "{case}/{}", slide.id);
        if cluster.step > 0 {
            by_step[cluster.step].insert(cluster.element_id.as_str());
        }
        // Cluster step EQUALS the min step of its in-slide members: a cluster box appears
        // with its first member. (Member steps live on nodes[]; the cluster's members are
        // exactly the slide nodes inside it, which the engine derived the min from — the
        // invariant observable here is step <= every containing member's step is not
        // reconstructable without the IR, so we assert the emitted list consistency below.)
    }
    for (step_number, listed) in slide.steps.iter().enumerate().map(|(i, s)| (i + 1, s)) {
        let expected: BTreeSet<&str> = listed.element_ids.iter().map(String::as_str).collect();
        assert_eq!(
            by_step[step_number], expected,
            "{case}/{}: steps[{step_number}] disagrees with per-element step fields",
            slide.id
        );
    }
}

#[test]
fn deck_manifest_is_bit_identical_across_runs_for_every_golden() {
    for case in case_ids() {
        let source =
            fs::read_to_string(deck_golden_dir().join(format!("{case}.mmd"))).expect("fixture");
        let parsed = parse(&source);
        let layout = layout_diagram(&parsed.ir);
        let config = SvgRenderConfig::default();
        let first =
            serde_json::to_string(&deck_manifest(&parsed.ir, &layout, &config).expect("manifest"))
                .expect("serialize");
        let second =
            serde_json::to_string(&deck_manifest(&parsed.ir, &layout, &config).expect("manifest"))
                .expect("serialize");
        assert_eq!(
            first, second,
            "{case}: manifest must be bit-identical across runs"
        );
    }
}

/// One full `talk.html` byte golden: the template + manifest + SVG + runtime are all
/// deterministic, so any drift — placeholder typos, a lost `<\/script` guard, an escaping
/// regression — is a red diff here before it is a shipped bug.
#[test]
fn deck_talk_html_matches_checked_in_golden() {
    let bless = std::env::var("BLESS_DECK").is_ok();
    let fixture = deck_golden_dir().join("flowchart_subgraphs.mmd");
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args(["deck", fixture.to_str().unwrap()])
        .output()
        .expect("run deck");
    assert!(
        output.status.success(),
        "deck failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let actual = String::from_utf8(output.stdout).expect("html utf-8");
    let golden_path = deck_golden_dir().join("flowchart_subgraphs.talk.html");
    if bless {
        fs::write(&golden_path, &actual).expect("bless talk.html golden");
    }
    let expected = fs::read_to_string(&golden_path)
        .expect("missing talk.html golden; run with BLESS_DECK=1 to create it");
    assert_eq!(
        actual, expected,
        "talk.html drift; if intentional (template/runtime change), re-bless with BLESS_DECK=1"
    );
}

// ── Property suites ───────────────────────────────────────────────────

#[test]
fn deck_html_preserves_authored_template_markers_and_embeds_runtime() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let title = "{{TITLE}} {{BG}} {{FG}} {{MANIFEST_JSON}} {{RUNTIME_JS}} {{SVG_JS_STRING}} RUNTIME_JS </script> α";
    let source = fs::read_to_string(deck_golden_dir().join("flowchart_subgraphs.mmd"))
        .expect("fixture")
        .replace("Subgraph tour", title);
    let mut child = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args(["deck", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run deck");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(source.as_bytes())
        .expect("source");
    let output = child.wait_with_output().expect("deck result");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let html = String::from_utf8(output.stdout).expect("html");
    let manifest_block = html
        .split("<script type=\"application/json\" id=\"deck-manifest\">")
        .nth(1)
        .expect("manifest script")
        .split("</script>")
        .next()
        .expect("manifest contents");
    let manifest: serde_json::Value =
        serde_json::from_str(manifest_block).expect("valid manifest JSON");
    assert_eq!(manifest["title"], title);
    assert!(
        html.contains(include_str!("../src/deck_runtime.js")),
        "runtime must be embedded"
    );
    assert!(!html.contains("<script>RUNTIME_JS</script>"));
    assert!(
        html.contains(&fm_render_svg::escape_xml_text(title)),
        "literal title must remain escaped HTML"
    );
}

fn run_deck_cli(source: &str, args: &[&str]) -> std::process::Output {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut child = Command::new(env!("CARGO_BIN_EXE_fm-cli"))
        .args(["deck", "-"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run deck CLI");
    let written = child
        .stdin
        .take()
        .expect("source stdin")
        .write_all(source.as_bytes());
    let output = child.wait_with_output().expect("deck CLI result");
    if let Err(error) = written {
        // Invalid options can be rejected before stdin is consumed.
        assert!(
            !output.status.success() && error.kind() == std::io::ErrorKind::BrokenPipe,
            "write deck source: {error}"
        );
    }
    output
}

fn successful_deck_svg(source: &str, args: &[&str]) -> String {
    let output = run_deck_cli(source, args);
    assert!(
        output.status.success(),
        "deck {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("SVG UTF-8")
}

fn slide_svg_attribute<'a>(svg: &'a str, name: &str) -> &'a str {
    let root = svg.split_once('>').expect("SVG root").0;
    assert!(root.starts_with("<svg "));
    root.split_once(&format!(" {name}=\""))
        .unwrap_or_else(|| panic!("missing root attribute {name}"))
        .1
        .split_once('"')
        .expect("closed root attribute")
        .0
}

fn slide_export_css(svg: &str) -> &str {
    svg.split_once("<style")
        .expect("slide selection stylesheet")
        .1
        .split_once('>')
        .expect("stylesheet contents")
        .1
        .split_once("</style>")
        .expect("closed stylesheet")
        .0
}

#[test]
fn deck_cli_svg_exports_the_selected_slide_and_reveal_step() {
    let (source, manifest, _) = manifest_for_case("flowchart_subgraphs");
    let slide = manifest
        .slides
        .iter()
        .find(|slide| slide.id == "core")
        .unwrap();
    assert_eq!(slide.max_step, 2);
    let early = successful_deck_svg(
        &source,
        &[
            "--format", "svg", "--slide", "core", "--step", "0", "--width", "640", "--height",
            "360",
        ],
    );
    let complete = successful_deck_svg(
        &source,
        &["--format", "svg", "--slide", "core", "--width", "720"],
    );

    assert_eq!(slide_svg_attribute(&early, "width"), "640");
    assert_eq!(slide_svg_attribute(&early, "height"), "360");
    assert_eq!(slide_svg_attribute(&complete, "width"), "720");
    for (svg, step) in [(&early, 0), (&complete, slide.max_step)] {
        assert_eq!(slide_svg_attribute(svg, "data-deck-slide"), "core");
        assert_eq!(slide_svg_attribute(svg, "data-deck-step"), step.to_string());
        assert!(
            !svg.contains("<script"),
            "slide images need no player runtime"
        );
        assert!(!svg.contains("var("), "static SVG paints must be portable");
        let css = slide_export_css(svg);
        assert!(css.contains("display:none"));
        let visible_selectors = css
            .split('}')
            .filter_map(|rule| rule.split_once('{'))
            .filter(|(_, declarations)| declarations.trim() == "display:inline")
            .map(|(selectors, _)| selectors)
            .collect::<Vec<_>>()
            .join(",");
        for node in &slide.nodes {
            assert_eq!(
                visible_selectors.contains(&format!("#{}", node.element_id)),
                node.step <= step,
                "{} at reveal step {step}",
                node.element_id
            );
        }
        for edge in &slide.edges {
            assert_eq!(
                visible_selectors.contains(&format!("#{}", edge.element_id)),
                edge.step <= step,
                "{} at reveal step {step}",
                edge.element_id
            );
        }
        let intro = manifest
            .slides
            .iter()
            .find(|slide| slide.id == "intro")
            .unwrap();
        for node in &intro.nodes {
            assert!(
                !visible_selectors.contains(&format!("#{}", node.element_id)),
                "off-slide node {} must stay hidden",
                node.element_id
            );
        }

        let crop: Vec<f32> = slide_svg_attribute(svg, "viewBox")
            .split_ascii_whitespace()
            .map(|value| value.parse().expect("numeric crop coordinate"))
            .collect();
        assert_eq!(crop.len(), 4);
        let expected_x = (slide.bounds.x - slide.fit_margin).max(manifest.view_box.x);
        let expected_y = (slide.bounds.y - slide.fit_margin).max(manifest.view_box.y);
        let expected_right = (slide.bounds.x + slide.bounds.width + slide.fit_margin)
            .min(manifest.view_box.x + manifest.view_box.width);
        let expected_bottom = (slide.bounds.y + slide.bounds.height + slide.fit_margin)
            .min(manifest.view_box.y + manifest.view_box.height);
        for (actual, expected) in crop.iter().zip([
            expected_x,
            expected_y,
            expected_right - expected_x,
            expected_bottom - expected_y,
        ]) {
            assert!((actual - expected).abs() < 0.03, "selected slide crop");
        }
        if step == slide.max_step {
            let height: u32 = slide_svg_attribute(svg, "height").parse().unwrap();
            let scaled_height = 720.0 * f64::from(crop[3]) / f64::from(crop[2]);
            assert!(
                (f64::from(height) - scaled_height).abs() <= 1.0,
                "a width-only export preserves the slide aspect ratio"
            );
        }
    }
}

#[test]
fn deck_cli_slide_images_reject_invalid_selections_before_writing() {
    let source = fs::read_to_string(deck_golden_dir().join("flowchart_subgraphs.mmd"))
        .expect("deck fixture");
    for (args, expected) in [
        (vec!["--format", "svg"], "requires --slide"),
        (
            vec!["--format", "svg", "--slide", "missing"],
            "no deck slide has id",
        ),
        (
            vec!["--format", "svg", "--slide", "core", "--step", "99"],
            "reveal step 99",
        ),
        (
            vec!["--format", "html", "--slide", "core"],
            "require --format svg or png",
        ),
        (
            vec!["--format", "json", "--width", "320"],
            "require --format svg or png",
        ),
        (
            vec!["--format", "svg", "--slide", "core", "--width", "0"],
            "invalid value",
        ),
    ] {
        let output = run_deck_cli(&source, &args);
        assert!(!output.status.success(), "deck {args:?} should fail");
        assert!(
            output.stdout.is_empty(),
            "errors must not emit a partial image"
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(expected), "deck {args:?}: {error}");
    }

    let temp = tempfile::tempdir().expect("output directory");
    let path = temp.path().join("slide.svg");
    fs::write(&path, "existing image").expect("existing output");
    let output = run_deck_cli(
        &source,
        &[
            "--format",
            "svg",
            "--slide",
            "missing",
            "--output",
            path.to_str().unwrap(),
        ],
    );
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(&path).unwrap(), "existing image");
}

#[test]
fn deck_cli_static_export_reports_unsupported_diagram_families() {
    let source = "sequenceDiagram\n\
        %%{deck: {slides: [{id:'actors',nodes:['A','B']}]}}%%\n\
        participant A\nparticipant B\nA->>B: Request\nNote over A,B: Processing\n";
    let manifest = run_deck_cli(source, &["--format", "json"]);
    assert!(
        manifest.status.success(),
        "the family still supports deck manifests: {}",
        String::from_utf8_lossy(&manifest.stderr)
    );
    let image = run_deck_cli(source, &["--format", "svg", "--slide", "actors"]);
    assert!(!image.status.success());
    assert!(image.stdout.is_empty());
    let error = String::from_utf8_lossy(&image.stderr);
    assert!(error.contains("does not support"), "{error}");
}

#[cfg(not(feature = "png"))]
#[test]
fn deck_cli_png_reports_the_required_feature() {
    let source = fs::read_to_string(deck_golden_dir().join("flowchart_subgraphs.mmd"))
        .expect("deck fixture");
    let output = run_deck_cli(&source, &["--format", "png", "--slide", "core"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("PNG output requires the 'png' feature"),
        "{error}"
    );
}

#[cfg(feature = "png")]
#[test]
fn deck_cli_png_paints_reveal_steps_at_the_requested_dimensions() {
    use resvg::tiny_skia::Pixmap;

    let source = "flowchart LR\n\
        %%{deck: {slides: [\n\
          {id:'focus',nodes:['A','B'],reveal:[['B']],fitMargin:10000},\n\
          {id:'all',nodes:['*'],fitMargin:10000}\n\
        ]}}%%\n\
        A[Visible blue] -->|selected magenta edge| B[Revealed orange]\n\
        A --> H[Off-slide green]\nH --> B\n\
        style A fill:#1749d9,stroke:#1749d9,color:#ffffff\n\
        style B fill:#f4b112,stroke:#f4b112,color:#000000\n\
        style H fill:#16cd94,stroke:#16cd94,color:#000000\n\
        linkStyle 0 stroke:#d11857,stroke-width:6,color:#111111\n";
    let before = run_deck_cli(
        source,
        &[
            "--format", "png", "--slide", "focus", "--step", "0", "--width", "640", "--height",
            "360",
        ],
    );
    assert!(
        before.status.success(),
        "{}",
        String::from_utf8_lossy(&before.stderr)
    );

    let temp = tempfile::tempdir().expect("output directory");
    let path = temp.path().join("slide.png");
    let complete = run_deck_cli(
        source,
        &[
            "--format",
            "png",
            "--slide",
            "focus",
            "--width",
            "640",
            "--height",
            "360",
            "--output",
            path.to_str().unwrap(),
        ],
    );
    assert!(
        complete.status.success(),
        "{}",
        String::from_utf8_lossy(&complete.stderr)
    );
    assert!(
        complete.stdout.is_empty(),
        "file export leaves stdout empty"
    );
    let complete = fs::read(path).expect("PNG file");
    for bytes in [&before.stdout, &complete] {
        assert!(bytes.len() > 33, "PNG includes image data after its header");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&bytes[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 640);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 360);
    }
    let all = run_deck_cli(
        source,
        &[
            "--format", "png", "--slide", "all", "--width", "640", "--height", "360",
        ],
    );
    assert!(
        all.status.success(),
        "{}",
        String::from_utf8_lossy(&all.stderr)
    );
    let before = Pixmap::decode_png(&before.stdout).expect("decode initial slide pixels");
    let complete = Pixmap::decode_png(&complete).expect("decode complete slide pixels");
    let all = Pixmap::decode_png(&all.stdout).expect("decode all-members control pixels");
    let painted_pixels = |pixmap: &Pixmap, expected: [u8; 3]| {
        pixmap
            .data()
            .chunks_exact(4)
            .filter(|pixel| {
                pixel[3] == 255
                    && pixel[..3]
                        .iter()
                        .zip(expected)
                        .all(|(actual, expected)| actual.abs_diff(expected) <= 2)
            })
            .count()
    };
    let (blue, orange, green, magenta) =
        ([23, 73, 217], [244, 177, 18], [22, 205, 148], [209, 24, 87]);
    for pixmap in [&before, &complete] {
        assert_eq!((pixmap.width(), pixmap.height()), (640, 360));
        assert!(
            painted_pixels(pixmap, blue) > 20,
            "selected node remains painted"
        );
        assert_eq!(
            painted_pixels(pixmap, green),
            0,
            "off-slide node stays hidden"
        );
    }
    assert!(
        painted_pixels(&all, green) > 20,
        "the off-slide color is renderable inside this full-diagram crop"
    );
    assert_eq!(
        painted_pixels(&before, orange),
        0,
        "later node is unrevealed"
    );
    assert!(
        painted_pixels(&complete, orange) > 20,
        "revealed node is painted"
    );
    assert_eq!(
        painted_pixels(&before, magenta),
        0,
        "later edge is unrevealed"
    );
    assert!(
        painted_pixels(&complete, magenta) > 20,
        "a selected labeled edge must paint its child path, not only its neutral text label"
    );
}

/// A generated diagram + deck for the property suites: always a SUPPORTED family
/// (flowchart), sometimes with a subgraph, with authored/auto/no reveals and each edge
/// policy — plus arbitrary junk selectors to exercise degradation.
fn deck_source_strategy() -> impl Strategy<Value = String> {
    (
        2usize..8,                 // node count
        prop::bool::ANY,           // wrap tail nodes in a subgraph
        0usize..3,                 // reveal flavor: none / auto / groups
        0usize..3,                 // edge policy index
        prop::bool::ANY,           // include a junk selector
        prop::bool::ANY,           // include an invisible layout-only link
        prop::bool::ANY,           // include an automatically bundled duplicate edge
    )
        .prop_map(|(nodes, subgraph, reveal, edges, junk, invisible, duplicate)| {
            let mut body = String::from("flowchart LR\n");
            for index in 1..nodes {
                body.push_str(&format!("  n{} --> n{}\n", index - 1, index));
            }
            if invisible {
                body.push_str(&format!("  n0 ~~~ n{}\n", nodes - 1));
            }
            if duplicate {
                body.push_str("  n0 --> n1\n");
            }
            if subgraph {
                body.push_str("  subgraph grp\n    n0\n  end\n");
            }
            let reveal_clause = match reveal {
                1 => ", reveal: 'auto'".to_string(),
                2 => ", reveal: [['n1'], ['n0']]".to_string(),
                _ => String::new(),
            };
            let edges_clause = match edges {
                1 => ", edges: 'touching'",
                2 => ", edges: 'none'",
                _ => "",
            };
            let junk_selector = if junk { ", 'zzz-missing'" } else { "" };
            format!(
                "%%{{deck: {{slides: [{{id: 's', nodes: ['*'{junk_selector}]{reveal_clause}{edges_clause}}}, {{id: 't', nodes: ['n0', 'n1']}}]}}}}%%\n{body}"
            )
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// TOTALITY: parse + layout + manifest never panic, whatever the deck says.
    #[test]
    fn deck_pipeline_is_total(source in deck_source_strategy()) {
        let parsed = parse(&source);
        let layout = layout_diagram(&parsed.ir);
        let _ = deck_manifest(&parsed.ir, &layout, &SvgRenderConfig::default());
    }

    /// TOTALITY under mutilation: truncating the directive mid-payload (an unterminated or
    /// syntactically broken deck) must degrade, never crash.
    #[test]
    fn mutilated_deck_directives_never_panic(
        source in deck_source_strategy(),
        cut in 0.1f64..0.9,
    ) {
        let deck_end = source.find("}%%").map_or(source.len(), |i| i + 3);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cut_at = ((deck_end as f64) * cut) as usize;
        let mut mutilated = String::new();
        for (index, ch) in source.char_indices() {
            if index != cut_at {
                mutilated.push(ch);
            }
        }
        let parsed = parse(&mutilated);
        let layout = layout_diagram(&parsed.ir);
        let _ = deck_manifest(&parsed.ir, &layout, &SvgRenderConfig::default());
    }

    /// CROSS-ARTIFACT (the flagship invariant): every element id the manifest references
    /// exists verbatim in the paired SVG.
    #[test]
    fn manifest_element_ids_exist_in_the_svg(source in deck_source_strategy()) {
        let parsed = parse(&source);
        let layout = layout_diagram(&parsed.ir);
        let (svg, manifest) =
            render_svg_with_deck(&parsed.ir, &layout, &SvgRenderConfig::default());
        if let Some(manifest) = manifest {
            for id in manifest.node_geometry.keys() {
                let needle = format!("id=\"{id}\"");
                prop_assert!(svg.contains(&needle), "missing geometry id {needle}");
            }
            for (id, endpoints) in &manifest.edge_endpoints {
                for joined_id in [id, &endpoints.from_element_id, &endpoints.to_element_id] {
                    let needle = format!("id=\"{joined_id}\"");
                    prop_assert!(svg.contains(&needle), "missing endpoint join {needle}");
                }
            }
            for slide in &manifest.slides {
                for node in &slide.nodes {
                    let needle = format!("id=\"{}\"", node.element_id);
                    prop_assert!(svg.contains(&needle), "missing node id {needle}");
                }
                for edge in &slide.edges {
                    let needle = format!("id=\"{}\"", edge.element_id);
                    prop_assert!(svg.contains(&needle), "missing edge id {needle}");
                }
                for cluster in &slide.clusters {
                    let needle = format!("id=\"{}\"", cluster.element_id);
                    prop_assert!(svg.contains(&needle), "missing cluster id {needle}");
                }
                // Bounds containment + step sanity on generated inputs too.
                prop_assert!(slide.bounds.x >= manifest.view_box.x - 0.01);
                prop_assert!(
                    slide.bounds.x + slide.bounds.width
                        <= manifest.view_box.x + manifest.view_box.width + 0.01
                );
                assert_manifest_step_invariants("generated", slide);
            }
        }
    }
}
