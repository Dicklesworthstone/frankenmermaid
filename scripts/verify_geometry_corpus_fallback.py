#!/usr/bin/env python3
"""Run the exported geometry corpus against franken_markdown's independent diagram fallback.

Consumes ONLY the parser-independent JSON corpus (e.g. `evidence/geometry_corpus_v1.json`),
renders each case through the franken_markdown CLI (`render --to html -`), parses the emitted
SVG (or detects code-block / placeholder fallback so a placeholder is NEVER treated as a pass),
and writes a structured disagreement and unsupported-case report.
"""

from __future__ import annotations

import argparse
import html
import json
import os
import re
import subprocess
import sys
import xml.etree.ElementTree as ET
from pathlib import Path
from typing import Any


SVG_RE = re.compile(r"<svg\b[^>]*class=\"[^\"]*-diagram[^\"]*\"[^>]*>.*?</svg>", re.S)
ANY_SVG_RE = re.compile(r"<svg\b[^>]*>.*?</svg>", re.S)
CODE_BLOCK_RE = re.compile(r"<pre\b[^>]*>\s*<code\b[^>]*class=\"[^\"]*language-mermaid", re.S)
SEMVER_RE = re.compile(r"\b(\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?)\b")
PLACEHOLDER_MARKERS = (
    "diagram unavailable",
    "placeholder diagram",
    "unsupported diagram",
    "diagram omitted",
)


def normalize_diagram_classes(raw_class: str) -> list[str]:
    tokens: list[str] = []
    for tok in raw_class.split():
        if "-" in tok:
            tokens.append(tok.split("-", 1)[1])
        else:
            tokens.append(tok)
    return tokens


def parse_svg_geometry(svg_xml: str) -> dict[str, Any]:
    root = ET.fromstring(svg_xml)
    diagram_classes = normalize_diagram_classes(root.attrib.get("class", ""))
    vb_raw = root.attrib.get("viewBox", "")
    view_box = None
    if vb_raw:
        parts = [float(p) for p in vb_raw.replace(",", " ").split()]
        if len(parts) == 4:
            view_box = [round(p, 2) for p in parts]

    node_shapes = 0
    edge_elements = 0
    group_rects = 0
    markers: list[str] = []
    texts: list[str] = []

    for elem in root.iter():
        tag = elem.tag.split("}")[-1]
        cls = elem.attrib.get("class", "")
        if tag == "marker":
            mid = elem.attrib.get("id")
            if mid:
                markers.append(mid.split("-", 1)[1] if "-" in mid else mid)
        elif tag in ("rect", "polygon", "circle", "ellipse"):
            if "subgraph" in cls or "cluster" in cls or "group" in cls:
                group_rects += 1
            elif "label-bg" not in cls and "edge" not in cls:
                node_shapes += 1
        elif tag in ("line", "path", "polyline"):
            if "edge" in cls or "arrow" in cls or "connector" in cls or "msg" in cls:
                edge_elements += 1
        elif tag == "text":
            txt = "".join(elem.itertext()).strip()
            if txt:
                texts.append(txt)

    return {
        "diagram_classes": diagram_classes,
        "view_box": view_box,
        "node_shape_count": node_shapes,
        "group_rect_count": group_rects,
        "edge_element_count": edge_elements,
        "marker_kinds": markers,
        "texts": texts,
    }


def run_fallback_case(fallback_bin: str, source: str, language: str) -> dict[str, Any]:
    markdown = f"```{language}\n{source.rstrip()}\n```\n"
    proc = subprocess.run(
        [fallback_bin, "render", "--to", "html", "-"],
        input=markdown.encode("utf-8"),
        capture_output=True,
        timeout=30,
        check=False,
    )
    stdout = proc.stdout.decode("utf-8", errors="replace")
    stderr = proc.stderr.decode("utf-8", errors="replace")
    if proc.returncode != 0:
        return {
            "fallback_outcome": "cli_error",
            "exit_code": proc.returncode,
            "stderr_excerpt": stderr.strip()[:240],
        }

    m = SVG_RE.search(stdout) or ANY_SVG_RE.search(stdout)
    if m:
        svg_xml = m.group(0)
        lower = svg_xml.lower()
        if any(marker in lower for marker in PLACEHOLDER_MARKERS):
            return {
                "fallback_outcome": "placeholder_rejected",
                "svg_bytes": len(svg_xml),
            }
        try:
            geom = parse_svg_geometry(svg_xml)
        except ET.ParseError as exc:
            return {
                "fallback_outcome": "invalid_svg",
                "error": str(exc),
            }
        return {
            "fallback_outcome": "rendered_svg",
            "svg_bytes": len(svg_xml),
            "svg_geometry": geom,
        }

    first_line = source.strip().splitlines()[0] if source.strip() else ""
    if CODE_BLOCK_RE.search(stdout) or (first_line and html.escape(first_line) in stdout):
        return {
            "fallback_outcome": "code_block_fallback",
            "html_bytes": len(stdout),
        }

    return {
        "fallback_outcome": "no_diagram_emitted",
        "html_bytes": len(stdout),
    }


def evaluate_case(case: dict[str, Any], probe: dict[str, Any]) -> dict[str, Any]:
    expected = case["expected"]
    canonical_status = expected["status"]
    fallback_outcome = probe["fallback_outcome"]
    disagreements: list[str] = []

    if canonical_status == "rejected":
        if fallback_outcome in ("code_block_fallback", "cli_error", "no_diagram_emitted"):
            classification = "both_rejected_bounded"
            passed_equivalence = True
        elif fallback_outcome == "placeholder_rejected":
            classification = "disagreement_placeholder_emitted"
            disagreements.append("fallback emitted placeholder diagram instead of clean rejection")
            passed_equivalence = False
        else:
            classification = "disagreement_fallback_accepted_rejected_input"
            disagreements.append(
                f"canonical rejected ({expected['rejection']['kind']}), "
                f"but fallback emitted {fallback_outcome}"
            )
            passed_equivalence = False
    else:
        geom = expected["geometry"]
        if fallback_outcome != "rendered_svg":
            classification = "unsupported_in_fallback"
            disagreements.append(
                f"canonical produced valid {geom['diagram_type']} diagram, "
                f"but fallback returned `{fallback_outcome}` (never treated as pass)"
            )
            passed_equivalence = False
        else:
            svg = probe["svg_geometry"]
            fb_texts = svg["texts"]
            for node in geom["nodes"]:
                label = node["label"]
                if label and not any(label in t for t in fb_texts):
                    disagreements.append(f"missing node label `{label}` in fallback SVG")
            for grp in geom["groups"]:
                title = grp.get("title")
                if title and not any(title in t for t in fb_texts):
                    disagreements.append(f"missing group title `{title}` in fallback SVG")
            for edge in geom["edges"]:
                lbl = edge.get("label")
                if lbl and not any(lbl in t for t in fb_texts):
                    disagreements.append(f"missing edge label `{lbl}` in fallback SVG")

            vb = svg.get("view_box")
            cb = geom["bounds"]
            if vb is None:
                disagreements.append("fallback SVG omitted viewBox")
            else:
                dw = abs(vb[2] - cb["width"])
                dh = abs(vb[3] - cb["height"])
                if dw > 1.0 or dh > 1.0:
                    disagreements.append(
                        f"bounds differ: canonical=({cb['width']:.2f}x{cb['height']:.2f}) "
                        f"vs fallback_viewBox=({vb[2]:.2f}x{vb[3]:.2f})"
                    )

            if geom["groups"] and svg["group_rect_count"] == 0:
                disagreements.append(
                    f"canonical has {len(geom['groups'])} group(s), "
                    "fallback SVG emitted 0 explicit group/cluster rects"
                )

            if disagreements:
                only_bounds = all(d.startswith("bounds differ:") for d in disagreements)
                classification = (
                    "semantic_agreed_geometry_differs" if only_bounds else "disagreement"
                )
                passed_equivalence = False
            else:
                classification = "agreed_exact"
                passed_equivalence = True

    entry = {
        "case_id": case["id"],
        "category": case["category"],
        "canonical_outcome": canonical_status,
        "fallback_outcome": fallback_outcome,
        "classification": classification,
        "passed_equivalence": passed_equivalence,
        "disagreements": disagreements,
    }
    if "svg_geometry" in probe:
        entry["fallback_svg_summary"] = probe["svg_geometry"]
    return entry


def parse_semver(raw: str) -> str:
    m = SEMVER_RE.search(raw)
    return m.group(1) if m else "unknown"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--corpus", required=True, help="Path to geometry_corpus_v1.json")
    parser.add_argument(
        "--fallback-bin",
        default=os.environ.get("FM_FALLBACK_MARKDOWN_BIN"),
        help="Path to franken_markdown CLI binary (or set FM_FALLBACK_MARKDOWN_BIN)",
    )
    parser.add_argument("--out", help="Write JSON report to this path (else stdout)")
    args = parser.parse_args()

    if not args.fallback_bin:
        sys.stderr.write(
            "error: pass --fallback-bin or set FM_FALLBACK_MARKDOWN_BIN to the franken_markdown binary\n"
        )
        return 2

    corpus_path = Path(args.corpus)
    corpus = json.loads(corpus_path.read_text(encoding="utf-8"))

    ver_proc = subprocess.run(
        [args.fallback_bin, "--version"],
        capture_output=True,
        text=True,
        timeout=10,
        check=True,
    )
    fallback_version = parse_semver(ver_proc.stdout.strip())

    results = []
    counts: dict[str, int] = {}
    for case in corpus["cases"]:
        probe = run_fallback_case(args.fallback_bin, case["source"], case["language"])
        evaluated = evaluate_case(case, probe)
        results.append(evaluated)
        cls = evaluated["classification"]
        counts[cls] = counts.get(cls, 0) + 1

    report = {
        "schema_version": 1,
        "corpus_schema_version": corpus["schema_version"],
        "fallback_engine": "franken_markdown",
        "fallback_version": fallback_version,
        "total_cases": len(results),
        "classification_counts": dict(sorted(counts.items())),
        "placeholder_treated_as_pass": False,
        "results": results,
    }
    encoded = json.dumps(report, indent=2, ensure_ascii=False) + "\n"
    if args.out:
        Path(args.out).write_text(encoded, encoding="utf-8")
    else:
        sys.stdout.write(encoded)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
