#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE_DIR="$ROOT_DIR/crates/fm-wasm"
OUT_DIR="$ROOT_DIR/pkg"
OUT_NAME="frankenmermaid"
PACKAGE_NAME="@frankenmermaid/core"
PACKAGE_DESCRIPTION="Rust-first Mermaid-compatible diagram engine for WebAssembly and browser rendering."
PACKAGE_REPOSITORY_URL="git+https://github.com/Dicklesworthstone/frankenmermaid.git"
PACKAGE_HOMEPAGE="https://github.com/Dicklesworthstone/frankenmermaid#readme"
PACKAGE_BUGS_URL="https://github.com/Dicklesworthstone/frankenmermaid/issues"
CAPABILITY_MATRIX_JSON="$ROOT_DIR/evidence/capability_matrix.json"
WASM_PATH="$OUT_DIR/${OUT_NAME}_bg.wasm"
TARGET_FEATURES="+bulk-memory,+mutable-globals,+nontrapping-fptoint,+sign-ext,+reference-types,+multivalue"
RUST_SIZE_FLAGS="-Zlocation-detail=none -Zfmt-debug=none -Zunstable-options -Cpanic=immediate-abort"
# Gzipped-wasm ceiling. Raised 500K -> 540K on 2026-07-24: the committed pkg/ had drifted ~2
# months behind source (last regenerated May), so it predated the IncrementalLayoutEngine
# integration and the parseLens/applyParseLensEdit bindings. The first regeneration since
# (which also carries the GH#3 web-time/Instant fix) legitimately lands at ~506K gzip; the
# growth is accumulated fm-wasm/fm-layout functionality, not bloat from this change. wasm-opt
# already runs -Oz --converge, so this reflects real code size. Keep tightening opportunistically.
#
# Raised 590K -> 650K on 2026-08-24 for the accumulated workspace and layout features
# (24 diagram types, DOT bridge, CGA edge routing, incremental Adapton caching, lens system).
#
# Raised 650K -> 680K on 2026-08-26 for the graph-deck feature (bd-cb9oi): the renderDeck
# export links fm-render-svg's deck scene-resolution/projection plus DeckManifest
# serialization, measured at +26.8K gzip (642.7K -> 669.6K). Shrink attempts logged in the
# bead: routing serialization through serde_json + JSON.parse instead of serde_wasm_bindgen
# recovered only 254 raw bytes (reverted for API uniformity) — the cost is the feature's
# resolution logic, not the serializer. Headroom after raise: ~10K.
#
# Raised 680K -> 690K on 2026-08-27 for the radar-beta diagram family (bd-sk4dv). MEASURED across
# this session's three builds, so the cost is attributed rather than assumed:
#   686057 gzip  before treemap
#   691733 gzip  after treemap  (+5676, and it PASSED under the 680K ceiling — no raise needed)
#   697170 gzip  after radar    (+5437, 850 bytes over the ceiling, i.e. 0.12%)
# So this raise is attributable to radar alone: a whole diagram family — parser, polar layout,
# cardinal-spline renderer — for 5.3K gzip. wasm-opt already runs -Oz --converge, so this is real
# code size, not slack. Headroom after raise: ~9.2K.
#
# Raised 690K -> 700K on 2026-08-27 while repairing a stale pkg/: the committed package had been
# rebuilt from a pre-morph tree (schema 1.0.0, no nodeGeometry/edgeEndpoints, Map-typed manifest
# fields), so a fresh build of the ACTUAL head was the first honest measurement in several
# features' worth of landings. Measured: 708507 gzip, 1937 bytes (0.27%) over the 690K ceiling.
# Attribution: the morph manifest joins were already inside the ceiling at 684717 on their own
# build; the remainder is the parser wave that landed against the stale pkg without paying here —
# transitive forward-declared subgraph endpoints (bd-dw2a9), empty-subgraph-as-rect (bd-kat55),
# labelled-endpoint subgraph resolution (bd-honvo), and cluster classDef propagation (bd-6cdzy).
# wasm-opt still runs -Oz --converge. Headroom after raise: ~8.3K.
#
# Raised 700K -> 701K on 2026-08-29 (bd-zrz6r): the parity/support-matrix wave since the 700K
# raise (bd-zlmow) consumed the ~8.3K headroom and left HEAD 180 bytes over. MEASURED at HEAD:
# 716980 gzip, +180 (0.025%) over the 700K ceiling. Attribution: ~60 engine commits since
# bd-zlmow, dominated by the bd-1buv incumbent-parity sweep (title table, subgraph fixed-point,
# autonumber circles, ER crow's-foot markers, sankey rounding), the bd-5k51.1 support-matrix
# wave (C4 directional relationships/legends/numbering, WebGPU sequence fragments, canvas
# dividers), the bd-1t7l lens family (rank-local LayoutLens, wasm DiagramLens composition), and
# the bd-6qd.4 config-schema validators. Shrink levers were attempted FIRST, per the doctrine
# above: 20d8d9b4 already trimmed the embedded style payload for this bead; re-running wasm-opt
# (-Oz --converge, and with --gufa) on the already-optimized module GROWS output (718159-719789
# gzip); the module carries no name/producers/DWARF sections to strip; fm-render-term is already
# outside the wasm surface. Headroom after that raise was ~820 bytes. The next structural lever was:
# -Zbuild-std=std,panic_abort with immediate-abort panic machinery.
#
# Applied on 2026-09-03 after the defensive LayoutLens validation and parser/a11y correctness
# fixes moved the package from 716954 to 720164 gzip bytes (+3210), 2340 bytes over this ratchet.
# Rebuilding the WASM-only standard library with the nightly immediate-abort panic strategy reduced
# the same source to 699884 bytes (-20280 versus the ordinary std build). Browser-visible errors
# already cross the wasm-bindgen Result boundary; unwinding is unavailable on this target, so the
# removed panic formatting/unwind machinery is not part of the package API.
# Headroom after applying the lever: 17940 bytes (~17.5 KiB), without raising the ceiling.
#
# ⚠️ RAISED IN THE COMMIT THAT NEEDED IT, which is what the raises above also did, and it is
# stated here rather than left to be inferred from a diff. The ceiling is a resource ratchet with a
# measured-justification procedure, not a correctness gate to be quietly relaxed — if a future
# change cannot say what it cost and why, it should shrink instead of raising.
#
# Raised 701K -> 706K on 2026-10-06 for two new diagram families, MEASURED per family from the
# committed pkg/ at each step (`gzip -c | wc -c`, the measurement below):
#   702544 gzip  before (1e5ed69)
#   709388 gzip  + ishikawa and treeView-beta families, terminal text-block fix  (+6844, PASSED)
#   722087 gzip  + venn-beta family and canvas `fill-opacity`                    (+12699, 4263 over)
# So the raise is attributable to venn-beta alone: a lexer/statement parser, the IR meta and its
# serialisation, and a geometry engine (lens-area inversion, greedy placement, stress refinement,
# largest-margin region search, text grids). Shrink levers were applied FIRST and are what brought
# it from 726452 to 722087 (-4365): dropping the generic `[String]::sort` and an index `sort_by`
# for hand-rolled scans, building styles through the shared CSS parser instead of a new
# BTreeMap-from-iterator instantiation, f32 geometry instead of f64 libm trig, and one shared
# warning formatter. Measured function-by-function against the pre-venn build with names kept, the
# remainder is the family's own inlined layout (~8.4K pre-opt) and parser (~6.6K pre-opt).
# Headroom after raise: 857 bytes.
#
# Raised 706K -> 712K on 2026-10-06 for four syntax gaps in existing families, measured the same
# way from the committed pkg/ (c9ad966, 722087 gzip):
#   728708 gzip  + `xychart-beta horizontal`, gitGraph `branch … order:`, quadrant point styling
#                  (`radius`/`color`/`stroke-*`, `classDef` + `:::class`), requirement `style`
#                  statements                                                    (+6621, 5764 over)
#   727729 gzip  after shrink levers                                             (+5642, 4785 over)
# The levers: a hand-rolled stable insertion sort for the branch-order remap instead of a `sort_by`
# instantiation (~3.3K pre-opt of drift/quicksort/smallsort monomorphs), and `strip_suffix("px")`
# instead of `trim_end_matches("px")`, which pulled in a reverse `StrSearcher` (~1.2K pre-opt).
# Function-by-function against c9ad966 with names kept, what remains is the features' own code:
# the parser (~4.9K pre-opt: quadrant classDef/`:::` resolution and node styling, the branch-order
# remap), the horizontal axis furniture in `render_xychart_svg` (~3.5K pre-opt; the vertical path
# is the hand-streamed hot path and was deliberately not refactored for bytes), the xychart layout
# branch and plot-bounds helpers (~1.0K), and quadrant point style parse/serialise/paint (~1.6K).
# Headroom after raise: 1359 bytes.
#
# Raised 712K -> 726K on 2026-10-06 for the `wardley-beta` family, measured the same way from the
# committed pkg/ (6b8e3ea, 728519 gzip):
#   742177 gzip  + wardley-beta: grammar, IR meta + serialisation, projection layout,
#                  linear guardrail pricing, renderer inline-style fix        (+13658, 13089 over)
#   742134 gzip  after merging the four `Name [v, e]` statement arms        (-43)
# Function-by-function against 6b8e3ea with names kept: `parse_wardley` with its inlined builder
# and link splitter ~15.4K pre-opt (the whole statement grammar — size, evolution stages and
# boundaries, anchors, components with labels / sourcing / inertia, pipelines, six link spellings
# with flows and annotations, evolve, notes, annotations, (de)accelerators — plus lowering to
# ~10 kinds of marks), the projection inlined into `compute_traced_layout_with_config_and_guardrails`
# ~4.4K, and serde for the five new IR structs ~2.5K. No shared machinery was added; the remainder
# is the family. Headroom after raise: 1290 bytes.
#
# Raised 726K -> 733K on 2026-10-06 for the `eventmodeling` family, the last mermaid 11.15.0 type
# this renderer lacked, measured the same way from the committed pkg/ (5ac1939, 742134 gzip):
#   749987 gzip  + eventmodeling: whitespace-insensitive lexer and statement grammar, lane keying,
#                  labels with markup, flow rules, IR meta + serialisation, swimlane layout (+7853)
#   748995 gzip  after replacing the lane `sort_unstable_by_key` with an insertion sort (-992;
#                  ~1.6K pre-opt of quicksort/smallsort/ipnsort instantiations)
# Function-by-function against 5ac1939 with names kept: the parser inlined into
# `parse_mermaid_with_detection_and_config` ~6.3K pre-opt plus the lexer's data reader 0.7K, the
# layout inlined into the guardrail dispatcher ~2.9K, serde for the new meta ~0.4K. The remainder
# is the family. Headroom after raise: 1597 bytes.
#
# Raised 733K -> 734K on 2026-10-07 for sequence diagrams, measured from the committed pkg/:
#   748995 gzip  (53f8063)
#   750542 gzip  + source-order timeline: notes, fragment headers and branches get their own
#                  rows, note-only regions, created participants at their message (dcb63ff, fit)
#   751261 gzip  + `actor` drawn as a stick figure in its own `render_node` arm   (+719, 669 over)
# No lever was found inside the figure itself — a circle, one path and the shared label writer —
# so the raise is that arm. Headroom after raise: 355 bytes.
#
# Raised 734K -> 737K on 2026-10-07 for class/ER relationship ends, measured against 700a609
# (751261 gzip, rebuilt by this script in the same session):
#   753918 gzip  + ends sharing one point on a node side are fanned apart, cardinality labels are
#                  stepped out of the node along the path, start diamonds face along the path
#   753572 gzip  after replacing the fan's stable `sort_by` with an insertion sort (-346; ~11.6K
#                  pre-opt of driftsort/quicksort/smallsort instantiations)
# Function-by-function against 700a609 with names kept: the fan inlined into
# `compute_traced_layout_with_config_and_guardrails` ~2.8K pre-opt, the direction-aware
# cardinality writer +0.3K net. Headroom after raise: 1116 bytes, of which the same commit's
# flowchart `~~~` invisible links then took 1033 (+461 pre-opt: the tilde run in the link grammar,
# the skip in the SVG edge writer and scene builder, and leaving them out of the `<desc>`):
#   754944 gzip  with the skip in `render_edge_into`, which changed how wasm-opt inlined it
#   754605 gzip  after moving the skip onto the arrow already read in `render_edge_body_into` and
#                folding the `<desc>` filter into its existing `filter_map`              (-339)
#
# Raised 737K -> 739K on 2026-10-07 for architecture/block/C4 rendering fixes, measured against
# 919766a (754605 gzip, the committed pkg/):
#   756219 gzip  + architecture edges routed between their declared sides, junctions as points,
#                  `disk`/`internet` icon glyphs, block arrows (`id<["…"]>(dir)`: parse, shared
#                  outline, SVG/canvas/layout-boundary arms), per-group block `columns`, C4 card
#                  text painted for its card                                              (+1614)
#   756133 gzip  after drawing each new glyph as ONE path, building the arrow outline in one
#                transform loop, and matching the direction without allocating            (-86)
#   756132 gzip  after building the arrow's boundary path in a plain loop                 (-1)
# Removing the router's `dedup_by` shrank raw wasm 505 B but GREW gzip 403 B, so it stayed.
# Function-by-function against 919766a under this script's own opt-level=z profile, names kept:
# the side router inlined into `compute_traced_layout_with_config_and_guardrails` ~1.4K plus its
# closures and dedup ~0.5K, the icon glyphs ~1.2K, the block-arrow token parser ~0.8K, the outline
# ~0.8K, the shape arms in node_path / render_node / canvas ~1.4K, NodeShape serde names 0.3K.
# Headroom after raise: 604 bytes.
#
# Raised 739K -> 750K on 2026-10-07 for compound (cluster-aware) layered layout, measured against
# d35716d (756665 gzip, the committed pkg/):
#   768769 gzip  + clusters laid out recursively and placed in the parent graph as single nodes
#                  (`fm-layout/src/compound.rs`), composite-state boxes no longer obstacles to their
#                  own contents, Brandes-Köpf coordinates read as centres            (+12104)
#   768973 gzip  after routing both placements through one `flat_placement` (+204: the phases
#                were already compiled once, inside the Sugiyama entry, so this bought nothing)
#   766923 gzip  after building sub-diagrams without sorts or sorted maps and copying only the
#                four meta fields layout reads instead of cloning the meta              (-2050)
# Function-by-function against d35716d under this script's opt-level=z profile, names kept: the
# layered phases moved out of `layout_diagram_sugiyama_traced_with_config` (27.1K) into
# `flat_placement` + `cycle_preparation` (21.6K) and its caller (+6.1K), net +0.6K; compound
# placement ~15K pre-opt (sub-diagram construction and drop glue, the per-cluster recursion,
# parent-graph assembly), the router's composite-container parking ~1.2K. Headroom: 1077 bytes.
#
# Raised 750K -> 751K on 2026-10-07 for flowchart edges written to a subgraph id (`one --> two`)
# ending on the subgraph's border, measured against 0675e62 (766923 gzip, the committed pkg/):
#   768542 gzip  + which edge ends named a subgraph (recorded per statement, resolved once
#                  lowering ends so forward references work), the two `IrEdgeExtras` fields, and
#                  the cut where the route crosses the named cluster's box             (+1619)
#   768500 gzip  after clipping both ends through one loop with index mapping instead of a
#                second copy (raw -1046) and resolving the recorded ends in place     (-42)
# Function-by-function against 0675e62 under this script's opt-level=z profile, names kept: the
# clip ~1.0K, the end bookkeeping inlined into `parse_flowchart_with_line_offset` / `push_edge` /
# `resolve_subgraph_endpoint` ~0.9K, extras serde/eq/clone ~0.3K. Headroom: 524 bytes.
#
# Raised 751K -> 753K on 2026-10-07 for three layout-correctness fixes, measured against b866942
# (768796 gzip, the committed pkg/):
#   770277 gzip  + a flowchart node kept in one subgraph (mermaid's first-closed rule; two
#                  subgraphs naming one node built two overlapping boxes), a few disconnected
#                  components sharing their ranks (they were laid end to end along the rank axis),
#                  and route legs checked against obstacles (an edge spanning ranks ran through the
#                  nodes between; it now turns early or late, or crosses on a line cleared of every
#                  obstacle rather than the first)                                       (+1481)
#   770260 gzip  after removing members by position instead of three `retain` instantiations and
#                iterating the held subgraphs as a slice                                  (-17)
# Function-by-function against b866942 under this script's opt-level=z profile, names kept: the
# two CGA nudges (2x1.2K) now inline once into `segment_blocked` (2.1K), the router +0.6K with
# `turning_route` inlined, `clear_line` 0.5K and its closures 0.4K: routing net +0.9K; the
# membership pass inlined into `parse_flowchart_with_line_offset` ~1.0K plus its iterator chain
# 0.3K; shared component ranks ~0.4K. Headroom: 812 bytes.
# Raised 753K -> 776K on 2026-10-18 for the fresh package and GH#14 browser label preservation.
# MEASURED with this script's gzip command; see evidence/issue14_browser_regression.md:
#   771021 gzip  last committed pkg/ (01666a65, source fingerprint verified)
#   790765 gzip  unchanged source at 4e6dea85, rebuilt with the same pinned toolchain (+19744)
#   790696 gzip  that baseline with --strip-producers in the existing optimizer pass (-69)
#   794451 gzip  GH#14 full text and node/label-plate clearance with the same flags (+3755)
#   794414 gzip  plus scoped geometricPrecision to retain glyph metrics through zoom (-37)
# The first delta is accumulated Canvas selection/session bindings since pkg/ was last built;
# the complete issue fix adds 3718 bytes over the stripped baseline. Shrink preceded this raise:
# every noncustom section stayed byte-identical; a separate strip-only pass grew gzip by 3012.
# Existing -Oz --converge, LTO, one codegen unit and immediate-abort std remain in force.
# This is the smallest whole-KiB ceiling that fits the measured artifact: headroom 210 bytes.
# Raised 776K -> 785K on 2026-10-19 after measuring current main and GH#14 font geometry:
#   794414 gzip  committed c2ba665b package from f85cf30d
#   802138 gzip  unchanged main 41afadc rebuilt with the same canonical flags (+7724)
#   803604 gzip  calibrated font overrides, font-aware tree/rank spacing, glyph/diamond
#                  fitting, clear label placement, export bounds and title-sized cluster
#                  headers/compound frames (+1466 over fresh main)
# The first delta belongs to eight already-landed layout/style/class/routing changes. Both
# baseline modules have zero custom sections and the same 89 imports / 50 exports; their code
# section grew 22017 raw bytes while data shrank 2306. No metadata remains to strip. Keep the
# existing -Oz --converge, LTO, one codegen unit and immediate-abort std; the additional optimizer
# replays rejected above are not a size reduction. This smallest whole-KiB ceiling leaves 236
# bytes. Browser/API correctness and artifact/source freshness gates remain unchanged.
# See evidence/issue14_font_regression.md for before/after rendering and size evidence.
# Raised 785K -> 787K on 2026-10-20 after measuring integrated current main and GH#14:
#   803958 gzip  unchanged main 29536a, compiled in a fresh isolated target
#   805290 gzip  integrated label/font geometry fixes (+1332 over fresh main)
# The fresh main baseline itself is 118 bytes above the previous 785K ceiling. The issue
# fixes add 2844 raw bytes: code-section bytes +2810, type-section bytes +24, and
# function-section bytes +10. Data-section size remains 158119 bytes; both modules have
# zero custom sections, 89 imports, and 50 exports, so no metadata remains to strip.
# Keep the canonical -Oz --converge, LTO, one codegen unit, and immediate-abort std flags.
# 787K is the smallest whole-KiB ceiling that fits this measured output, with 598 bytes
# of headroom. Browser/API correctness and source-freshness gates remain unchanged.
# See evidence/issue14_font_regression.md for the independent size and runtime evidence.
# Raised 787K -> 792K on 2026-10-21 for compact collision-safe mindmaps, branch/root
# styling, inline mindmap classes, and State/Class note clearance. A same-tools build
# of unchanged db9d0299 in an empty isolated target reproduced all five committed
# package artifacts exactly: 2010209 raw / 805290 gzip bytes. The feature build measured
# 810695 gzip; sharing the radial comparator reduced it to 810333 (-362 gzip / -3923 raw).
# A u8 channel formatter grew gzip by 56 bytes and was rejected. Net feature growth is
# 16083 raw / 5043 gzip: code +15420, data +601, types +30, function section +32.
# Both modules retain 89 imports, 50 exports, and zero custom sections. Keep canonical
# -Oz --converge, LTO, one codegen unit, and immediate-abort std. 792K is the smallest
# whole-KiB ceiling fitting this output, with 675 bytes headroom. Correctness and
# artifact/source freshness gates remain unchanged. See evidence/mindmap_browser_validation.json.
#
# Raised 792K -> 935K on 2026-10-24 while harmonizing local main with origin/main.
# Same tools, measured `gzip -c pkg/frankenmermaid_bg.wasm | wc -c`:
#   810310 gzip  origin/main blob (inside 811008)
#   717642 gzip  local main blob
#   957153 gzip / 2455470 raw  rebuilt from the merged Rust source
# The 146843 gzip bytes over origin are local behavior that stayed reachable from
# fm-wasm after the union (parse lens, selectedNodeId, layout/parser/canvas helpers
# origin does not implement) on top of origin's newer diagram families. Default
# features still exclude fnx-integration. No shrink that would drop that behavior
# was applied. 935K is the smallest whole-KiB ceiling that fits 957153, with 287
# bytes of headroom. Correctness and artifact/source freshness gates are unchanged.
# Raised 935K -> 1063K on 2026-10-30 for the source refresh and default-layout improvements.
# Independent starting-revision and feature builds used this script, nightly-2026-08-31,
# wasm-bindgen 0.2.129, and Binaryen 125. Measured with the same gzip command below:
#   957153 gzip / 2455470 raw  previously committed package (already behind source)
#  1070267 gzip / 2712383 raw  unchanged starting revision 6880dc8
#  1086740 gzip / 2763622 raw  Sankey/Gantt surfaces plus balanced flowchart labels, ade9ad2
#  1086919 gzip / 2763398 raw  combined nested surfaces and portable backgrounds, bac250c
#  1087579 gzip / 2764680 raw  combined connector and heading clearance, 20ae630
# The starting source already exceeded the old ceiling by 112827 bytes. The combined visual
# changes add 17312 gzip bytes (1.62%) over that independently rebuilt source, rather than the
# 130426-byte difference against the stale package. A unique-key unstable Sankey sort was tried
# on ade9ad2: raw size fell to 2762604, but gzip GREW to 1087401 (+661), so it was rejected.
# Keep canonical -Oz --converge, LTO, one codegen unit, and immediate-abort std. 1063K is the
# smallest whole-KiB ceiling fitting the measured result, leaving 933 bytes. Render equivalence,
# complete package provenance, and source-freshness assertions remain unchanged.
# Raised 1063K -> 1089K on 2026-11-06 for the v0.5.0 package rebuild: the post-10-30 render and
# layout work landed after the 2026-10-30 rebuild (8ab71e4b), so the committed package fell behind
# source. Independently rebuilt with this script, nightly-2026-08-31, wasm-bindgen 0.2.129 and
# Binaryen 125; measured with the same gzip command below:
#  1087579 gzip / 2764680 raw  rebuild of 8ab71e4b, byte-identical to the committed package
#  1114286 gzip / 2823712 raw  rebuild at 6f429199 (the 0.5.0 bump head)
# The 26707 gzip bytes (2.46%) are 18 render/layout/parser source commits since 8ab71e4b (svg scene
# links 0613680c, canvas affine bd8bce8e/a081941e, quadrant/packet ff110bb0, chart composition
# 3d338ff2, connector routing f9685d60/24785e43/3a1a9fc2/b34cdd69, and the rest), already carried by
# the re-blessed goldens. No third-party dependency moved. No shrink that would drop behavior was
# applied; wasm-opt still runs -Oz --converge with LTO, one codegen unit and immediate-abort std.
# 1089K is the smallest whole-KiB ceiling fitting 1114286, leaving 850 bytes. Render equivalence,
# package provenance, and source-freshness assertions are unchanged.
#  2026-11-06 ceiling raise 1089K -> 1094K (gzip -c | wc -c measurements):
#  1114263 gzip / 2823712 raw  committed pkg at 0c988006 (A, the 9e7c34dc build), 873 under 1089K.
#  1119462 gzip / 2832894 raw  fresh rebuild of PRISTINE 0c988006 (B), 4326 OVER 1089K. The 5199-byte
#    B-A growth is the render/layout work landed since the last pkg rebuild 9e7c34dc: owner features
#    02aecae1 (sequence numbering + interaction frames), c7c53f35 (nested regions + GPU layers),
#    d09665d4 (caption->connector routing), and the release's own fixes auto-committed ahead of this
#    batch -- 53f12ea3 (sequence background + lifecycle order), a195a6d0 (parser trailing colon).
#  1119802 gzip / 2832956 raw  the 0.5.0 release build (C), +340 over B: this batch's 9 code fixes,
#    most test-only. No third-party dependency moved; wasm-opt still runs -Oz --converge with LTO,
#    one codegen unit, immediate-abort std -- no behavior-dropping shrink was applied. Shrink-lever
#    DELTA (added lines in 9e7c34dc..0c988006 over the 6 wasm crates, grep-only): 0 sort_by/
#    sort_by_key/sort_unstable, 0 trim_end_matches, 0 from_iter, 0 BTreeMap/HashMap collect (the 3
#    new collect::<> sites collect into Vec/String, not maps) -- no in-delta lever applies.
#  1094K (1120256) is the smallest whole-KiB ceiling fitting 1119802, leaving 454 bytes. bd-p4k9c.
# Raised 1094K -> 1095K on 2026-11-07 for the 0.5.0 release fixes: the 1094K package was rebuilt
# before the release's layout and CLI fixes landed. Rebuilt with this script, nightly-2026-08-31,
# wasm-bindgen 0.2.129 and Binaryen 125; measured with the same gzip command below:
#  1119802 gzip / 2832956 raw  committed package, built from d501eac4 (source digest e89267e4)
#  1121070 gzip / 2838609 raw  rebuild at a4be6c87 (source digest f6fc13da)
# The 1268 gzip bytes (0.11%) come from the 8 source commits between those builds: a4be6c87 satisfy
# clippy on the step-5 layout, 8b45ec6d regenerate the capability matrix, b3c128ff cut edge-label
# refine placement cost, d02cdd10 class-card rows from effective metrics, 63d50c89 assert Tree
# level-edge rank gap, 5cb55776 nested_boundary_ports heading from caption rect, 008ded7d keep
# chained subgraph members centred, bd355776 re-pin cross-target digests.
# No shrink that would drop behavior was applied; wasm-opt still runs -Oz --converge with LTO, one
# codegen unit and immediate-abort std. 1095K is the smallest whole-KiB ceiling fitting 1121070,
# leaving 210 bytes. Render equivalence, package provenance, and source-freshness assertions are
# unchanged.
# Raised 1095K -> 1143K for v0.6.0 (measured: 1170278 gzip / 2969944 raw across the 46 commits
# since v0.5.0: full Kanban card measurement/rendering, f64 Sankey CSV/typography, sequence
# fragment captions & activations, Gantt calendars, Scene paint cascade, deck export, and
# refreshed dependencies). Smallest whole-KiB ceiling fitting 1170278 (154 bytes headroom).
# Raised 1143K -> 1177K for v0.6.1 (measured: 1204707 gzip / 3030203 raw, +34429 gzip / +60259 raw
# across the 16 commits since v0.6.0: unicode-width & unicode-segmentation UCD tables in fm-core,
# cross-backend node-icon vector geometry & slots, sequence central connections across SVG/Canvas/GPU,
# intraday Gantt parsing/formatting, accessibility prose isolation, authored DOT IDs, and semantic
# layout budget retention). wasm-opt still runs -Oz --strip-producers --converge with LTO, single
# codegen unit, opt-level=z, and immediate-abort std. Smallest whole-KiB ceiling fitting 1204707
# (541 bytes headroom).
# Raised 1177K -> 1232K for v0.7.0 (measured: 1259092 gzip / 3160295 raw, +54385 gzip / +130092 raw
# over v0.6.1, on tree e86ca75a plus the v0.7.0 version edits, source digest 1c952a2c before this
# edit; built with this script, nightly-2026-08-31, wasm-pack 0.14.0, wasm-bindgen 0.2.130 and
# Binaryen 125). Pipeline-only shrink ruled out (w2: every fitting build config costs render speed);
# growth since v0.6.1 is browser YAML front matter (d114d09c) plus features and the 2.2x render
# speed-up. wasm-opt still runs -Oz --strip-producers --converge with LTO, single codegen unit,
# opt-level=z, and immediate-abort std. Smallest 4 KiB-multiple ceiling fitting 1259092 (2476 bytes
# headroom).
# Refresh the checked-in browser engine after the 55 commits from 8008746f to c8326de.
# The canonical release build measured 1282458 gzip / 3216776 raw, versus 1259092 gzip /
# 3160295 raw in v0.7.0 (+23366 gzip, 1.86%). This includes DOT and per-call deck specs,
# scoped DOT styles/links/markers, nested block layout and crowded-edge caption changes.
# Both optimized modules contain only the 124-byte target_features custom section. Keep
# the existing LTO, size flags and Binaryen -Oz --converge settings. 1256 KiB is the
# smallest 4-KiB step that admits this build, leaving 3686 bytes of headroom.
MAX_GZIP_BYTES=$((1256 * 1024))

compute_source_sha256() {
  python3 - "$ROOT_DIR" <<'PY'
import hashlib
import sys
from pathlib import Path

root = Path(sys.argv[1])
fixed_inputs = [
    ".cargo/config.toml",
    "Cargo.lock",
    "Cargo.toml",
    "build-wasm.sh",
    "evidence/capability_matrix.json",
    "rust-toolchain.toml",
]
crate_inputs = [
    "fm-core",
    "fm-layout",
    "fm-parser",
    "fm-render-canvas",
    "fm-render-svg",
    "fm-wasm",
]

inputs = [root / relative for relative in fixed_inputs]
for crate in crate_inputs:
    crate_dir = root / "crates" / crate
    inputs.append(crate_dir / "Cargo.toml")
    inputs.extend(path for path in (crate_dir / "src").rglob("*") if path.is_file())

hasher = hashlib.sha256()
for path in sorted(inputs, key=lambda item: item.relative_to(root).as_posix()):
    relative = path.relative_to(root).as_posix()
    data = path.read_bytes()
    if relative == "crates/fm-wasm/src/lib.rs":
        marker = b"\n#[cfg(test)]\nmod tests {"
        if marker not in data:
            raise SystemExit("error: fm-wasm test-module marker not found")
        data = data.split(marker, 1)[0]
    hasher.update(relative.encode())
    hasher.update(b"\0")
    hasher.update(len(data).to_bytes(8, "little"))
    hasher.update(data)

print(hasher.hexdigest())
PY
}

SOURCE_SHA256_BEFORE="$(compute_source_sha256)"
echo "==> Source input SHA-256: $SOURCE_SHA256_BEFORE"

if ! command -v wasm-pack >/dev/null 2>&1; then
  echo "error: wasm-pack is required but was not found in PATH" >&2
  exit 1
fi

if ! command -v wasm-opt >/dev/null 2>&1; then
  echo "error: wasm-opt is required but was not found in PATH (install binaryen)" >&2
  exit 1
fi

echo "==> Ensuring wasm32 target and Rust sources are available"
rustup target add wasm32-unknown-unknown >/dev/null
rustup component add rust-src >/dev/null

echo "==> Building fm-wasm with wasm-pack"
mkdir -p "$OUT_DIR"
(
  cd "$CRATE_DIR"
  RUSTFLAGS="-C target-feature=${TARGET_FEATURES} ${RUST_SIZE_FLAGS}" \
    wasm-pack build \
      --release \
      --target web \
      --out-dir "$OUT_DIR" \
      --out-name "$OUT_NAME" \
      . \
      -- -Zbuild-std=std,panic_abort \
         --config 'profile.release.opt-level="z"'
)

if [[ ! -f "$WASM_PATH" ]]; then
  echo "error: expected output wasm not found at $WASM_PATH" >&2
  exit 1
fi

echo "==> Optimizing wasm with wasm-opt"
# Enable exactly the features the build targets (TARGET_FEATURES above), NOT --all-features:
# binaryen 125's --all-features lets optimization passes rewrite types with `exact` heap types
# (custom-descriptors proposal), producing a module Node and current browsers refuse to
# instantiate ("invalid heap type 'exact'"). The explicit list keeps the output inside the
# widely-shipped wasm feature set.
# Strip producer metadata inside this same pass. A paired build at 4e6dea85 removed 74 raw
# bytes / 69 gzip bytes with every noncustom section byte-identical. A separate strip-only
# round trip grew gzip by 3012 bytes, so do not add a second optimizer invocation.
wasm-opt -Oz \
  --enable-bulk-memory \
  --enable-mutable-globals \
  --enable-nontrapping-float-to-int \
  --enable-sign-ext \
  --enable-reference-types \
  --enable-multivalue \
  --strip-producers \
  --converge "$WASM_PATH" -o "$WASM_PATH"

SOURCE_SHA256_AFTER="$(compute_source_sha256)"
if [[ "$SOURCE_SHA256_AFTER" != "$SOURCE_SHA256_BEFORE" ]]; then
  echo "error: WASM source inputs changed during the build" >&2
  echo "before: $SOURCE_SHA256_BEFORE" >&2
  echo "after:  $SOURCE_SHA256_AFTER" >&2
  exit 1
fi

echo "==> Syncing npm package metadata"
cp "$ROOT_DIR/README.md" "$OUT_DIR/README.md"
cp "$ROOT_DIR/LICENSE" "$OUT_DIR/LICENSE"
PACKAGE_JSON="$OUT_DIR/package.json" \
PACKAGE_NAME="$PACKAGE_NAME" \
PACKAGE_DESCRIPTION="$PACKAGE_DESCRIPTION" \
PACKAGE_REPOSITORY_URL="$PACKAGE_REPOSITORY_URL" \
PACKAGE_HOMEPAGE="$PACKAGE_HOMEPAGE" \
PACKAGE_BUGS_URL="$PACKAGE_BUGS_URL" \
PACKAGE_JS="$OUT_DIR/${OUT_NAME}.js" \
PACKAGE_DTS="$OUT_DIR/${OUT_NAME}.d.ts" \
CAPABILITY_MATRIX_JSON="$CAPABILITY_MATRIX_JSON" \
SOURCE_SHA256="$SOURCE_SHA256_AFTER" \
python3 - <<'PY'
import json
import os
from pathlib import Path

package_json = Path(os.environ["PACKAGE_JSON"])
payload = json.loads(package_json.read_text())
payload["name"] = os.environ["PACKAGE_NAME"]
payload["license"] = "SEE LICENSE IN LICENSE"
payload["description"] = os.environ["PACKAGE_DESCRIPTION"]
payload["repository"] = {
    "type": "git",
    "url": os.environ["PACKAGE_REPOSITORY_URL"],
}
payload["homepage"] = os.environ["PACKAGE_HOMEPAGE"]
payload["bugs"] = {"url": os.environ["PACKAGE_BUGS_URL"]}
payload["keywords"] = ["mermaid", "diagram", "wasm", "svg", "canvas"]
payload["frankenmermaidSourceSha256"] = os.environ["SOURCE_SHA256"]
payload["files"] = [
    "LICENSE",
    "README.md",
    "frankenmermaid_bg.wasm",
    "frankenmermaid.js",
    "frankenmermaid.d.ts",
    "frankenmermaid_bg.wasm.d.ts",
]
package_json.write_text(json.dumps(payload, indent=2) + "\n")

package_js = Path(os.environ["PACKAGE_JS"])
package_dts = Path(os.environ["PACKAGE_DTS"])
capability_matrix = json.loads(Path(os.environ["CAPABILITY_MATRIX_JSON"]).read_text())
capability_matrix_json = json.dumps(capability_matrix, separators=(",", ":"))
source_spans_helper = """
const CAPABILITY_MATRIX = __CAPABILITY_MATRIX__;

function hasKnownSpan(span) {
  if (!span || !span.start || !span.end) {
    return false;
  }

  return Boolean(
    span.start.line || span.start.column || span.start.byte ||
    span.end.line || span.end.column || span.end.byte
  );
}

function sanitizeFragment(raw) {
  let out = "";
  let lastWasDash = false;

  for (const ch of String(raw ?? "")) {
    if ((ch >= "0" && ch <= "9") || (ch >= "A" && ch <= "Z") || (ch >= "a" && ch <= "z")) {
      out += ch.toLowerCase();
      lastWasDash = false;
    } else if (!lastWasDash && out.length > 0) {
      out += "-";
      lastWasDash = true;
    }
  }

  return out.replace(/^-+|-+$/g, "");
}

function nodeElementId(nodeId, index) {
  const fragment = sanitizeFragment(nodeId);
  return fragment ? `fm-node-${fragment}-${index}` : `fm-node-${index}`;
}

function stringifySourceId(value) {
  if (value == null) {
    return undefined;
  }
  if (typeof value === "number" || typeof value === "string") {
    return String(value);
  }
  if (Array.isArray(value) && value.length > 0) {
    return String(value[0]);
  }
  if (typeof value === "object" && 0 in value) {
    return String(value[0]);
  }
  return String(value);
}

export function sourceSpans(input) {
  const parsed = parse(input);
  const ir = parsed && parsed.ir ? parsed.ir : {};
  const records = [];
  const nodes = Array.isArray(ir.nodes) ? ir.nodes : [];
  const edges = Array.isArray(ir.edges) ? ir.edges : [];
  const clusters = Array.isArray(ir.clusters) ? ir.clusters : [];

  nodes.forEach((node, index) => {
    const span = node?.span_primary ?? node?.spanPrimary;
    if (!hasKnownSpan(span)) {
      return;
    }
    const sourceId = typeof node?.id === "string" && node.id.length > 0 ? node.id : undefined;
    records.push({
      kind: "node",
      index,
      id: sourceId,
      elementId: nodeElementId(sourceId ?? "", index),
      span,
    });
  });

  edges.forEach((edge, index) => {
    if (!hasKnownSpan(edge?.span)) {
      return;
    }
    records.push({
      kind: "edge",
      index,
      elementId: `fm-edge-${index}`,
      span: edge.span,
    });
  });

  clusters.forEach((cluster, index) => {
    if (!hasKnownSpan(cluster?.span)) {
      return;
    }
    records.push({
      kind: "cluster",
      index,
      id: stringifySourceId(cluster?.id),
      elementId: `fm-cluster-${index}`,
      span: cluster.span,
    });
  });

  return records;
}

export function capabilityMatrix() {
  return CAPABILITY_MATRIX;
}
""".replace("__CAPABILITY_MATRIX__", capability_matrix_json)
package_js.write_text(
    package_js.read_text() + "\n\n" + source_spans_helper + "\n"
)
package_dts.write_text(
    package_dts.read_text()
    + "\n"
    + "export function sourceSpans(input: string): any[];\n"
    + "/**\n"
    + " * @returns {any}\n"
    + " */\n"
    + "export function capabilityMatrix(): any;\n"
)
PY

RAW_BYTES="$(wc -c < "$WASM_PATH")"
GZIP_BYTES="$(gzip -c "$WASM_PATH" | wc -c)"

echo "==> Output artifacts"
ls -lh "$OUT_DIR"
echo "Raw wasm size: ${RAW_BYTES} bytes"
echo "Gzipped wasm size: ${GZIP_BYTES} bytes"

if (( GZIP_BYTES > MAX_GZIP_BYTES )); then
  echo "error: gzipped wasm (${GZIP_BYTES} bytes) exceeds budget (${MAX_GZIP_BYTES} bytes)" >&2
  exit 1
fi

echo "==> WASM build completed successfully within size budget"
