#!/usr/bin/env python3
"""Headless behavioral suite for crates/fm-cli/src/deck_runtime.js (bd-lnca7).

Drives crates/fm-cli/tests/fixtures/deck_runtime_fixture.html in headless Chromium and
asserts the full runtime contract: mount + SVG pinning, camera transform, dim/half/hidden
focus classes, staggered step reveals, slide navigation, overview tour rect (presence +
animation), click-a-dimmed-node travel, stage-scoped keyboard, tooltip toggle, freecam +
Escape, leak-free destroy(), and MORPH MODE (bd-tm1q7): the morphing class, live edge
routes, push-out exile of off-slide nodes, float-only members, original engine paths, and
drag spring-back, self-loop edges gluing to their node, and variant followers. Also drives the
standalone talk.html golden in fullscreen, through Chromium PDF printing, and on a phone layout.
Exit 0 = all pass.

OPT-IN tooling, not a default gate: requires a Python with playwright + a downloaded
chromium (any venv works: /path/to/venv/bin/python scripts/deck_runtime_e2e.py). The
default quality gates stay browser-free by design; scripts/verify_deck_runtime.mjs carries
the dependency-free guards.
"""
try:
    from playwright.sync_api import sync_playwright  # noqa: F401
except ImportError:
    import sys
    print("SKIP: playwright not available in this Python; see module docstring")
    sys.exit(0)

import base64
import os
import threading, functools, sys
import json
from tempfile import TemporaryDirectory
import shutil
import subprocess
from http.server import ThreadingHTTPServer, SimpleHTTPRequestHandler
from pathlib import Path
from playwright.sync_api import sync_playwright

ROOT = str(Path(__file__).resolve().parents[1])
Handler = functools.partial(SimpleHTTPRequestHandler, directory=ROOT)
server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
port = server.server_address[1]
threading.Thread(target=server.serve_forever, daemon=True).start()

checks = []
def check(name, ok, detail=""):
    checks.append((name, ok, detail))
    print(("PASS " if ok else "FAIL ") + name + ((" — " + str(detail)) if detail and not ok else ""))

with sync_playwright() as p:
    browser = p.chromium.launch(executable_path=os.environ.get("CHROMIUM_PATH"))
    page = browser.new_page(viewport={"width": 1200, "height": 800})
    errors = []
    page.on("pageerror", lambda e: errors.append(str(e)))
    page.goto(f"http://127.0.0.1:{port}/crates/fm-cli/tests/fixtures/deck_runtime_fixture.html")
    page.wait_for_timeout(400)

    check("no page errors on mount", not errors, errors)
    check("viewport mounted", page.locator(".fm-deck-viewport").count() == 1)
    svg_w = page.eval_on_selector(".fm-deck-viewport svg", "el => el.style.width")
    check("svg pinned to viewBox px", svg_w == "900px", svg_w)
    tf = page.eval_on_selector(".fm-deck-viewport", "el => el.style.transform")
    check("camera transform applied", "translate3d" in tf and "scale" in tf, tf)

    dim_d = page.eval_on_selector("#fm-node-d-3", "el => el.classList.contains('fm-deck-dim')")
    hid_b = page.eval_on_selector("#fm-node-b-1", "el => el.classList.contains('fm-deck-hidden')")
    check("scene 0: off-slide d dimmed", dim_d)
    check("scene 0: step-1 b hidden", hid_b)
    check("unrevealed edge decorations follow their edge",
          page.locator('[data-fm-deck-owner="fm-edge-0"].fm-deck-hidden').count() == 2)
    check("counter shows steps", page.inner_text("#deck-num").strip() == "01 / 03 · 0/1", page.inner_text("#deck-num"))

    # Morph mode (manifest 1.1.0): the graph itself rearranges — graphcon parity (bd-tm1q7)
    page.wait_for_timeout(900)  # let the 6%/frame push easing act
    check("morphing class armed", page.eval_on_selector(
        ".fm-deck-viewport", "el => el.classList.contains('fm-deck-morphing')"))
    check("all 5 engine edge roots remain addressable", page.locator('[id^="fm-edge-"]').count() == 5)

    def push_mag(tf):
        try:
            parts = tf.replace("translate(", "").replace(")", "").split()
            return abs(float(parts[0])) + abs(float(parts[1]))
        except Exception:
            return -1.0
    d_tf = page.eval_on_selector("#fm-node-d-3", "el => el.getAttribute('transform') || ''")
    # With visible-member camera fit, the intro window is tight around node a and d is
    # ALREADY outside it — the push-out ray short-circuits (graphcon's m >= 1 branch) and
    # d stays home, floating only. The positive push assertion lives on slide 2 below.
    check("outside-the-window d floats in place", 0 <= push_mag(d_tf) < 30, d_tf)
    a_tf = page.eval_on_selector("#fm-node-a-0", "el => el.getAttribute('transform') || ''")
    check("member a stays near home (float only)", 0 <= push_mag(a_tf) < 30, a_tf)
    check("sibling multiplicities ride opposite endpoints of a moving edge",
          page.evaluate("""() => ['start','end'].every((side,i) => {
            const t = s => document.querySelector(s).getAttribute('transform');
            return t('[data-fm-deck-anchor="'+side+'"]') === t(['#fm-node-a-0','#fm-node-b-1'][i]);
          })"""))
    route = page.eval_on_selector("#fm-edge-3", "el => ({d:el.getAttribute('d'), transform:el.getAttribute('transform')})")
    check("routed edge keeps every original bend while animating",
          route["d"] == "M 740 300 L 740 380 L 180 380 L 160 140" and
          route["transform"].startswith("matrix("), route)
    check("engine paths stay visible without replacement duplicates",
          page.locator(".fm-deck-parked, .fm-deck-live").count() == 0)
    # Self-loop (fm-edge-4 on node c): no degenerate live segment; the engine loop path
    # stays visible and the whole edge group rides the node's displacement instead.
    loop_parked = page.eval_on_selector(
        "#fm-edge-4 path", "el => el.classList.contains('fm-deck-parked')")
    check("self-loop engine path NOT parked", not loop_parked)
    # Read companions in ONE evaluate so the sampled transforms come from the same frame
    # (separate round-trips race the animation loop).
    companions = page.evaluate(
        "() => { const g = s => document.querySelector(s);"
        " return { c: g('#fm-node-c-2').getAttribute('transform') || '',"
        "   loop: g('#fm-edge-4').getAttribute('transform') || '',"
        "   mirror: g('#fm-node-c-2-mirror-header').getAttribute('transform') || '',"
        "   mirrorDim: g('#fm-node-c-2-mirror-header').classList.contains('fm-deck-dim') }; }")
    check("self-loop group rides its node (both displaced together)",
          push_mag(companions["c"]) > 30 and companions["loop"] == companions["c"],
          companions)
    # Variant follower (fm-node-c-2-mirror-header, a sequence-style bottom mirror): not a
    # manifest member, but it must mirror c's focus classes and ride c's exact transform.
    check("variant follower mirrors dim + exact transform of its base",
          companions["mirrorDim"] and companions["mirror"] == companions["c"],
          companions)
    # Read endpoint geometry and participant movement in one frame. The old live-line
    # approximation could pass presence tests while discarding every authored route.
    anchors = page.evaluate("""() => {
      const svg = document.querySelector('.fm-deck-viewport svg');
      const root = svg.getCTM().inverse();
      const world = el => root.multiply(el.getCTM());
      const point = (el, p) => new DOMPoint(p[0], p[1]).matrixTransform(world(el));
      const edge = document.querySelector('#fm-edge-3');
      const a = point(document.querySelector('#fm-node-a-0'), [110,116]);
      const d = point(document.querySelector('#fm-node-d-3'), [750,280]);
      const start = point(edge,[740,300]), end = point(edge,[160,140]);
      return {start:[start.x,start.y], end:[end.x,end.y],
        expectedStart:[740+d.x-750,300+d.y-280], expectedEnd:[160+a.x-110,140+a.y-116]};
    }""")
    check("routed endpoints follow their own nodes exactly",
          all(abs(actual - expected) < 0.001 for key in ("Start", "End")
              for actual, expected in zip(anchors[key.lower()], anchors["expected" + key])), anchors)
    # Drag member a and release: it follows the pointer, then springs back home.
    box = page.eval_on_selector("#fm-node-a-0", "el => { const r = el.getBoundingClientRect(); return {x: r.x + r.width / 2, y: r.y + r.height / 2}; }")
    page.mouse.move(box["x"], box["y"]); page.mouse.down()
    page.mouse.move(box["x"] + 120, box["y"] + 60, steps=5); page.wait_for_timeout(120)
    dragged = push_mag(page.eval_on_selector("#fm-node-a-0", "el => el.getAttribute('transform') || ''"))
    page.mouse.up(); page.wait_for_timeout(900)
    settled = push_mag(page.eval_on_selector("#fm-node-a-0", "el => el.getAttribute('transform') || ''"))
    check("drag moves member node", dragged > 60, dragged)
    check("release springs it back home", 0 <= settled < 30, settled)

    page.click("#next"); page.wait_for_timeout(600)
    hid_b = page.eval_on_selector("#fm-node-b-1", "el => el.classList.contains('fm-deck-hidden')")
    check("advance reveals b (staggered)", not hid_b)
    check("stagger reveals the edge and its multiplicities together",
          page.locator('[data-fm-deck-owner="fm-edge-0"].fm-deck-hidden').count() == 0)
    check("counter step advanced", "1/1" in page.inner_text("#deck-num"))

    page.click("#next"); page.wait_for_timeout(1000)
    check("second advance changes slide", page.inner_text("#deck-title").strip() == "The core cluster")
    # On slide 2 (b, c, d home team), off-slide a sits INSIDE the fitted window's reach
    # and must be ray-pushed out past it (full-ease exile ~100 units for this geometry).
    a_push = push_mag(page.eval_on_selector("#fm-node-a-0", "el => el.getAttribute('transform') || ''"))
    check("off-slide a pushed out of slide 2's window", a_push > 50, a_push)
    half_e0 = page.eval_on_selector("#fm-edge-0", "el => el.classList.contains('fm-deck-half')")
    dim_a = page.eval_on_selector("#fm-node-a-0", "el => el.classList.contains('fm-deck-dim')")
    half_cl = page.eval_on_selector("#fm-cluster-0", "el => el.classList.contains('fm-deck-half')")
    check("touching edge half-dimmed", half_e0)
    check("off-slide a dimmed", dim_a)
    check("cameraContained cluster NOT half", not half_cl)

    page.click("#ov"); page.wait_for_timeout(1900)
    check("overview title", page.inner_text("#deck-title").strip() == "One graph")
    tour = page.locator(".fm-deck-tour")
    check("tour rect present", tour.count() == 1)
    w = page.eval_on_selector(".fm-deck-tour", "el => parseFloat(el.getAttribute('width') || '0')")
    check("tour rect animating over windows", w > 100, w)

    # Travel: back to slide 0, click the DIMMED d node -> should go to 'core'
    page.click("#deck-dots i >> nth=0"); page.wait_for_timeout(400)
    page.eval_on_selector("#fm-node-d-3", "el => el.dispatchEvent(new PointerEvent('pointerdown', {bubbles: true, pointerId: 7}))")
    page.eval_on_selector("#deck-stage", "el => el.dispatchEvent(new PointerEvent('pointerup', {bubbles: true, pointerId: 7, clientX: 0, clientY: 0}))")
    page.wait_for_timeout(300)
    # travel is wired through stage pointer handlers; simulate a plain click path instead
    title = page.inner_text("#deck-title").strip()
    if title != "The core cluster":
        page.locator("#fm-node-d-3").click(force=True)
        page.wait_for_timeout(400)
        title = page.inner_text("#deck-title").strip()
    check("click dimmed node travels to its slide", title == "The core cluster", title)

    # Keyboard on the stage
    page.click("#deck-dots i >> nth=0"); page.wait_for_timeout(300)
    page.focus("#deck-stage"); page.keyboard.press("ArrowRight"); page.wait_for_timeout(500)
    check("ArrowRight advances step", "1/1" in page.inner_text("#deck-num"), page.inner_text("#deck-num"))
    page.keyboard.press("ArrowLeft"); page.wait_for_timeout(300)
    check("ArrowLeft un-reveals", "0/1" in page.inner_text("#deck-num"), page.inner_text("#deck-num"))

    # Tooltip on active node a
    page.locator("#fm-node-a-0").click(force=True); page.wait_for_timeout(300)
    tip_shown = page.eval_on_selector(".fm-deck-tip", "el => el.classList.contains('fm-deck-tip-show')")
    tip_text = page.inner_text(".fm-deck-tip")
    check("tooltip toggles on active node", tip_shown and tip_text == "the entry point", tip_text)

    # Freecam wheel + Escape
    page.hover("#deck-stage"); page.mouse.wheel(0, -400); page.wait_for_timeout(200)
    page.keyboard.press("Escape"); page.wait_for_timeout(600)
    check("no page errors after freecam/escape", not errors, errors)

    # destroy() teardown
    page.click("#kill"); page.wait_for_timeout(200)
    check("destroy removes viewport", page.locator(".fm-deck-viewport").count() == 0)
    check("destroy removes tooltip el", page.locator(".fm-deck-tip").count() == 0)
    check("destroy clears nav dots (no zombie handlers)", page.locator("#deck-dots i").count() == 0)
    check("no page errors at teardown", not errors, errors)

    # Exported talks must keep their narration and native controls in the fullscreen
    # subtree. Drive actual pointer/key defaults: synthetic click() would miss the stage's
    # pointer capture stealing button clicks, or Space activating Next instead of Previous.
    talk_url = f"http://127.0.0.1:{port}/crates/fm-cli/tests/golden/deck/flowchart_subgraphs.talk.html"
    page.goto(talk_url)
    page.emulate_media(reduced_motion="reduce")
    page.focus("#deck-stage")
    page.keyboard.press("f")
    page.wait_for_function("document.fullscreenElement && document.fullscreenElement.id === 'deck-stage'")
    chrome_visible = page.evaluate("""() => {
      const stage = document.fullscreenElement;
      return ['#deck-num', '#deck-title', '#deck-caption', '#deck-controls', '#deck-dots']
        .every(selector => {
          const el = document.querySelector(selector), r = el.getBoundingClientRect();
          return stage.contains(el) && r.width > 0 && r.height > 0 &&
            r.left >= 0 && r.top >= 0 && r.right <= innerWidth && r.bottom <= innerHeight;
        });
    }""")
    check("talk fullscreen: narration and navigation stay visible", chrome_visible)
    check("talk fullscreen: title and caption retained",
          page.inner_text("#deck-title") == "Entry" and
          page.inner_text("#deck-caption") == "where it starts")
    check("talk fullscreen: theme background retained", page.evaluate("""() =>
      getComputedStyle(document.querySelector('#deck-stage')).backgroundColor ===
      getComputedStyle(document.body).backgroundColor"""))

    page.locator("#deck-next").click()
    check("talk fullscreen: pointer Next changes slide",
          page.inner_text("#deck-num") == "02 / 04 · 0/2", page.inner_text("#deck-num"))
    page.locator("#deck-next").click()
    check("talk fullscreen: pointer Next reveals once",
          page.inner_text("#deck-num") == "02 / 04 · 1/2", page.inner_text("#deck-num"))
    page.locator("#deck-prev").press("Space")
    check("talk fullscreen: Space activates Previous, not stage Next",
          page.inner_text("#deck-num") == "02 / 04 · 0/2", page.inner_text("#deck-num"))
    page.locator("#deck-next").press("Enter")
    check("talk fullscreen: Enter activates Next exactly once",
          page.inner_text("#deck-num") == "02 / 04 · 1/2", page.inner_text("#deck-num"))
    page.locator("#deck-dots i").nth(2).press("Enter")
    check("talk fullscreen: Enter activates selected navigation dot",
          page.inner_text("#deck-num") == "03 / 04", page.inner_text("#deck-num"))
    page.locator("#deck-dots i").nth(0).press("Space")
    check("talk fullscreen: Space activates selected navigation dot",
          page.inner_text("#deck-num") == "01 / 04", page.inner_text("#deck-num"))
    page.locator("#deck-dots i").nth(1).click()
    page.keyboard.press("ArrowRight")
    check("talk fullscreen: stage shortcuts survive control focus",
          page.inner_text("#deck-num") == "02 / 04 · 1/2", page.inner_text("#deck-num"))
    page.evaluate("document.exitFullscreen()")
    page.wait_for_function("!document.fullscreenElement")
    page.locator("#deck-prev").click()
    check("talk fullscreen: exit preserves working controls and reveal state",
          page.inner_text("#deck-num") == "02 / 04 · 0/2", page.inner_text("#deck-num"))
    check("talk fullscreen: no page errors", not errors, errors)

    # Print while the second slide still has both reveals hidden. Capture the real print
    # DOM before afterprint discards it, then check the resulting PDF when Poppler is present.
    page.evaluate("""() => {
      window.addEventListener("beforeprint", () => {
        const slides = Array.from(document.querySelectorAll("#deck-print-pages section"));
        window.printSnapshot = slides.map(slide => {
          const svg = slide.querySelector(".deck-print-graph").shadowRoot.querySelector("svg");
          const viewBox = svg.viewBox.baseVal;
          const opacity = id => Number(getComputedStyle(svg.querySelector("#" + id)).opacity);
          return {
            title: slide.querySelector("h2").textContent,
            caption: slide.querySelector("p")?.textContent || "",
            viewBox: [viewBox.x, viewBox.y, viewBox.width, viewBox.height],
            revealed: opacity("fm-node-core3-4"),
            edge: opacity("fm-edge-3"),
            cluster: opacity("fm-cluster-0"),
            clusterTitle: Number(getComputedStyle(svg.querySelector('[data-fm-deck-owner="fm-cluster-0"]')).opacity),
          };
        });
      }, {once: true});
    }""")
    pdf = page.pdf(prefer_css_page_size=True, print_background=True)
    snapshot = page.evaluate("window.printSnapshot")
    manifest = page.eval_on_selector("#deck-manifest", "el => JSON.parse(el.textContent)")
    expected_titles = [slide["title"] for slide in manifest["slides"]]
    check("talk print: one page per authored slide, in order",
          [slide["title"] for slide in snapshot] == expected_titles, snapshot)
    check("talk print: captions retained and final reveal state shown",
          snapshot[0]["caption"] == "where it starts" and
          snapshot[1]["revealed"] == snapshot[1]["edge"] == 1 and
          snapshot[0]["revealed"] == snapshot[2]["edge"] == manifest["options"]["dimOpacity"])
    check("talk print: cluster titles share their frame's focus on every slide",
          all(slide['clusterTitle'] == slide['cluster'] for slide in snapshot))
    for actual, slide in zip(snapshot, manifest["slides"]):
        bounds, margin = slide["bounds"], slide["fitMargin"]
        expected = [bounds["x"] - margin, bounds["y"] - margin,
                    bounds["width"] + 2 * margin, bounds["height"] + 2 * margin]
        check("talk print: camera frame for " + slide["title"],
              all(abs(a - b) < 0.001 for a, b in zip(actual["viewBox"], expected)))
    check("talk print: Chromium emitted a PDF", pdf.startswith(b"%PDF-"))
    if shutil.which("pdftotext"):
        pdf_text = subprocess.run(["pdftotext", "-", "-"], input=pdf, capture_output=True,
                                  check=True).stdout.decode("utf-8")
        pages = pdf_text.rstrip("\f").split("\f")
        check("talk print: PDF page count and titles match the authored slides",
              len(pages) == len(expected_titles) and
              all(title in content.splitlines() for title, content in zip(expected_titles, pages)),
              pages)
    check("talk print: copy cleanup preserves the live slide and reveal position",
          page.locator("#deck-print-pages section").count() == 0 and
          page.inner_text("#deck-num") == "02 / 04 · 0/2")
    page.close()

    # Exercise two real windows from an offline HTML export. The unchanged golden is
    # also a legacy manifest fixture, so add a cue only to this temporary test file.
    with TemporaryDirectory() as directory:
        golden = Path(ROOT, "crates/fm-cli/tests/golden/deck/flowchart_subgraphs.talk.html").read_text()
        marker = '<script type="application/json" id="deck-manifest">'
        before, rest = golden.split(marker, 1)
        raw, after = rest.split("</script>", 1)
        with_notes = json.loads(raw)
        cue = "Pause for questions.\nAsk about the <edge> 雪."
        with_notes["slides"][1]["notes"] = cue
        encoded = json.dumps(with_notes, ensure_ascii=False).replace("<", "\\u003c")
        talk = Path(directory, "notes.html")
        talk.write_text(before + marker + encoded + "</script>" + after, encoding="utf-8")
        presenter_context = browser.new_context(reduced_motion="reduce")
        audience = presenter_context.new_page()
        audience.goto(talk.as_uri() + "#core")
        def download_slide():
            with audience.expect_download() as download:
                audience.locator("#deck-save-png").click()
            artifact = download.value
            return artifact.suggested_filename, Path(artifact.path()).read_bytes()

        filename, png = download_slide()
        painted = audience.evaluate("""async encoded => {
          const image = await createImageBitmap(await (await fetch('data:image/png;base64,' + encoded)).blob());
          const canvas = document.createElement('canvas');
          canvas.width = image.width;
          canvas.height = image.height;
          const ctx = canvas.getContext('2d');
          ctx.drawImage(image, 0, 0);
          const data = ctx.getImageData(0, 0, canvas.width, canvas.height).data;
          const ink = (y1, y2) => {
            let count = 0;
            for (let i = y1 * canvas.width * 4; i < y2 * canvas.width * 4; i += 4) {
              if (Math.abs(data[i] - data[0]) > 25 || Math.abs(data[i+1] - data[1]) > 25 ||
                  Math.abs(data[i+2] - data[2]) > 25) count++;
            }
            return count;
          };
          return [image.width, image.height, ink(48, 860), ink(900, 1050)];
        }""", base64.b64encode(png).decode())
        check("PNG: offline export has slide dimensions, painted graph and narration",
              filename == "02-core.png" and painted[:2] == [1920, 1080] and
              painted[2] > 1000 and painted[3] > 100, (filename, painted))
        check("PNG: saving leaves the audience at its current reveal",
              audience.inner_text("#deck-num") == "02 / 04 · 0/2")
        audience.locator("#deck-next").click()
        check("PNG: different reveal steps of the same slide export the same full scene",
              download_slide() == (filename, png))
        audience.locator("#deck-overview-btn").click()
        overview_name, overview_png = download_slide()
        check("PNG: overview can be downloaded and differs from the individual slide",
              overview_name == "04-overview.png" and overview_png != png)
        audience.locator("#deck-dots i").nth(1).click()
        with audience.expect_popup() as opened:
            audience.locator("#deck-presenter").click()
        speaker = opened.value
        speaker.wait_for_selector("#notes")
        check("presenter: opens at the linked slide with literal multiline notes and next title",
              speaker.locator("#notes").text_content() == cue and
              speaker.locator("h1").inner_text() == "The core" and
              speaker.get_by_text(with_notes["slides"][2]["title"], exact=True).count() == 1)
        check("presenter: notes stay off the audience display",
              cue.splitlines()[0] not in audience.locator("body").inner_text())
        speaker.get_by_role("button", name="Next", exact=True).click()
        speaker.wait_for_function("document.querySelector('small').textContent.includes('1/2')")
        check("presenter: Next advances one reveal on the audience display",
              audience.inner_text("#deck-num") == "02 / 04 · 1/2")
        audience.locator("#deck-next").click()
        speaker.wait_for_function("document.querySelector('small').textContent.includes('2/2')")
        speaker.keyboard.press("ArrowRight")
        speaker.wait_for_function("document.querySelector('#notes').textContent === 'No speaker notes.'")
        check("presenter: a slide without notes clears the previous cue",
              audience.inner_text("#deck-num") == "03 / 04" and
              speaker.locator("h1").inner_text() == with_notes["slides"][2]["title"])
        audience.locator("#deck-overview-btn").click()
        speaker.wait_for_function("document.querySelector('h1').textContent === 'Overview'")
        speaker.keyboard.press("ArrowRight")
        speaker.wait_for_function("document.querySelector('h1').textContent === 'Entry'")
        audience.locator("#deck-presenter").click()
        check("presenter: reopening focuses the existing speaker window", len(audience.context.pages) == 2)
        speaker.close()
        with audience.expect_popup() as reopened:
            audience.locator("#deck-presenter").click()
        replacement = reopened.value
        replacement.wait_for_selector("#notes")
        with replacement.expect_event("close"):
            audience.goto("about:blank")
        check("presenter: leaving the talk closes its speaker window", replacement.is_closed())
        presenter_context.close()

    page = browser.new_page(viewport={"width": 390, "height": 844},
                            is_mobile=True, has_touch=True, reduced_motion="reduce")
    page.goto(talk_url)
    check("talk phone: narration does not overlap navigation", page.evaluate("""() => {
      const card = document.querySelector('#deck-card').getBoundingClientRect();
      const controls = document.querySelector('#deck-controls').getBoundingClientRect();
      return card.width > 0 && card.left >= 0 && card.right <= innerWidth &&
        card.top >= 0 && card.bottom < controls.top;
    }"""))
    page.locator("#deck-next").tap()
    check("talk phone: touch Next remains interactive",
          page.inner_text("#deck-num") == "02 / 04 · 0/2", page.inner_text("#deck-num"))
    page.close()

    browser.close()
server.shutdown()
failed = [c for c in checks if not c[1]]
print(f"\n{len(checks) - len(failed)}/{len(checks)} checks passed")
sys.exit(1 if failed else 0)
