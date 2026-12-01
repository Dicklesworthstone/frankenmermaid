// Graph-deck authoring surface (bd-z7g6k). Rust resolves slides and geometry; the canonical
// CLI runtime presents them. Draft composition publishes ordinary source, not shadow state.
import { createSourceEditorBackend } from "./fm-source-editor.js";

export function deckJson(value) {
  return JSON.stringify(value, (_key, item) => {
    if (typeof item === "number" && !Number.isFinite(item)) throw new Error("Deck contains non-finite geometry.");
    if (item instanceof Map) {
      if ([...item.keys()].some((key) => typeof key !== "string")) throw new Error("Deck map keys must be strings.");
      return Object.fromEntries(item);
    }
    return item;
  });
}

function scriptJson(value) {
  // A JSON string is NOT safe inside an HTML script until raw-text closing tags are escaped.
  return deckJson(value).replace(/[<>&\u2028\u2029]/g, (ch) =>
    `\\u${ch.charCodeAt(0).toString(16).padStart(4, "0")}`);
}
function htmlText(value) {
  return value.replace(/[&<>"']/g, (ch) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[ch]);
}
function abortError() {
  const error = new Error("Deck preview superseded or closed.");
  error.name = "AbortError";
  return error;
}

export function checkedDeck(result) {
  if (typeof result?.svg !== "string" || !Array.isArray(result.warnings)) throw new Error("Invalid graph-deck result.");
  if (result.manifest == null) throw new Error("No presentation resolved. Add a deck directive for a supported diagram family.");
  // Preserve Map-backed WASM records when producing portable JSON; never silently export {}.
  const manifest = JSON.parse(deckJson(result.manifest));
  if (!/^1\.\d+\.\d+$/.test(manifest.schemaVersion || "")) throw new Error("Unsupported deck manifest version.");
  const rect = (value) => value && [value.x, value.y, value.width, value.height].every(Number.isFinite) &&
    value.width >= 0 && value.height >= 0;
  const natural = (value) => Number.isSafeInteger(value) && value >= 0;
  if (!rect(manifest.viewBox) || manifest.viewBox.width <= 0 || manifest.viewBox.height <= 0 ||
      !manifest.options || !Number.isFinite(manifest.options.fitMargin) || manifest.options.fitMargin < 0 ||
      !Number.isFinite(manifest.options.zoomMax) || manifest.options.zoomMax <= 0 ||
      !Number.isFinite(manifest.options.dimOpacity) || manifest.options.dimOpacity < 0 || manifest.options.dimOpacity > 1 ||
      !Number.isFinite(manifest.options.autoAdvanceMs) || manifest.options.autoAdvanceMs < 0 ||
      !Array.isArray(manifest.slides) || !manifest.slides.length) throw new Error("Deck has no usable slides or camera geometry.");
  const ids = new Set();
  for (const slide of manifest.slides) {
    if (!slide || typeof slide.id !== "string" || !slide.id || ids.has(slide.id) ||
        typeof slide.title !== "string" || (slide.notes !== undefined && typeof slide.notes !== "string") || !rect(slide.bounds) ||
        !Number.isFinite(slide.fitMargin) || slide.fitMargin < 0 ||
        !Number.isFinite(slide.zoomMax) || slide.zoomMax <= 0 || !natural(slide.maxStep) ||
        !Array.isArray(slide.nodes)) throw new Error("Deck has an invalid slide.");
    ids.add(slide.id);
    for (const members of [slide.nodes, slide.edges ?? [], slide.clusters ?? []]) {
      if (!Array.isArray(members) || members.some((member) => !member ||
          typeof member.elementId !== "string" || !member.elementId || !natural(member.step) || member.step > slide.maxStep)) {
        throw new Error("Deck has invalid slide membership.");
      }
    }
    if (!Array.isArray(slide.steps ?? []) || (slide.steps ?? []).some((step) => !step ||
        !natural(step.step) || step.step > slide.maxStep || !Array.isArray(step.elementIds) ||
        step.elementIds.some((id) => typeof id !== "string" || !id))) throw new Error("Deck has invalid reveal steps.");
  }
  return { svg: result.svg, manifest, warnings: result.warnings };
}

export function checkDeckElements(deck, DOMParserClass = globalThis.DOMParser) {
  const svg = new DOMParserClass().parseFromString(deck.svg, "image/svg+xml");
  if (svg.querySelector("parsererror") || svg.documentElement.localName !== "svg" ||
      svg.documentElement.namespaceURI !== "http://www.w3.org/2000/svg") throw new Error("The deck renderer returned invalid SVG.");
  const ids = new Set();
  for (const element of svg.querySelectorAll("[id]")) {
    if (ids.has(element.id)) throw new Error(`Duplicate SVG element ID: ${element.id}`);
    ids.add(element.id);
  }
  const required = new Set();
  for (const slide of deck.manifest.slides) {
    for (const member of [...slide.nodes, ...(slide.edges || []), ...(slide.clusters || [])]) required.add(member.elementId);
    for (const step of slide.steps || []) for (const id of step.elementIds) required.add(id);
  }
  for (const id of Object.keys(deck.manifest.nodeGeometry || {})) required.add(id);
  for (const [id, ends] of Object.entries(deck.manifest.edgeEndpoints || {})) {
    required.add(id);
    required.add(ends.fromElementId);
    required.add(ends.toElementId);
  }
  for (const id of required) if (!ids.has(id)) throw new Error(`Deck references a missing SVG element: ${id}`);
}

const TOKENS = ["{{TITLE}}", "{{BG}}", "{{FG}}", "{{MANIFEST_JSON}}", "{{SVG_JS_STRING}}", "RUNTIME_JS"];
function checkAssets({ runtime, template }) {
  if (typeof runtime !== "string" || !runtime.includes("window.FmDeckRuntime") || /<\/script[\s/>]/i.test(runtime)) {
    throw new Error("The canonical deck runtime is missing or cannot be embedded safely.");
  }
  if (typeof template !== "string" || TOKENS.some((token) => template.split(token).length !== 2) ||
      template.split('<meta charset="utf-8">').length !== 2 || template.split("<script>").length !== 3 ||
      template.split("</body>").length !== 2) throw new Error("The canonical deck template is missing or incompatible.");
}

/** Load tracked CLI assets in a checkout, or their explicitly staged counterparts on Pages. */
export function createDeckAssetLoader(fetchImpl = globalThis.fetch) {
  let pending;
  async function load(paths, valid) {
    for (const path of paths) {
      try {
        const response = await fetchImpl(new URL(path, import.meta.url));
        if (!response.ok) continue;
        const text = await response.text();
        if (valid(text)) return text;
      } catch { /* Try the source-checkout location, not a CDN or an unrelated runtime. */ }
    }
    throw new Error("Deck assets unavailable. Serve the repository root or stage the deck runtime and template with the web assets.");
  }
  return () => {
    if (!pending) {
      pending = Promise.all([
        load(["./fm-deck-runtime.js", "../crates/fm-cli/src/deck_runtime.js"], (text) => text.includes("window.FmDeckRuntime") && !text.trimStart().startsWith("<")),
        load(["./fm-deck-template.html", "../crates/fm-cli/src/deck_template.html"], (text) => TOKENS.every((token) => text.includes(token))),
      ]).then(([runtime, template]) => {
        const assets = { runtime, template };
        checkAssets(assets);
        return assets;
      }).catch((error) => { pending = null; throw error; });
    }
    return pending;
  };
}

/** Bundle a paired engine result with the SAME runtime/template used by the CLI. No WASM is
 * needed to play the exported file. A nonce policy blocks input-supplied handlers/scripts and
 * external resources; data-URI images/fonts remain usable in the self-contained document. */
export function buildDeckHtml(result, assets, { nonce, background = "#f8fafc", foreground = "#0f172a" } = {}) {
  const deck = checkedDeck(result);
  checkAssets(assets);
  if (nonce === undefined) {
    const bytes = globalThis.crypto.getRandomValues(new Uint8Array(24));
    nonce = [...bytes].map((byte) => byte.toString(16).padStart(2, "0")).join("");
  }
  if (!/^[a-f0-9]{48}$/.test(nonce)) throw new Error("Invalid deck script nonce.");
  if (![background, foreground].every((color) => /^#[0-9a-f]{3}([0-9a-f]{3})?$/i.test(color))) throw new Error("Deck chrome colors must be hex colors.");
  const title = typeof deck.manifest.title === "string" ? deck.manifest.title : "Diagram presentation";
  const values = {
    "{{TITLE}}": htmlText(title), "{{BG}}": background, "{{FG}}": foreground,
    "{{MANIFEST_JSON}}": scriptJson(deck.manifest), "{{SVG_JS_STRING}}": scriptJson(deck.svg),
    RUNTIME_JS: assets.runtime,
  };
  const csp = `default-src 'none'; script-src 'nonce-${nonce}'; style-src 'unsafe-inline'; img-src data:; font-src data:; base-uri 'none'; form-action 'none'`;
  // Apply template-only changes BEFORE inserting data. Source containing a placeholder must
  // remain literal text, never become a second template expansion or a script boundary.
  let template = assets.template.replaceAll("<script>", `<script nonce="${nonce}">`)
    .replace('<meta charset="utf-8">', `<meta charset="utf-8">\n<meta http-equiv="Content-Security-Policy" content="${csp}">`);
  const guard = `<script nonce="${nonce}">
window.addEventListener("error", function(event) {
  window.__fmDeckFailed = true;
  if (parent !== window) parent.postMessage({kind:"fm-deck-error", token:"${nonce}", reason:event.message}, "*");
});
</script>\n`;
  template = template.replace(`<script nonce="${nonce}">`, guard + `<script nonce="${nonce}">`);
  template = template.replace("</body>", `<script nonce="${nonce}">
if (!window.__fmDeckFailed && document.querySelector("#deck-stage .fm-deck-viewport svg")) {
  if (parent !== window) parent.postMessage({kind:"fm-deck-ready", token:"${nonce}"}, "*");
}
</script>\n</body>`);
  const html = template.replace(/\{\{(?:TITLE|BG|FG|MANIFEST_JSON|SVG_JS_STRING)\}\}|RUNTIME_JS/g, (token) => values[token]);
  return { html, nonce, manifest: deck.manifest };
}

const MAX_DECK_SOURCE = 8 * 1024 * 1024;
const MAX_DECK_BLOCK = 32 * 1024;
const MAX_DECK_HISTORY = 64;
// Source directives use camelCase while the native IR uses snake_case.
const PLAYBACK_KEYS = {
  options: { fitMargin: "fit_margin", zoomMax: "zoom_max", dimOpacity: "dim_opacity", autoAdvanceMs: "auto_advance_ms" },
  overview: { enabled: "enabled", tour: "tour", title: "title", caption: "caption" },
};

// WASM exposes f32 settings as JS numbers (for example 0.20000000298023224).
// Show a decimal with the same native value; leave a higher-precision imported draft intact.
function cameraInputText(value) {
  if (value == null) return "";
  if (Math.fround(value) === value) {
    for (let digits = 1; digits <= 9; digits++) {
      const decimal = Number(value.toPrecision(digits));
      if (Math.fround(decimal) === value) return String(decimal);
    }
  }
  return String(value);
}

function authorText(value, maximum, name) {
  if (typeof value !== "string" || value.length > maximum) throw new Error(`${name} exceeds the authoring limit or is not text.`);
  for (const character of value) {
    const code = character.codePointAt(0);
    if (code >= 0xd800 && code <= 0xdfff) throw new Error(`${name} contains an unpaired surrogate.`);
  }
  return value;
}

function freezeDeck(value) {
  if (value && typeof value === "object") {
    Object.values(value).forEach(freezeDeck);
    Object.freeze(value);
  }
  return value;
}

function validateDeckSelectors(values, name) {
  if (!Array.isArray(values) || !values.length || values.length > 512) throw new Error(`${name} needs 1–512 selectors.`);
  const seen = new Set();
  for (const value of values) {
    authorText(value, 1024, name);
    if (!value.trim() || seen.has(value)) throw new Error(`${name} has an empty or repeated selector.`);
    seen.add(value);
  }
}

function validateRevealGroups(groups) {
  if (!Array.isArray(groups) || groups.length > 64) throw new Error("Reveal needs up to 64 selector groups.");
  const seen = new Set();
  for (const group of groups) {
    validateDeckSelectors(group, "Reveal group");
    for (const selector of group) {
      if (seen.has(selector)) throw new Error("A selector cannot appear in two reveal groups.");
      seen.add(selector);
    }
  }
}

/** Step numbers refer to the groups before the edit. Removing the last selector
 * from a group closes the gap, just as the player advances through occupied steps. */
export function assignRevealStep(groups, selector, step) {
  validateRevealGroups(groups);
  validateDeckSelectors([selector], "Reveal selector");
  if (!Number.isInteger(step) || step < 0 || step > groups.length + 1) throw new Error("Choose an available reveal step.");
  if (step && groups[step - 1]?.includes(selector)) return groups;
  const next = groups.map(group => group.filter(value => value !== selector));
  if (step === next.length + 1) next.push([selector]);
  else if (step) next[step - 1].push(selector);
  const occupied = next.filter(group => group.length);
  validateRevealGroups(occupied);
  return occupied;
}

/** Validate an authored deck, not a resolved manifest. JSON is the editable interchange;
 * existing JSON5 directives stay byte-for-byte in the source, never reserialized here. */
export function deckDraft(json) {
  authorText(json, MAX_DECK_BLOCK, "Deck draft");
  const spec = JSON.parse(json);
  function object(value, keys, name) {
    if (!value || Array.isArray(value) || typeof value !== "object") throw new Error(`${name} must be an object.`);
    for (const key of Object.keys(value)) if (!keys.includes(key)) throw new Error(`Unknown ${name} field: ${key}`);
  }
  function caption(value, name) {
    authorText(value, 1024, name);
    if (Array.from(value).length > 512) throw new Error(`${name} exceeds 512 characters.`);
  }
  function number(value, minimum, maximum, name) {
    if (typeof value !== "number" || !Number.isFinite(value) || value < minimum || value > maximum) throw new Error(`Invalid ${name}.`);
  }
  object(spec, ["title", "options", "overview", "tips", "slides"], "deck");
  if (spec.title !== undefined) caption(spec.title, "Deck title");
  if (spec.options !== undefined) {
    object(spec.options, ["fitMargin", "zoomMax", "dimOpacity", "autoAdvanceMs"], "options");
    for (const [key, value] of Object.entries(spec.options)) {
      number(value, key === "zoomMax" ? Number.MIN_VALUE : 0,
        key === "dimOpacity" ? 1 : key === "autoAdvanceMs" ? 600000 : 100000, key);
      if (key === "autoAdvanceMs" && !Number.isInteger(value)) throw new Error("Autoplay must use whole milliseconds.");
    }
  }
  if (spec.overview !== undefined) {
    object(spec.overview, ["title", "caption", "enabled", "tour"], "overview");
    for (const [key, value] of Object.entries(spec.overview)) {
      if (["enabled", "tour"].includes(key)) {
        if (typeof value !== "boolean") throw new Error(`Overview ${key} must be a boolean.`);
      } else caption(value, `Overview ${key}`);
    }
  }
  if (spec.tips !== undefined) {
    if (!spec.tips || typeof spec.tips !== "object" || Array.isArray(spec.tips)) throw new Error("Tips must be an object.");
    for (const [key, value] of Object.entries(spec.tips)) {
      authorText(key, 1024, "Tooltip node ID");
      caption(value, "Tooltip");
    }
  }
  if (!Array.isArray(spec.slides) || !spec.slides.length || spec.slides.length > 64) throw new Error("A deck needs 1–64 slides.");
  const ids = new Set();
  for (const slide of spec.slides) {
    object(slide, ["id", "title", "caption", "notes", "nodes", "reveal", "edges", "fitMargin", "zoomMax"], "slide");
    authorText(slide.id, 128, "Slide ID");
    if (!slide.id.trim() || ids.has(slide.id)) throw new Error("Slide IDs must be nonempty and unique.");
    ids.add(slide.id);
    for (const key of ["title", "caption", "notes"]) if (slide[key] !== undefined) caption(slide[key], `Slide ${key}`);
    validateDeckSelectors(slide.nodes, "Slide membership");
    if (slide.reveal !== undefined && slide.reveal !== "auto") {
      validateRevealGroups(slide.reveal);
    }
    if (slide.edges !== undefined && !["induced", "touching", "none"].includes(slide.edges)) throw new Error("Invalid slide edge policy.");
    if (slide.fitMargin !== undefined) number(slide.fitMargin, 0, 100000, "slide margin");
    if (slide.zoomMax !== undefined) number(slide.zoomMax, Number.MIN_VALUE, 100000, "slide zoom");
  }
  return freezeDeck(spec);
}

/** Append ONE independent directive. No scan of Mermaid labels, comments or JSON5 is needed.
 * A composition session remembers its own exact suffix and can replace it on subsequent edits. */
export function appendDeckDraft(source, json) {
  authorText(source, MAX_DECK_SOURCE, "Source");
  const spec = deckDraft(json);
  const newline = /\r\n|\r|\n/u.exec(source)?.[0] || "\n";
  // Escaping physical line separators and % also prevents a caption containing }%% from
  // looking like the lexical end of a directive. JSON decoding restores the exact text.
  const payload = JSON.stringify(spec).replace(/[%\u2028\u2029]/gu,
    character => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);
  const block = `%%{deck: ${payload}}%%${newline}`;
  if (new TextEncoder().encode(block).length > MAX_DECK_BLOCK) throw new Error("Deck directive exceeds 32 KiB. Split it into smaller compositions.");
  const separator = source && !/[\r\n]$/u.test(source) ? newline : "";
  const updatedSource = source + separator + block;
  authorText(updatedSource, MAX_DECK_SOURCE, "Updated source");
  return Object.freeze({ source, updatedSource, block, spec });
}

// Locate JSON5 values without interpreting them. The native parser decodes their meaning;
// these bounds let a visual edit retain comments, unknown fields and original spellings.
function deckTrivia(text, at) {
  while (at < text.length) {
    if (/\s/u.test(text[at])) { at++; continue; }
    if (text.startsWith("//", at)) {
      while (at < text.length && !/[\r\n]/u.test(text[at])) at++;
      continue;
    }
    if (text.startsWith("/*", at)) {
      const end = text.indexOf("*/", at + 2);
      if (end < 0) throw new Error("Unclosed deck comment. Repair it in the source.");
      at = end + 2; continue;
    }
    break;
  }
  return at;
}

function deckStringEnd(text, at) {
  const quote = text[at++];
  while (at < text.length) {
    if (text[at] === "\\") { at += 2; continue; }
    if (text[at++] === quote) return at;
  }
  throw new Error("Unclosed deck string. Repair it in the source.");
}

function deckValueEnd(text, start) {
  if (text[start] === '"' || text[start] === "'") return deckStringEnd(text, start);
  if (text[start] !== "{" && text[start] !== "[") {
    let at = start;
    while (at < text.length && !/[\s,}\]]/u.test(text[at]) &&
      !text.startsWith("//", at) && !text.startsWith("/*", at)) at++;
    if (at === start) throw new Error("Missing deck value.");
    return at;
  }
  const stack = [text[start]];
  for (let at = start + 1; at < text.length; at++) {
    at = deckTrivia(text, at);
    const character = text[at];
    if (character === '"' || character === "'") { at = deckStringEnd(text, at) - 1; continue; }
    if (character === "{" || character === "[") {
      if (stack.length >= 128) throw new Error("Deck nesting exceeds the editing limit.");
      stack.push(character);
    } else if (character === "}" || character === "]") {
      if (stack.pop() !== (character === "}" ? "{" : "[")) throw new Error("Mismatched deck delimiters.");
      if (!stack.length) return at + 1;
    }
  }
  throw new Error("Unclosed deck value. Repair it in the source.");
}

function deckMembers(text, start, end, array = false) {
  if (text[start] !== (array ? "[" : "{") || text[end - 1] !== (array ? "]" : "}")) {
    throw new Error("Deck slides must be objects in an array.");
  }
  const members = [], keys = new Set();
  let at = deckTrivia(text, start + 1);
  while (at < end - 1) {
    const keyFrom = at;
    let key;
    if (!array) {
      if (text[at] === '"' || text[at] === "'") {
        const finish = deckStringEnd(text, at);
        key = text.slice(at + 1, finish - 1);
        if (key.includes("\\")) throw new Error("Escaped deck property names require source editing.");
        at = finish;
      } else {
        const match = /^[A-Za-z_$][\w$]*/u.exec(text.slice(at, end));
        if (!match) throw new Error("Cannot locate deck property names safely. Edit this directive in the source.");
        key = match[0]; at += key.length;
      }
      if (keys.has(key)) throw new Error("Duplicate deck property names require source editing.");
      keys.add(key);
      at = deckTrivia(text, at);
      if (text[at++] !== ":") throw new Error("Missing deck property separator.");
      at = deckTrivia(text, at);
    }
    const from = at, to = deckValueEnd(text, at);
    at = deckTrivia(text, to);
    const comma = text[at] === "," ? at : null;
    if (comma === null && at !== end - 1) throw new Error("Cannot locate a deck value boundary safely.");
    members.push({ key, keyFrom, from, to, comma });
    at = comma === null ? at : deckTrivia(text, at + 1);
  }
  return members;
}

// Same-line comments belong to the preceding slide. Comments starting on a later
// line belong to the following slide; trivia after the final slide is the footer.
function deckInlineCommentEnd(text, start, end) {
  let at = start, found = false;
  while (at < end) {
    if (text[at] === "\r" || text[at] === "\n") {
      return found ? at + (text[at] === "\r" && text[at + 1] === "\n" ? 2 : 1) : start;
    }
    if (/\s/u.test(text[at])) { at++; continue; }
    if (text.startsWith("//", at)) {
      while (at < end && !/[\r\n]/u.test(text[at])) at++;
      found = true; continue;
    }
    if (text.startsWith("/*", at)) {
      at = text.indexOf("*/", at + 2) + 2;
      found = true; continue; // deckMembers already verified balanced comments.
    }
    break;
  }
  return found ? at : start;
}

function readDeckTarget(raw, prefixLength) {
  const bodyStart = deckTrivia(raw, prefixLength), bodyEnd = deckValueEnd(raw, bodyStart);
  const terminator = raw.trimEnd().length - 3;
  if (raw.slice(terminator).trim() !== "}%%" || deckTrivia(raw.slice(0, terminator), bodyEnd) !== terminator) {
    throw new Error("Unsupported deck directive boundary. Edit it in the source.");
  }
  const fields = deckMembers(raw, bodyStart, bodyEnd);
  const slides = fields.find(field => field.key === "slides");
  if (!slides) return null;
  const entries = deckMembers(raw, slides.from, slides.to, true);
  if (!entries.length) return null;
  const objects = entries.map(entry => deckMembers(raw, entry.from, entry.to));
  const playback = {};
  for (const section of Object.keys(PLAYBACK_KEYS)) {
    const field = fields.find(item => item.key === section);
    if (!field) continue;
    try { playback[section] = deckMembers(raw, field.from, field.to); }
    catch { playback[section] = null; } // An opaque section can still be retained while editing slides.
  }
  return { raw, bodyStart, bodyEnd, fields, slides, entries, objects, playback };
}

/** Trust only engine-reported directive ranges that exactly match this UTF-8 source. */
export function deckSourceDocument(source, snapshot) {
  authorText(source, MAX_DECK_SOURCE, "Source");
  const directives = snapshot?.parsed?.format_complement?.directives;
  if (!Array.isArray(directives)) throw new Error("The engine did not return deck source ranges. Update the WASM package.");
  const requested = new Set(directives.flatMap(directive => [directive.textRange?.startByte, directive.textRange?.endByte]));
  const offsets = new Map([[0, 0]]);
  const lines = new Map([[0, 1]]);
  let bytes = 0, units = 0, lineNumber = 1, previousWasCR = false;
  for (const character of source) {
    const code = character.codePointAt(0);
    bytes += code < 0x80 ? 1 : code < 0x800 ? 2 : code < 0x10000 ? 3 : 4;
    units += character.length;
    if (character === "\r" || (character === "\n" && !previousWasCR)) lineNumber++;
    previousWasCR = character === "\r";
    if (requested.has(bytes)) {
      offsets.set(bytes, units);
      lines.set(bytes, lineNumber);
    }
  }
  const targets = [], unavailable = [];
  const declaredSlides = snapshot?.parsed?.ir?.deck?.slides || [];
  let previous = 0;
  for (const directive of directives) {
    const from = offsets.get(directive.textRange?.startByte), to = offsets.get(directive.textRange?.endByte);
    if (from === undefined || to === undefined || from < previous || from >= to ||
      source.slice(from, to) !== directive.text) throw new Error("Deck source ranges are stale or invalid.");
    previous = to;
    const prefix = /^\s*%%\{\s*deck\s*:\s*/iu.exec(directive.text);
    if (!prefix) continue;
    const line = lines.get(directive.textRange.startByte);
    try {
      const target = readDeckTarget(directive.text, prefix[0].length);
      if (target) {
        const firstSlide = declaredSlides.findIndex(slide => slide.span?.start?.line === line);
        targets.push({ ...target, from, to, line, firstSlide });
      }
    } catch (error) {
      // Range integrity was verified above. An unsupported JSON5 shape in this
      // verified block must not prevent selection of an independent sibling.
      unavailable.push({ line, reason: error.message });
    }
  }
  const slideIds = declaredSlides.map(slide => slide.id);
  // Equal numeric values alone cannot tell an explicit camera override from an inherited one.
  const slideCamera = declaredSlides.map(slide => ({
    inheritsMargin: slide.fit_margin == null, inheritsZoom: slide.zoom_max == null,
  }));
  return freezeDeck({ source, targets, unavailable, slideIds, slideCamera });
}

/** Decode a selected directive using its isolated native parse, never eval or a JS JSON5 parser.
 * Read only explicitly authored playback and slide fields. Sibling directives may override them. */
export function deckSourceDraft(target, snapshot) {
  const parsed = JSON.parse(deckJson(snapshot))?.parsed;
  const rawDeck = parsed?.ir?.deck;
  if (!rawDeck || !Array.isArray(parsed.warnings) || !Array.isArray(rawDeck.slides) ||
    rawDeck.slides.length !== target.entries.length) throw new Error("The engine could not read every slide in this directive. Repair it in the source.");
  const lossy = parsed.warnings.find(warning => typeof warning !== "string" ||
    (/deck/iu.test(warning) && !warning.startsWith("deck:") && !/unknown deck .*ignored/iu.test(warning)));
  if (lossy) throw new Error(`The directive needs source repair before visual editing: ${lossy}`);
  const spec = { slides: rawDeck.slides.map((slide, index) => {
    const keys = new Set(target.objects[index].map(field => field.key));
    const result = { id: slide.id, nodes: slide.nodes };
    if (keys.has("notes") && typeof slide.notes !== "string") {
      throw new Error("This renderer cannot read the authored speaker notes. Update the engine before editing this slide.");
    }
    for (const key of ["title", "caption", "notes", "edges"]) if (keys.has(key)) result[key] = slide[key];
    for (const [key, native] of [["fitMargin", "fit_margin"], ["zoomMax", "zoom_max"]]) {
      if (keys.has(key)) result[key] = slide[native];
    }
    if (keys.has("reveal")) {
      if (slide.reveal === "Auto") result.reveal = "auto";
      else if (Array.isArray(slide.reveal?.Groups)) result.reveal = slide.reveal.Groups;
      else throw new Error("The engine could not preserve the authored reveal groups.");
    }
    return result;
  }) };
  if (target.fields.some(field => field.key === "title")) spec.title = rawDeck.title;
  for (const [section, keys] of Object.entries(PLAYBACK_KEYS)) {
    for (const field of target.playback[section] || []) {
      if (Object.hasOwn(keys, field.key)) {
        const value = rawDeck[section]?.[keys[field.key]];
        if (value === undefined) throw new Error(`The engine could not read ${section}.${field.key}.`);
        (spec[section] ||= {})[field.key] = value;
      }
    }
  }
  return deckDraft(JSON.stringify(spec));
}

function spliceDeck(text, edits) {
  let result = text;
  for (const edit of edits.sort((a, b) => b.from - a.from)) {
    result = result.slice(0, edit.from) + edit.text + result.slice(edit.to);
  }
  return result;
}

const deckLiteral = value => JSON.stringify(value).replace(/[%\u2028\u2029]/gu,
  character => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);

// Preserve authored comments even when the surrounding value or property is
// removed. Quoted text can itself contain comment markers.
function deckComments(raw, start, end) {
  const comments = [];
  for (let at = start; at < end;) {
    if (raw[at] === '"' || raw[at] === "'") {
      at = deckStringEnd(raw, at);
      continue;
    }
    const next = deckTrivia(raw, at);
    if (next === at) { at++; continue; }
    const trivia = raw.slice(at, Math.min(next, end));
    if (trivia.includes("/")) comments.push(trivia);
    at = next;
  }
  return comments.join("");
}

function patchDeckValue(raw, start, end, before, after) {
  if (before && after && typeof before === "object" && typeof after === "object" &&
    !Array.isArray(before) && !Array.isArray(after)) {
    return patchDeckObject(raw, start, end, deckMembers(raw, start, end), before, after);
  }
  if (!Array.isArray(before) || !Array.isArray(after)) {
    return deckComments(raw, start, end) + deckLiteral(after);
  }
  // Anchor both ends on unchanged selectors or reveal groups. For a checkbox
  // insertion/removal this leaves every other original token in place.
  const entries = deckMembers(raw, start, end, true), edits = [];
  const shared = Math.min(before.length, after.length);
  let first = 0, suffix = 0;
  while (first < shared && JSON.stringify(before[first]) === JSON.stringify(after[first])) first++;
  while (first + suffix < shared &&
    JSON.stringify(before.at(-suffix - 1)) === JSON.stringify(after.at(-suffix - 1))) suffix++;
  const oldEnd = before.length - suffix, newEnd = after.length - suffix;
  for (let i = first; i < oldEnd; i++) {
    const { from, to, comma } = entries[i];
    if (i < newEnd) {
      if (JSON.stringify(before[i]) !== JSON.stringify(after[i])) {
        edits.push({ from, to, text: patchDeckValue(raw, from, to, before[i], after[i]) });
      }
    } else {
      edits.push({ from, to, text: deckComments(raw, from, to) });
      if (comma !== null) edits.push({ from: comma, to: comma + 1, text: "" });
    }
  }
  if (newEnd > oldEnd) {
    const values = after.slice(oldEnd, newEnd).map(deckLiteral).join(", ");
    if (suffix) {
      const insert = oldEnd === 0 ? start + 1 : entries[oldEnd - 1].comma + 1;
      edits.push({ from: insert, to: insert, text: values + "," });
    } else {
      const prefix = entries.length && entries.at(-1).comma === null ? ", " : "";
      edits.push({ from: end - 1, to: end - 1, text: prefix + values });
    }
  }
  return spliceDeck(raw.slice(start, end), edits.map(edit => ({ ...edit, from: edit.from - start, to: edit.to - start })));
}

function patchDeckObject(raw, start, end, fields, before, after) {
  const edits = [], additions = [];
  for (const key of new Set([...Object.keys(before), ...Object.keys(after)])) {
    if (JSON.stringify(before[key]) === JSON.stringify(after[key])) continue;
    // The form displays the implicit edge default without forcing it into source.
    if (!(key in before) && key === "edges" && after[key] === "induced") continue;
    const field = fields.find(item => item.key === key);
    if (after[key] === undefined) {
      if (field) {
        edits.push({ from: field.keyFrom, to: field.to, text: deckComments(raw, field.keyFrom, field.to) });
        if (field.comma !== null) edits.push({ from: field.comma, to: field.comma + 1, text: "" });
      }
    } else if (field) edits.push({ from: field.from, to: field.to,
      text: patchDeckValue(raw, field.from, field.to, before[key], after[key]) });
    else additions.push(`${JSON.stringify(key)}: ${deckLiteral(after[key])}`);
  }
  if (additions.length) {
    const retained = fields.filter(field => !(field.key in before) || after[field.key] !== undefined);
    const comma = retained.length && retained.at(-1).comma === null ? ", " : "";
    edits.push({ from: end - 1, to: end - 1, text: comma + additions.join(", ") });
  }
  return spliceDeck(raw.slice(start, end), edits.map(edit => ({ ...edit, from: edit.from - start, to: edit.to - start })));
}

/** Edit the selected directive's slides without guessing identity from editable IDs.
 * Each order entry is an original index, null for a new slide, or {copyOf: index} for an
 * explicit duplicate. Retained originals occur at most once; copies keep their source
 * extensions and comments. Omitted originals are removed with their attached comments. */
export function planDeckSourceEdit(document, index, original, json, order) {
  const target = document.targets[index], spec = deckDraft(json);
  if (!target || !Array.isArray(order) || spec.slides.length !== order.length ||
    original.slides.length !== target.entries.length) {
    throw new Error("Every draft slide needs a valid source identity.");
  }
  const retained = new Set();
  for (const item of order) {
    if (item === null) continue;
    const copy = item && typeof item === "object" && !Array.isArray(item) &&
      Object.keys(item).length === 1 && Object.hasOwn(item, "copyOf");
    const origin = copy ? item.copyOf : item;
    if (!Number.isInteger(origin) || origin < 0 || origin >= original.slides.length ||
      (!copy && retained.has(origin))) throw new Error("Every draft slide needs a valid source identity; use an explicit copy to duplicate a slide.");
    if (!copy) retained.add(origin);
  }
  if (spec.tips !== undefined) {
    throw new Error("Edit node tips in the source when revising an existing directive.");
  }
  const raw = target.raw, parts = ["["], close = target.slides.to - 1;
  let leading = target.slides.from + 1;
  const pieces = target.entries.map((entry, slot) => {
    const before = raw.slice(leading, entry.from);
    if (entry.comma === null) {
      leading = deckInlineCommentEnd(raw, entry.to, close);
      return { before, tail: raw.slice(entry.to, leading), afterComma: "" };
    }
    const limit = target.entries[slot + 1]?.from ?? close;
    leading = deckInlineCommentEnd(raw, entry.comma + 1, limit);
    return { before, tail: raw.slice(entry.to, entry.comma), afterComma: raw.slice(entry.comma + 1, leading) };
  });
  const footer = raw.slice(leading, close), trailingComma = target.entries.at(-1).comma !== null;
  const newline = /\r\n|\r|\n/u.exec(raw)?.[0];
  const firstLine = raw.slice(0, target.entries[0].from).split(/\r\n|\r|\n/u).at(-1);
  const newLeading = newline ? newline + /^\s*/u.exec(firstLine)[0] : " ";
  for (const [slot, item] of order.entries()) {
    const origin = item !== null && typeof item === "object" ? item.copyOf : item;
    const entry = origin === null ? null : target.entries[origin];
    const piece = entry ? pieces[origin] : { before: newLeading, tail: "", afterComma: "" };
    const value = entry ? patchDeckObject(raw, entry.from, entry.to,
      target.objects[origin], original.slides[origin], spec.slides[slot]) : deckLiteral(spec.slides[slot]);
    parts.push(piece.before, value, piece.tail,
      slot < order.length - 1 || trailingComma ? "," : "", piece.afterComma);
  }
  parts.push(footer, "]");
  const before = "title" in original ? { title: original.title } : {};
  const after = "title" in spec ? { title: spec.title } : {};
  for (const section of Object.keys(PLAYBACK_KEYS)) {
    if (target.playback[section] === null && spec[section] !== undefined) {
      throw new Error(`Edit the ${section} section directly in the source.`);
    }
    if (target.playback[section]) {
      // Patch children even when clearing the last authored control. Unknown keys
      // and comments belong to the source, including inside otherwise empty objects.
      before[section] = original[section] || {};
      after[section] = spec[section] || {};
    } else if (spec[section] !== undefined) after[section] = spec[section];
  }
  // Rescan after moving slides because the positions of later settings can shift.
  let replacement = spliceDeck(raw, [{ from: target.slides.from, to: target.slides.to, text: parts.join("") }]);
  const end = deckValueEnd(replacement, target.bodyStart);
  replacement = replacement.slice(0, target.bodyStart) + patchDeckObject(replacement, target.bodyStart, end,
    deckMembers(replacement, target.bodyStart, end), before, after) + replacement.slice(end);
  if (new TextEncoder().encode(replacement).length > MAX_DECK_BLOCK || replacement.split(/\r\n|\r|\n/u).length > 400) {
    throw new Error("Edited deck directive exceeds the engine's source limits.");
  }
  const updatedSource = document.source.slice(0, target.from) + replacement + document.source.slice(target.to);
  authorText(updatedSource, MAX_DECK_SOURCE, "Updated source");
  return freezeDeck({ source: document.source, updatedSource, spec, index });
}

/** Read author IDs only from the engine's addressable SVG groups. This does not parse source
 * or mount SVG. Large catalogs are searchable by the UI without creating one control per node. */
export function deckNodeCatalog(svg, DOMParserClass = globalThis.DOMParser) {
  authorText(svg, 16 * 1024 * 1024, "SVG");
  const parsed = new DOMParserClass().parseFromString(svg, "image/svg+xml");
  const root = parsed.documentElement;
  if (parsed.doctype || parsed.querySelector("parsererror") || root?.localName !== "svg" ||
      root.namespaceURI !== "http://www.w3.org/2000/svg") throw new Error("The engine returned invalid SVG for node selection.");
  const nodes = new Map();
  for (const element of root.querySelectorAll('[id^="fm-node-"][data-id]')) {
    const id = element.getAttribute("data-id");
    if (id && !nodes.has(id)) {
      const label = element.querySelector("title")?.textContent || id;
      nodes.set(id, Object.freeze({ id, label }));
    }
  }
  return Object.freeze([...nodes.values()]);
}

// Only the native IR ties the author's subgraph key to its display title. Keep selectors
// symbolic so edits to nested membership take effect on the next engine render.
function deckGroupCatalog(ir) {
  const groups = new Map();
  for (const group of ir?.graph?.subgraphs || []) {
    if (typeof group.key !== "string" || !group.key || groups.has(group.key)) continue;
    const title = ir.labels?.[group.title]?.text;
    groups.set(group.key, { id: "subgraph:" + group.key, label: title || group.key });
  }
  return [...groups.values()];
}

function readDeckCatalog(backend, source) {
  return typeof backend.renderSource === "function"
    ? backend.renderSource(source) : backend.renderDeck(source);
}

function checkAuthoredSlides(spec, before, after) {
  const previous = before?.slides || [], resolved = after.slides;
  if (resolved.length !== previous.length + spec.slides.length ||
      previous.some((slide, index) => slide.id !== resolved[index].id)) {
    throw new Error("The engine dropped slides or changed the existing slide order. The source was not changed.");
  }
  for (const [index, slide] of spec.slides.entries()) {
    const actual = resolved[previous.length + index];
    if (actual.id !== slide.id || actual.title !== (slide.title ?? slide.id) ||
        (actual.caption || "") !== (slide.caption || "") || (actual.notes || "") !== (slide.notes || "") || !actual.nodes.length) {
      throw new Error(`Slide '${slide.id}' was renamed, truncated or could not be resolved.`);
    }
    const members = new Map(actual.nodes.map(node => [node.sourceId, node.step]));
    const literal = selector => selector !== "*" && !selector.startsWith("subgraph:");
    for (const selector of slide.nodes.filter(literal)) {
      if (!members.has(selector)) throw new Error(`Slide '${slide.id}' is missing node '${selector}'.`);
    }
    if (Array.isArray(slide.reveal)) for (const [step, group] of slide.reveal.entries()) {
      for (const selector of group.filter(literal)) {
        if (members.get(selector) !== step + 1) throw new Error(`Slide '${slide.id}' could not reveal '${selector}' at step ${step + 1}.`);
      }
    }
    if (slide.reveal === undefined && actual.maxStep !== 0) throw new Error(`Slide '${slide.id}' has unexpected reveal steps.`);
    if (slide.edges === "none" && actual.edges?.length) throw new Error(`Slide '${slide.id}' still contains edges.`);
  }
}

// An unresolved slide stays in the source IR but vanishes from the player manifest.
// Use the declaration range to reserve sibling IDs and split the rendered siblings.
function editedSlideContext(edit, resolved) {
  const { slideIds, targets, slideCamera } = edit.document;
  const start = targets[edit.index].firstSlide, end = start + edit.original.slides.length;
  if (start < 0 || edit.original.slides.some((slide, i) => slideIds[start + i] !== slide.id)) {
    throw new Error("The engine dropped or renamed an authored declaration. Repair the source before visual editing.");
  }
  const rendered = new Map(resolved.map(slide => [slide.id, slide]));
  const ordered = slideIds.filter(id => rendered.has(id));
  if (ordered.length !== resolved.length || ordered.some((id, i) => id !== resolved[i].id)) {
    throw new Error("The rendered slide order does not match the source declarations.");
  }
  const before = slideIds.slice(0, start), after = slideIds.slice(end);
  return { camera: new Map(slideIds.map((id, i) => [id, slideCamera[i]])), otherIds: [...before, ...after], prefix: before.filter(id => rendered.has(id)).map(id => rendered.get(id)),
    suffix: after.filter(id => rendered.has(id)).map(id => rendered.get(id)) };
}

/** Compose against an exact source revision. The engine resolves every selector/reveal and
 * supplies the paired SVG/manifest; JavaScript never computes graph membership or geometry. */
export class DeckAuthoringSession {
  #render;
  #renderSource;
  #cancel;
  #checkElements;
  #source = "";
  #base = "";
  #revision = 0;
  #prepared = null;
  #disposed = false;
  #history = [];
  #cursor = 0;
  #context = Symbol();
  #document = null;
  #sourceEdit = null;

  constructor({ renderDeck, renderSource, cancelRender = () => {}, checkElements = checkDeckElements }) {
    if (![renderDeck, cancelRender, checkElements].every(fn => typeof fn === "function")) throw new TypeError("Deck authoring requires a renderer and SVG validator.");
    this.#render = renderDeck;
    this.#renderSource = renderSource;
    this.#cancel = cancelRender;
    this.#checkElements = checkElements;
  }
  get source() { return this.#source; }
  get ownsComposition() { return this.#base !== this.#source; }
  get editingSource() { return this.#sourceEdit !== null; }
  get canUndo() { return !this.#disposed && this.#cursor > 0; }
  get canRedo() { return !this.#disposed && this.#cursor < this.#history.length; }
  startComposition() {
    if (this.#disposed) throw abortError();
    this.cancel();
    this.#context = Symbol();
    this.#document = this.#sourceEdit = null;
    this.#base = this.#source;
  }
  setSource(source) {
    this.startComposition();
    this.#history = [];
    this.#cursor = 0;
    authorText(source, MAX_DECK_SOURCE, "Source");
    this.#source = this.#base = source;
  }
  observeSource(source) {
    if (this.#disposed) throw abortError();
    this.cancel();
    this.#history = [];
    this.#cursor = 0;
    this.#document = null;
    if (this.#sourceEdit) {
      this.#sourceEdit = null;
      authorText(source, MAX_DECK_SOURCE, "Source");
      this.#source = this.#base = source;
      return false; // An external edit always requires reloading verified directive ranges.
    }
    authorText(source, MAX_DECK_SOURCE, "Source");
    // A known, unchanged trailing block can survive edits to the diagram before it. This
    // is an exact suffix check, not a search for similar directives or a source parser.
    // Document switches MUST use setSource, even if their text happens to be identical.
    const suffix = this.#source.slice(this.#base.length);
    const retained = !!suffix && source.endsWith(suffix);
    this.#base = retained ? source.slice(0, -suffix.length) : source;
    this.#source = source;
    return retained;
  }
  cancel() { this.#revision += 1; this.#prepared = null; this.#cancel(); }
  async loadDirectives() {
    if (this.#disposed) throw abortError();
    if (typeof this.#renderSource !== "function") throw new Error("This backend cannot read existing deck directives.");
    this.cancel();
    const version = this.#revision, source = this.#source;
    const result = await this.#renderSource(source);
    if (this.#disposed || version !== this.#revision || source !== this.#source) throw abortError();
    this.#document = deckSourceDocument(source, result?.snapshot);
    return this.#document;
  }
  async editDirective(document, index) {
    if (this.#disposed || document !== this.#document || document.source !== this.#source ||
      !document.targets[index]) throw abortError();
    this.cancel();
    const version = this.#revision, source = this.#source;
    // Decode only the selected directive. Other directives' last-writer-wins settings
    // must never be mistaken for the values authored in this one.
    const result = await this.#renderSource(`flowchart LR\n${document.targets[index].raw}\n`);
    if (this.#disposed || version !== this.#revision || source !== this.#source) throw abortError();
    const original = deckSourceDraft(document.targets[index], result?.snapshot);
    this.#sourceEdit = { document, index, original };
    this.#base = source;
    this.#context = Symbol();
    return original;
  }
  async prepare(json, order) {
    if (this.#disposed) throw abortError();
    this.cancel();
    const version = this.#revision, source = this.#source;
    const editing = this.#sourceEdit;
    if (!editing && order != null) throw new Error("Reload the directive before applying this draft.");
    const plan = editing ? planDeckSourceEdit(editing.document, editing.index, editing.original, json, order)
      : appendDeckDraft(this.#base, json);
    const live = () => {
      if (this.#disposed || version !== this.#revision || source !== this.#source) throw abortError();
    };
    // Inspect existing slides separately so duplicate IDs / truncation cannot masquerade as
    // a successfully appended slide. Each artifact still comes from ONE engine invocation.
    const original = await this.#render(this.#base);
    live();
    if (typeof original?.svg !== "string" || !Array.isArray(original.warnings)) throw new Error("Invalid original deck result.");
    const previous = original.manifest == null ? null : checkedDeck(original).manifest;
    const context = editing ? editedSlideContext(editing, previous?.slides || []) : null;
    const otherIds = context?.otherIds ?? previous?.slides.map(slide => slide.id) ?? [];
    if (otherIds.length + plan.spec.slides.length > 64) throw new Error("The existing presentation plus this composition exceeds 64 slides.");
    for (const slide of plan.spec.slides) if (otherIds.includes(slide.id)) {
      throw new Error(`Slide ID '${slide.id}' is already used in the source. Choose another ID.`);
    }
    const result = await this.#render(plan.updatedSource);
    live();
    const deck = checkedDeck(result);
    if (context) {
      const first = context.prefix.length, end = first + plan.spec.slides.length;
      // A camera default applies across directive boundaries. Recompute only the fields
      // that inherit an edited default; every other byte of each sibling must still match.
      const siblings = slides => slides.map(slide => {
        const camera = context.camera.get(slide.id);
        const expected = { ...slide };
        if (camera.inheritsMargin && plan.spec.options?.fitMargin !== editing.original.options?.fitMargin) {
          expected.fitMargin = deck.manifest.options.fitMargin;
        }
        if (camera.inheritsZoom && plan.spec.options?.zoomMax !== editing.original.options?.zoomMax) {
          expected.zoomMax = deck.manifest.options.zoomMax;
        }
        return expected;
      });
      if (deck.manifest.slides.length !== end + context.suffix.length ||
        deckJson(deck.manifest.slides.slice(0, first)) !== deckJson(siblings(context.prefix)) ||
        deckJson(deck.manifest.slides.slice(end)) !== deckJson(siblings(context.suffix))) {
        throw new Error("The edit changed another directive's slides. The source was not changed.");
      }
      checkAuthoredSlides(plan.spec, null, { slides: deck.manifest.slides.slice(first, end) });
    } else {
      checkAuthoredSlides(plan.spec, previous, deck.manifest);
      // An appended directive is the last writer. A preview must reflect its
      // declared playback controls; earlier edited directives can be overridden.
      for (const [section, keys] of Object.entries(PLAYBACK_KEYS)) {
        for (const key of Object.keys(keys)) {
          let expected = plan.spec[section]?.[key];
          let resolved = deck.manifest[section]?.[key];
          if (section === "overview" && key === "caption" && deck.manifest.overview) resolved ??= "";
          if (expected !== undefined && section === "options" && key !== "autoAdvanceMs") {
            // Native manifest projection rounds nonnegative f32 camera settings to two decimals.
            expected = Math.fround(Math.round(Math.fround(Math.fround(expected) * 100)) / 100);
            resolved = Math.fround(resolved);
          }
          if (expected !== undefined && resolved !== expected) throw new Error(`The engine did not apply ${section}.${key}.`);
        }
      }
    }
    await this.#checkElements(deck);
    live();
    // Own all response data: a caller or a transport cannot mutate a reviewed confirmation.
    const snapshot = JSON.parse(deckJson(deck));
    this.#prepared = freezeDeck({ source, updatedSource: plan.updatedSource,
      spec: plan.spec, deck: snapshot, existingSlides: otherIds.length, editingSource: !!editing });
    return this.#prepared;
  }
  commit(prepared) {
    if (this.#disposed || !prepared || prepared !== this.#prepared || prepared.source !== this.#source) throw abortError();
    if (this.#source !== prepared.updatedSource) {
      // A verified edit replaces one bounded directive (or this composition's suffix).
      // Keep independent bytes so a short substring cannot retain a whole diagram.
      const target = this.#sourceEdit?.document.targets[this.#sourceEdit.index];
      const from = target?.from ?? this.#base.length;
      const tailLength = target ? this.#base.length - target.to : 0;
      const encoder = new TextEncoder();
      const block = source => encoder.encode(source.slice(from, source.length - tailLength));
      this.#history.length = this.#cursor;
      this.#history.push({ context: this.#context, from, tailLength,
        before: block(this.#source), after: block(prepared.updatedSource) });
      if (this.#history.length > MAX_DECK_HISTORY) this.#history.shift();
      this.#cursor = this.#history.length;
    }
    this.#source = prepared.updatedSource;
    this.#prepared = null;
    this.#revision += 1;
    return this.#source;
  }
  #restore(change, bytes) {
    this.cancel();
    const block = new TextDecoder("utf-8", { ignoreBOM: true }).decode(bytes);
    this.#source = this.#source.slice(0, change.from) + block +
      this.#source.slice(this.#source.length - change.tailLength);
    this.#document = null;
    if (this.#context !== change.context) {
      // Crossing drafts can shift directive ranges and invalidate append ownership.
      this.#sourceEdit = null;
      this.#base = this.#source;
      this.#context = Symbol();
    }
    return this.#source;
  }
  undo() {
    if (!this.canUndo) throw abortError();
    const change = this.#history[--this.#cursor];
    return this.#restore(change, change.before);
  }
  redo() {
    if (!this.canRedo) throw abortError();
    const change = this.#history[this.#cursor++];
    return this.#restore(change, change.after);
  }
  dispose() { if (!this.#disposed) { this.#disposed = true; this.cancel(); } }
}

/** Visual composition owns a draft, not a second document. Applying publishes one normal
 * source-input event, so recovery, history, sharing and exports see the same directive. */
export function mountDeckComposer({ sourceEl, panelEl, backend, loadAssets = createDeckAssetLoader(),
  timeoutMs = 60000, saveFile, readCatalog = source => readDeckCatalog(backend, source) }) {
  if (!backend || ![backend.renderDeck, backend.cancel, backend.dispose].every(fn => typeof fn === "function")) throw new TypeError("Deck composition requires a rendering backend.");
  if (!Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 120000) throw new RangeError("Invalid composition timeout.");
  const document = panelEl.ownerDocument, host = document.defaultView;
  const session = new DeckAuthoringSession({ renderDeck: source => backend.renderDeck(source),
    renderSource: typeof backend.renderSource === "function" ? source => backend.renderSource(source) : undefined,
    cancelRender: () => backend.cancel(), checkElements: deck => checkDeckElements(deck, host.DOMParser) });
  session.setSource(sourceEl.value);
  let spec = { slides: [] }, selected = -1, catalog = [], usedIds = new Set();
  let sourceDocument = null, sourceOrder = null, playbackFields = {};
  let prepared = null, frame = null, frameWait = null, frameNonce = null, operation = 0, cancelWait = null, deadline;
  let disposed = false, suspended = false, busy = false, ownInput = false, dirty = false;
  const listeners = [], urls = new Map();
  function make(tag, text, parent = panelEl, suffix) {
    const element = document.createElement(tag);
    if (text) element.textContent = text;
    if (suffix) element.id = `deck-compose-${suffix}`;
    parent.append(element);
    return element;
  }
  function listen(target, type, fn) {
    target.addEventListener(type, fn);
    listeners.push(() => target.removeEventListener(type, fn));
  }
  function button(text, suffix, parent = panelEl) {
    const element = make("button", text, parent, suffix); element.type = "button"; return element;
  }
  function field(text, tag, suffix, parent = panelEl) {
    const label = make("label", text, parent);
    label.style.display = "block";
    const element = make(tag, "", label, suffix);
    element.style.cssText = "display:block;box-sizing:border-box;width:100%;max-width:100%";
    if (tag === "textarea") element.rows = 2;
    return element;
  }
  function options(select, entries) {
    for (const [value, text] of entries) { const option = make("option", text, select); option.value = value; }
  }
  make("h3", "Compose presentation slides");
  make("p", "Compose additional slides, or load an existing slide directive to add, duplicate, remove or reorder slides and edit their content. Validate and preview before applying. The draft stays here when this panel closes; download its JSON to keep it across page reloads.");
  const loadExisting = button("Read existing slide directives", "load-existing");
  const sourceChoice = field("Existing slide directive", "select", "source-directive");
  const editExisting = button("Edit selected directive", "edit-existing");
  const newComposition = button("Compose additional slides", "new");
  const deckTitle = field("Presentation title (blank inherits existing title)", "input", "title");
  const playback = make("fieldset"); make("legend", "Presentation playback", playback);
  const cameraInputs = {};
  for (const [key, label] of [["fitMargin", "Default camera margin"], ["zoomMax", "Default maximum zoom"],
    ["dimOpacity", "Opacity of dimmed elements (0–1)"]]) {
    const input = field(label + " (blank inherits)", "input", key, playback);
    input.type = "number"; input.min = "0"; input.step = "any";
    if (key === "dimOpacity") input.max = "1";
    cameraInputs[key] = input;
  }
  const interval = field("Autoplay interval in milliseconds (0 disables, blank inherits)", "input", "autoplay", playback);
  interval.type = "number"; interval.min = "0"; interval.max = "600000"; interval.step = "1";
  const overview = field("Overview scene", "select", "overview-enabled", playback);
  const tour = field("Tour slides in overview", "select", "overview-tour", playback);
  for (const select of [overview, tour]) options(select, [["", "Inherit"], ["true", "Enabled"], ["false", "Disabled"]]);
  const overviewTitle = field("Overview title (blank inherits)", "input", "overview-title", playback);
  const overviewCaption = field("Overview caption (blank inherits)", "textarea", "overview-caption", playback);
  const loadNodes = button("Load nodes and subgraphs", "load-nodes");
  const catalogStatus = make("p", "Node choices have not been loaded.", panelEl, "catalog-status");
  const slideList = field("Slides in this composition", "select", "slides");
  const actions = make("div");
  const add = button("Add slide", "add", actions), duplicate = button("Duplicate slide", "duplicate", actions);
  const up = button("Move earlier", "up", actions), down = button("Move later", "down", actions);
  const remove = button("Remove from draft", "remove", actions);
  const fields = make("fieldset", "", panelEl, "fields");
  make("legend", "Selected slide", fields);
  const id = field("Slide ID", "input", "id", fields);
  const title = field("Slide title (blank uses ID)", "input", "slide-title", fields);
  const caption = field("Narration / caption", "textarea", "caption", fields);
  const notes = field("Speaker notes (included in the exported file)", "textarea", "notes", fields);
  const members = field('Node selectors as JSON (IDs, "subgraph:KEY", or "*")', "textarea", "members", fields);
  const all = button("Use whole diagram (*)", "all", fields);
  const search = field("Find nodes or subgraphs", "input", "search", fields); search.type = "search";
  const picker = make("div", "", fields, "nodes");
  picker.style.cssText = "max-height:180px;overflow:auto";
  const count = make("p", "", fields, "node-count");
  const reveal = field("Reveal order", "select", "reveal", fields);
  options(reveal, [["none", "All visible on entry"], ["auto", "Automatic — engine dependency order"], ["groups", "Authored step groups"]]);
  const revealEditor = make("div", "", fields);
  const selector = field("Node or group to reveal", "input", "reveal-selector", revealEditor);
  const suggestions = make("datalist", "", revealEditor, "reveal-suggestions");
  selector.setAttribute("list", suggestions.id);
  const step = field("Reveal step", "select", "reveal-step", revealEditor);
  const assign = button("Set reveal step", "assign-reveal", revealEditor);
  const groups = field('Reveal groups as JSON (for example [["b"],["c"]])', "textarea", "groups", revealEditor);
  const edges = field("Edges", "select", "edges", fields);
  options(edges, [["induced", "Between slide members"], ["touching", "All touching edges"], ["none", "No edges"]]);
  const margin = field("Camera margin (blank inherits)", "input", "margin", fields);
  const zoom = field("Maximum zoom (blank inherits)", "input", "zoom", fields);
  for (const input of [margin, zoom]) { input.type = "number"; input.min = "0"; input.step = "any"; }
  const validate = button("Validate and preview composition", "validate");
  const apply = button("Apply composition to source", "apply");
  const cancel = button("Cancel review", "cancel");
  const undo = button("Undo source application", "undo"), redo = button("Redo source application", "redo");
  const downloadDraft = button("Download composition JSON", "download");
  const importDraft = field("Replace draft from composition JSON", "input", "import");
  importDraft.type = "file"; importDraft.accept = ".json,application/json";
  const status = make("p", "No source changes until Apply.", panelEl, "status"); status.setAttribute("role", "status");
  const review = make("pre", "", panelEl, "review"); review.style.cssText = "white-space:pre-wrap;overflow-wrap:anywhere;max-height:220px;overflow:auto";
  const preview = make("div", "", panelEl, "preview");

  function controls() {
    const locked = disposed || suspended;
    for (const control of [deckTitle, loadNodes, slideList, add, downloadDraft, importDraft]) control.disabled = locked || busy;
    playback.disabled = locked || busy;
    for (const control of [interval, ...Object.values(cameraInputs)]) control.disabled = playbackFields.options === null;
    for (const control of [overview, tour, overviewTitle, overviewCaption]) control.disabled = playbackFields.overview === null;
    fields.disabled = locked || busy || selected < 0;
    const editing = sourceOrder !== null;
    loadExisting.disabled = locked || busy || typeof backend.renderSource !== "function";
    sourceChoice.disabled = editExisting.disabled = locked || busy || !sourceDocument?.targets.length || sourceDocument.source !== sourceEl.value;
    newComposition.disabled = locked || busy;
    duplicate.disabled = locked || busy || selected < 0 || spec.slides.length >= 64;
    remove.disabled = locked || busy || selected < 0 || (editing && spec.slides.length === 1);
    up.disabled = locked || busy || selected <= 0;
    down.disabled = locked || busy || selected < 0 || selected >= spec.slides.length - 1;
    add.disabled ||= spec.slides.length >= 64;
    importDraft.disabled ||= editing;
    validate.disabled = locked || busy || !spec.slides.length || (editing && !session.editingSource);
    apply.disabled = locked || busy || !prepared || prepared.source !== sourceEl.value;
    undo.disabled = locked || busy || !session.canUndo || session.source !== sourceEl.value;
    redo.disabled = locked || busy || !session.canRedo || session.source !== sourceEl.value;
    cancel.disabled = locked || (!busy && !prepared);
    revealEditor.hidden = reveal.value !== "groups";
    panelEl.setAttribute("aria-busy", String(busy));
  }
  function invalidate(message) {
    operation += 1; session.cancel(); prepared = null; busy = false;
    host.clearTimeout(deadline);
    if (cancelWait) { cancelWait(abortError()); cancelWait = null; }
    if (frameWait) { frameWait.reject(abortError()); frameWait = null; }
    frame?.remove(); frame = null; frameNonce = null; review.textContent = "";
    if (message) status.textContent = message;
    controls();
  }
  function changed(event) {
    dirty = true; invalidate("Draft changed. Validate again before applying.");
    if (event?.target === members) fillNodes();
    if ([reveal, groups, members].includes(event?.target)) fillReveal();
  }
  function fillReveal() {
    if (reveal.value !== "groups") return;
    step.replaceChildren(); suggestions.replaceChildren(); assign.disabled = true;
    let authored, membership;
    try {
      authored = JSON.parse(groups.value);
      validateRevealGroups(authored);
      membership = JSON.parse(members.value);
      if (!Array.isArray(membership)) return;
    } catch { return; }
    options(step, [["0", "Remove explicit reveal assignment"]]);
    for (const [index, group] of authored.entries()) {
      const preview = group.slice(0, 3).join(", ").slice(0, 80);
      options(step, [[String(index + 1), `Step ${index + 1} — ${preview}${group.length > 3 ? "…" : ""}`]]);
    }
    options(step, [[String(authored.length + 1), "New final step"]]);
    const current = authored.findIndex(group => group.includes(selector.value));
    step.value = String(current >= 0 ? current + 1 : authored.length + 1);
    const query = selector.value.toLowerCase();
    const offered = new Set();
    function suggest(id) {
      if (typeof id !== "string" || offered.has(id) || !id.toLowerCase().includes(query)) return;
      offered.add(id);
      make("option", "", suggestions).value = id;
    }
    for (const id of [...membership, ...authored.flat()]) {
      if (offered.size === 200) break;
      suggest(id);
    }
    for (const { id } of catalog) {
      if (offered.size === 200) break;
      suggest(id);
    }
    assign.disabled = !selector.value.trim();
  }
  function saveCurrent() {
    if (selected >= 0) {
      const entry = { ...spec.slides[selected], id: id.value, nodes: JSON.parse(members.value) };
      for (const [key, control] of [["title", title], ["caption", caption], ["notes", notes], ["fitMargin", margin], ["zoomMax", zoom]]) {
        if (control.value === String(entry[key] ?? "")) continue;
        if (control.value === "") delete entry[key];
        else entry[key] = control === margin || control === zoom ? Number(control.value) : control.value;
      }
      entry.edges = edges.value;
      if (reveal.value === "none") delete entry.reveal;
      else entry.reveal = reveal.value === "auto" ? "auto" : JSON.parse(groups.value);
      spec.slides[selected] = entry;
    }
    if (deckTitle.value !== (spec.title ?? "")) {
      if (deckTitle.value) spec.title = deckTitle.value; else delete spec.title;
    }
    function saveSetting(section, key, control, convert) {
      if (control.disabled) return;
      if (control.validity?.badInput) throw new Error(`Enter a valid number for ${key}.`);
      const stored = spec[section]?.[key];
      if (control.value === (cameraInputs[key] === control ? cameraInputText(stored) : String(stored ?? ""))) return;
      if (control.value === "") {
        if (spec[section]) {
          delete spec[section][key];
          if (!Object.keys(spec[section]).length) delete spec[section];
        }
      } else {
        (spec[section] ||= {})[key] = convert(control.value);
      }
    }
    for (const [key, input] of Object.entries(cameraInputs)) saveSetting("options", key, input, Number);
    saveSetting("options", "autoAdvanceMs", interval, Number);
    saveSetting("overview", "enabled", overview, value => value === "true");
    saveSetting("overview", "tour", tour, value => value === "true");
    saveSetting("overview", "title", overviewTitle, String);
    saveSetting("overview", "caption", overviewCaption, String);
  }
  function fillNodes() {
    picker.replaceChildren();
    let chosen;
    try { chosen = JSON.parse(members.value); if (!Array.isArray(chosen)) return; }
    catch { count.textContent = "Repair the selector JSON before using node checkboxes."; return; }
    const query = search.value.toLowerCase();
    let matches = 0;
    for (const [index, node] of catalog.entries()) {
      if (!`${node.id} ${node.label}`.toLowerCase().includes(query)) continue;
      matches += 1;
      if (matches > 200) continue;
      const label = make("label", "", picker); label.style.display = "block";
      const box = make("input", "", label); box.type = "checkbox"; box.checked = chosen.includes(node.id);
      box.dataset.nodeIndex = String(index);
      label.append(document.createTextNode(` ${node.id} — ${node.label}`));
    }
    count.textContent = `${chosen.length} explicit selectors. Showing ${Math.min(matches, 200)} of ${matches} matching choices; search to narrow.`;
  }
  function fill() {
    slideList.replaceChildren();
    for (const [index, slide] of spec.slides.entries()) {
      const option = make("option", `${index + 1}. ${slide.title || slide.id}`, slideList); option.value = String(index);
    }
    slideList.value = String(selected);
    const slide = spec.slides[selected];
    id.value = slide?.id || ""; title.value = slide?.title || ""; caption.value = slide?.caption || "";
    notes.value = slide?.notes || "";
    members.value = JSON.stringify(slide?.nodes || []);
    reveal.value = slide?.reveal === "auto" ? "auto" : Array.isArray(slide?.reveal) ? "groups" : "none";
    groups.value = JSON.stringify(Array.isArray(slide?.reveal) ? slide.reveal : []);
    edges.value = slide?.edges || "induced";
    margin.value = slide?.fitMargin ?? ""; zoom.value = slide?.zoomMax ?? "";
    deckTitle.value = spec.title || "";
    for (const [key, input] of Object.entries(cameraInputs)) input.value = cameraInputText(spec.options?.[key]);
    interval.value = spec.options?.autoAdvanceMs ?? "";
    overview.value = String(spec.overview?.enabled ?? "");
    tour.value = String(spec.overview?.tour ?? "");
    overviewTitle.value = spec.overview?.title ?? "";
    overviewCaption.value = spec.overview?.caption ?? "";
    selector.value = ""; fillReveal(); fillNodes(); controls();
  }
  function nextId() {
    let i = 1;
    while (usedIds.has(`slide-${i}`) || spec.slides.some(slide => slide.id === `slide-${i}`)) i++;
    return `slide-${i}`;
  }
  function addSelectedNodes(source, ids) {
    if (disposed || suspended || busy || source !== sourceEl.value || source !== session.source) {
      throw new Error("Wait for the current diagram and slide editor before adding nodes.");
    }
    if (sourceOrder !== null && !session.editingSource) throw new Error("Reload the edited directive before adding nodes.");
    validateDeckSelectors(ids, "Diagram selection");
    // These spellings have special meanings in the native resolver. A literal node
    // with either name cannot be transferred without silently expanding membership.
    if (ids.some(value => value === "*" || value.startsWith("subgraph:"))) {
      throw new Error("An author ID in this selection is reserved for a deck selector.");
    }
    const before = selected < 0 ? [] : JSON.parse(members.value);
    if (!Array.isArray(before)) throw new Error("Slide membership must be a JSON array.");
    if (before.length) validateDeckSelectors(before, "Slide membership");
    const merged = [...new Set([...before, ...ids])];
    if (before.includes("*") || merged.length === before.length) {
      status.textContent = "This slide already includes the selected nodes.";
      return;
    }
    validateDeckSelectors(merged, "Slide membership");
    saveCurrent();
    if (selected < 0) {
      spec.slides.push({ id: nextId(), nodes: merged });
      selected = spec.slides.length - 1;
      if (sourceOrder) sourceOrder.push(null);
    } else {
      spec.slides[selected].nodes = merged;
    }
    changed(); fill();
    status.textContent = `Added ${merged.length - before.length} selected nodes to “${spec.slides[selected].id}”. Validate the draft to preview it.`;
    slideList.focus();
  }
  function edit(fn) {
    try { saveCurrent(); fn(); changed(); fill(); }
    catch (error) { slideList.value = String(selected); status.textContent = `Draft not changed: ${error.message}`; }
  }
  async function execute(label, work) {
    if (disposed || suspended) return;
    invalidate();
    const version = operation, source = sourceEl.value;
    const live = () => !disposed && !suspended && version === operation && source === sourceEl.value;
    const check = () => { if (!live()) throw abortError(); };
    busy = true; controls(); status.textContent = label;
    const cancelled = new Promise((_resolve, reject) => { cancelWait = reject; });
    deadline = host.setTimeout(() => invalidate("Composition work timed out. Your source and draft were retained."), timeoutMs);
    try { await Promise.race([Promise.resolve().then(() => work(check, source)), cancelled]); }
    catch (error) {
      if (live()) {
        session.cancel(); prepared = null; frame?.remove(); frame = null;
        status.textContent = `Composition unavailable: ${error.message || error}`;
      }
    } finally {
      if (version === operation) {
        host.clearTimeout(deadline); cancelWait = null; frameWait = null; busy = false; controls();
      }
    }
  }
  async function loadCatalog() {
    return execute("Loading diagram nodes and subgraphs…", async (check, source) => {
      const result = await readCatalog(source);
      check();
      const ir = result.snapshot?.parsed?.ir;
      const nodes = deckNodeCatalog(result.svg, host.DOMParser);
      const groups = nodes.length ? deckGroupCatalog(ir) : [];
      // Reserved author IDs cannot address literal nodes in a native deck selector.
      catalog = [...groups, ...nodes.filter(node => node.id !== "*" && !node.id.startsWith("subgraph:"))];
      const slides = ir?.deck?.slides ?? (result.manifest == null ? [] : checkedDeck(result).manifest.slides);
      usedIds = new Set(slides.map(slide => slide.id));
      catalogStatus.textContent = `${nodes.length} addressable node IDs and ${groups.length} subgraphs loaded. Existing slides: ${usedIds.size}.`;
      fillNodes(); fillReveal();
      status.textContent = catalog.length ? "Select nodes or subgraphs. A subgraph includes the nodes in its nested groups." : "This diagram has no addressable node groups; deck composition may not be supported.";
    });
  }
  async function readExisting() {
    return execute("Reading existing slide directives from the engine…", async check => {
      if (session.source !== sourceEl.value) session.observeSource(sourceEl.value);
      const found = await session.loadDirectives(); check();
      sourceDocument = found;
      usedIds = new Set(found.slideIds);
      sourceChoice.replaceChildren();
      for (const [index, target] of found.targets.entries()) {
        const option = make("option", `Line ${target.line} — ${target.entries.length} slides`, sourceChoice);
        option.value = String(index);
      }
      status.textContent = found.targets.length ? "Choose the directive to edit. Other directives, settings and comments are retained."
        : "No editable slide directives found. Compose additional slides or edit the source directly.";
      if (found.unavailable.length) {
        status.textContent += " " + found.unavailable.map(item => `Line ${item.line}: ${item.reason}`).join(" ");
      }
    });
  }
  async function editSelectedDirective() {
    if (dirty && !host.confirm("Replace this unsaved draft with the selected source directive? Download the draft first if you need to keep it.")) return;
    const index = Number(sourceChoice.value), found = sourceDocument;
    return execute("Loading the selected directive's authored slides…", async check => {
      const loaded = await session.editDirective(found, index); check();
      spec = JSON.parse(JSON.stringify(loaded)); selected = 0;
      sourceOrder = spec.slides.map((_slide, origin) => origin);
      playbackFields = found.targets[index].playback;
      dirty = false; fill();
      status.textContent = `Editing ${spec.slides.length} existing slides from line ${found.targets[index].line}. ` +
        "Edit the slides and playback settings for this directive. Later directives can override these settings." +
        (Object.values(playbackFields).includes(null) ? " Edit unavailable playback fields directly in the source." : "");
    });
  }
  async function prepare() {
    try { saveCurrent(); }
    catch (error) { invalidate(`Repair draft JSON: ${error.message}`); return; }
    const json = JSON.stringify(spec);
    return execute("Resolving the draft presentation in the engine…", async (check, source) => {
      if (session.source !== source) session.observeSource(source);
      const candidate = await session.prepare(json, sourceOrder); check();
      const assets = await loadAssets(); check();
      const built = buildDeckHtml(candidate.deck, assets);
      frameNonce = built.nonce;
      frame = make("iframe", "", preview);
      frame.title = "Draft presentation preview — source not yet changed";
      frame.setAttribute("sandbox", "allow-scripts"); frame.setAttribute("allow", "fullscreen");
      frame.setAttribute("referrerpolicy", "no-referrer");
      frame.style.cssText = "width:100%;height:360px;border:1px solid #cbd5e1";
      const ready = new Promise((resolve, reject) => { frameWait = { nonce: built.nonce, resolve, reject }; });
      frame.srcdoc = built.html;
      await ready; check();
      const manifest = candidate.deck.manifest;
      review.textContent = manifest.slides.map((slide, index) =>
        `${index + 1}. ${slide.title} [${slide.id}] — ${slide.nodes.length} nodes, ${slide.maxStep} reveal steps\n` +
        slide.nodes.map(node => `  ${node.sourceId} (step ${node.step})`).join("\n")).join("\n\n");
      const timing = manifest.options.autoAdvanceMs;
      const summary = [timing ? `Autoplay every ${timing} ms` : "Manual advance"];
      if (manifest.overview) summary.push(manifest.overview.enabled
        ? (manifest.overview.tour ? "Overview with slide tour" : "Overview without tour") : "Overview disabled");
      const { fitMargin, zoomMax, dimOpacity } = manifest.options;
      summary.push(`Default camera margin ${Number(fitMargin.toFixed(2))}, maximum zoom ${Number(zoomMax.toFixed(2))}, dimmed opacity ${Number(dimOpacity.toFixed(2))}`);
      review.textContent += `\n\nResolved playback: ${summary.join(". ")}.`;
      const warnings = candidate.deck.warnings.map(warning => typeof warning === "string" ? warning : warning.message || "Deck warning");
      if (warnings.length) review.textContent += `\n\nEngine warnings:\n${warnings.join("\n")}`;
      prepared = candidate;
      frame.scrollIntoView({ block: "nearest", inline: "nearest" });
      status.textContent = `${spec.slides.length} ${candidate.editingSource ? "edited" : "draft"} slides resolved; ${candidate.existingSlides} other slides retained. Review the presentation${warnings.length ? " and warnings" : ""}, then Apply. Source is unchanged.`;
    });
  }
  function applyDraft() {
    try {
      if (disposed || suspended || busy || !prepared || prepared.source !== sourceEl.value) throw abortError();
      const updated = session.commit(prepared);
      invalidate(); dirty = false;
      if (updated === sourceEl.value) {
        status.textContent = "The reviewed slides already match the source.";
        return;
      }
      ownInput = true;
      try { sourceEl.value = updated; sourceEl.dispatchEvent(new host.Event("input", { bubbles: true })); }
      finally { ownInput = false; }
      if (sourceEl.value !== updated) { sourceChanged(true); return; }
      status.textContent = session.editingSource
        ? "Slide edits applied to the selected directive. You can revise them again or undo the exact source change."
        : "Composition applied to source. You can revise these draft slides again; only this composition's exact block will be replaced.";
      controls();
    } catch (error) { invalidate(`Apply refused: ${error.message}`); }
  }
  function restoreSource(direction) {
    try {
      if (disposed || suspended || busy || session.source !== sourceEl.value) throw abortError();
      const updated = direction === "undo" ? session.undo() : session.redo();
      sourceDocument = null; sourceChoice.replaceChildren();
      invalidate(); dirty = true;
      ownInput = true;
      try { sourceEl.value = updated; sourceEl.dispatchEvent(new host.Event("input", { bubbles: true })); }
      finally { ownInput = false; }
      if (sourceEl.value !== updated) { sourceChanged(true); return; }
      status.textContent = `Source ${direction === "undo" ? "application undone" : "application restored"}. ` +
        (sourceOrder !== null && !session.editingSource ? "Draft retained. Reload its directive to edit the restored source."
          : "Draft retained. Validate before applying more changes.");
      controls();
    } catch (error) { invalidate(`Source restore refused: ${error.message}`); }
  }
  function sourceChanged(force = false) {
    if (disposed || (ownInput && !force) || (!force && sourceEl.value === session.source)) return;
    invalidate();
    sourceDocument = null; sourceChoice.replaceChildren();
    catalog = []; usedIds.clear(); catalogStatus.textContent = "Source changed; reload node choices.";
    try {
      const retained = force ? (session.setSource(sourceEl.value), false) : session.observeSource(sourceEl.value);
      status.textContent = sourceOrder !== null
        ? "Source changed. Draft retained, but its directive ranges are no longer current. Reload the existing directive before editing it again."
        : retained
        ? "Diagram source changed. Draft retained and its unchanged source block is still editable. Reload nodes and validate again."
        : "The source or document changed. Draft retained, but its old source block is no longer editable here. Revalidate as a new composition; existing IDs must be unique.";
    } catch (error) { status.textContent = error.message; }
    fillNodes();
    controls();
  }
  function download(file) {
    if (saveFile) return saveFile(file);
    const url = host.URL.createObjectURL(new host.Blob([file.text], { type: file.mime }));
    const link = make("a", "", document.body); link.href = url; link.download = file.filename;
    try { link.click(); } finally {
      link.remove(); urls.set(url, host.setTimeout(() => { host.URL.revokeObjectURL(url); urls.delete(url); }, 1000));
    }
  }
  listen(host, "message", event => {
    if (!frameNonce || event.source !== frame?.contentWindow || event.data?.token !== frameNonce) return;
    if (event.data.kind === "fm-deck-ready") frameWait?.resolve();
    else if (event.data.kind === "fm-deck-error") invalidate(`Draft presentation failed: ${event.data.reason || "Runtime error"}. Source and draft retained.`);
  });
  listen(host, "beforeunload", event => { if (dirty) { event.preventDefault(); event.returnValue = ""; } });
  listen(sourceEl, "input", () => sourceChanged());
  for (const control of [deckTitle, interval, ...Object.values(cameraInputs), overviewTitle, overviewCaption, id, title, caption, notes, members, groups, margin, zoom]) listen(control, "input", changed);
  for (const control of [overview, tour, reveal, edges]) listen(control, "change", changed);
  listen(search, "input", fillNodes);
  listen(selector, "input", fillReveal);
  listen(assign, "click", () => edit(() => {
    const slide = spec.slides[selected];
    slide.reveal = assignRevealStep(slide.reveal, selector.value, Number(step.value));
  }));
  listen(picker, "change", event => {
    if (event.target.dataset.nodeIndex === undefined) return;
    const node = catalog[Number(event.target.dataset.nodeIndex)];
    if (!node) return;
    edit(() => {
      const entry = spec.slides[selected];
      entry.nodes = event.target.checked ? [...new Set([...entry.nodes, node.id])] : entry.nodes.filter(id => id !== node.id);
    });
  });
  listen(slideList, "change", () => { const index = Number(slideList.value); edit(() => { selected = index; }); });
  listen(loadExisting, "click", () => { void readExisting(); });
  listen(editExisting, "click", () => { void editSelectedDirective(); });
  listen(newComposition, "click", () => {
    if (dirty && !host.confirm("Start an empty composition and discard this unsaved draft? The source is unchanged.")) return;
    invalidate();
    if (session.source === sourceEl.value) session.startComposition(); else session.setSource(sourceEl.value);
    sourceDocument = null; sourceOrder = null; playbackFields = {};
    sourceChoice.replaceChildren(); spec = { slides: [] }; selected = -1; dirty = false; fill();
    status.textContent = "New composition. Existing source directives remain unchanged.";
  });
  listen(add, "click", () => edit(() => {
    spec.slides.push({ id: nextId(), nodes: [] });
    if (sourceOrder) sourceOrder.push(null);
    selected = spec.slides.length - 1;
  }));
  listen(duplicate, "click", () => edit(() => {
    spec.slides.splice(selected + 1, 0, { ...JSON.parse(JSON.stringify(spec.slides[selected])), id: nextId() });
    if (sourceOrder) {
      const origin = sourceOrder[selected];
      sourceOrder.splice(selected + 1, 0, typeof origin === "number" ? { copyOf: origin } : origin && { ...origin });
    }
    selected++;
  }));
  listen(remove, "click", () => edit(() => {
    spec.slides.splice(selected, 1);
    if (sourceOrder) sourceOrder.splice(selected, 1);
    selected = Math.min(selected, spec.slides.length - 1);
  }));
  for (const [control, delta] of [[up, -1], [down, 1]]) listen(control, "click", () => edit(() => {
    const next = selected + delta;
    [spec.slides[selected], spec.slides[next]] = [spec.slides[next], spec.slides[selected]];
    if (sourceOrder) [sourceOrder[selected], sourceOrder[next]] = [sourceOrder[next], sourceOrder[selected]];
    selected = next;
  }));
  listen(all, "click", () => edit(() => { spec.slides[selected].nodes = ["*"]; }));
  listen(loadNodes, "click", () => { void loadCatalog(); });
  listen(validate, "click", () => { void prepare(); });
  listen(apply, "click", applyDraft);
  listen(cancel, "click", () => invalidate("Review cancelled. Source and draft retained."));
  listen(undo, "click", () => restoreSource("undo"));
  listen(redo, "click", () => restoreSource("redo"));
  listen(downloadDraft, "click", async () => {
    try { saveCurrent(); const json = JSON.stringify(deckDraft(JSON.stringify(spec)), null, 2);
      await download({ text: json + "\n", filename: "diagram-composition.json", mime: "application/json;charset=utf-8" });
    } catch (error) { if (!disposed) status.textContent = `Draft download failed: ${error.message}`; }
  });
  listen(importDraft, "change", () => {
    const file = importDraft.files?.[0]; importDraft.value = "";
    if (!file) return;
    void execute("Reading composition JSON…", async check => {
      if (file.size > MAX_DECK_BLOCK) throw new Error("Composition JSON exceeds 32 KiB.");
      const bytes = await file.arrayBuffer(); check();
      if (bytes.byteLength !== file.size || bytes.byteLength > MAX_DECK_BLOCK) throw new Error("Composition file size changed.");
      const imported = deckDraft(new host.TextDecoder("utf-8", { fatal: true }).decode(bytes));
      spec = JSON.parse(JSON.stringify(imported)); selected = 0; dirty = true; fill();
      status.textContent = "Composition JSON loaded into the draft. Validate it before changing source.";
    });
  });
  fill();
  return { prepare, apply: applyDraft, addSelectedNodes, loadCatalog, readExisting, editSelectedDirective, sourceChanged,
    suspend() { suspended = true; invalidate("Draft retained while the presentation panel is closed."); },
    resume() { if (!disposed) { suspended = false; sourceChanged(); controls(); } },
    dispose() {
      if (disposed) return;
      disposed = true; invalidate(); session.dispose(); backend.dispose();
      for (const remove of listeners) remove();
      for (const [url, timer] of urls) { host.clearTimeout(timer); host.URL.revokeObjectURL(url); }
      urls.clear();
    },
  };
}

/** An opt-in live deck preview. Hosts call sourceChanged for programmatic edits as well as
 * typing. Closing the panel destroys the iframe and cancels work; reopening reuses no stale
 * presentation. Browser I/O is injectable for tests, never a second rendering implementation. */
export function mountDeckEditor({ sourceEl, panelEl, loadModule, workerOptions = {},
  loadAssets = createDeckAssetLoader(), saveFile, previewTimeoutMs = 10000 }) {
  if (!Number.isSafeInteger(previewTimeoutMs) || previewTimeoutMs <= 0) throw new Error("Invalid deck preview timeout.");
  const document = panelEl.ownerDocument;
  const host = document.defaultView;
  const backend = createSourceEditorBackend({ loadModule, ...workerOptions });
  let revision = 0;
  let disposed = false;
  let active = true;
  let observedSource = sourceEl.value;
  let timer;
  let frame;
  let waiting;
  let artifact;
  let composer = null;
  const downloads = new Map();
  const listeners = [];
  function listen(element, event, handler) {
    element.addEventListener(event, handler);
    listeners.push(() => element.removeEventListener(event, handler));
  }
  function make(tag, text, id) {
    const element = document.createElement(tag);
    element.textContent = text;
    if (id) element.id = id;
    panelEl.append(element);
    return element;
  }
  make("h2", "Graph deck");
  make("p", "Compose slides visually or author a %%{deck: …}%% directive. Preview the presentation, then save one playable HTML file. External resources are blocked; embed images as data URIs.");
  const example = make("details", "");
  const exampleTitle = document.createElement("summary");
  exampleTitle.textContent = "Deck directive example (replace a, b, c with your node IDs)";
  const exampleSource = document.createElement("pre");
  exampleSource.textContent = "%%{deck: {\n  title: 'My presentation',\n  slides: [\n    {id: 'start', title: 'Start', nodes: ['a', 'b'], reveal: [['b']]},\n    {id: 'next', title: 'Next', nodes: ['b', 'c']}\n  ]\n}}%%";
  example.append(exampleTitle, exampleSource);
  const composition = make("details", "", "deck-editor-composition");
  const compositionTitle = document.createElement("summary");
  compositionTitle.textContent = "Compose slides visually";
  const compositionPanel = document.createElement("section");
  compositionPanel.setAttribute("aria-label", "Presentation composition");
  compositionPanel.style.cssText = "max-height:75vh;overflow:auto;padding:8px";
  composition.append(compositionTitle, compositionPanel);
  function ensureComposer() {
    if (!composer) {
      // Do not compete with the live presentation's worker or allocate another WASM instance
      // merely to show the form. The composer owns its worker after the first explicit load.
      let authorBackend = null;
      const getBackend = () => (authorBackend ||= createSourceEditorBackend({ loadModule, ...workerOptions }));
      composer = mountDeckComposer({ sourceEl, panelEl: compositionPanel, loadAssets, saveFile,
        readCatalog: source => readDeckCatalog(getBackend(), source),
        backend: {
          renderDeck: source => getBackend().renderDeck(source),
          renderSource: source => getBackend().renderSource(source),
          cancel() { authorBackend?.cancel(); },
          dispose() { authorBackend?.dispose(); },
        },
      });
    }
    return composer;
  }
  listen(composition, "toggle", () => {
    if (disposed) return;
    if (composition.open && active) ensureComposer().resume(); else composer?.suspend();
  });
  const refresh = make("button", "Refresh presentation", "deck-editor-refresh");
  const saveHtml = make("button", "Save presentation (.html)", "deck-editor-save-html");
  const saveManifest = make("button", "Save manifest (.json)", "deck-editor-save-manifest");
  const close = make("button", "Close presentation", "deck-editor-close");
  for (const button of [refresh, saveHtml, saveManifest, close]) button.type = "button";
  const automaticLabel = make("label", " Refresh while typing ");
  const automatic = document.createElement("input");
  automatic.type = "checkbox";
  automatic.checked = true;
  automaticLabel.prepend(automatic);
  const status = make("p", "", "deck-editor-status");
  status.setAttribute("role", "status");
  const preview = make("div", "", "deck-editor-preview");
  function sync() {
    const current = !disposed && artifact?.source === sourceEl.value;
    saveHtml.disabled = !current;
    saveManifest.disabled = !current;
    refresh.disabled = disposed;
  }
  function invalidate() {
    revision += 1;
    backend.cancel();
    host.clearTimeout(timer);
    if (waiting) { waiting.reject(abortError()); waiting = null; }
    frame?.remove();
    frame = null;
    artifact = null;
    preview.setAttribute("aria-busy", "false");
    sync();
  }
  function requireCurrent() {
    if (disposed || !artifact || artifact.source !== sourceEl.value) throw new Error("Render the current source before exporting its presentation.");
    return artifact;
  }
  function exportHtml() { return { text: requireCurrent().html, filename: "diagram-deck.html", mime: "text/html;charset=utf-8" }; }
  function exportManifest() { return { text: deckJson(requireCurrent().manifest), filename: "diagram-deck.json", mime: "application/json;charset=utf-8" }; }
  function download(file) {
    const url = host.URL.createObjectURL(new host.Blob([file.text], { type: file.mime }));
    const link = document.createElement("a");
    link.href = url;
    link.download = file.filename;
    document.body.append(link);
    try { link.click(); }
    finally {
      link.remove();
      downloads.set(url, host.setTimeout(() => { host.URL.revokeObjectURL(url); downloads.delete(url); }, 1000));
    }
  }
  listen(host, "message", (event) => {
    const token = waiting?.nonce ?? artifact?.nonce;
    if (!token || event.source !== frame?.contentWindow || event.data?.token !== token) return;
    if (waiting && event.data.kind === "fm-deck-ready") { waiting.resolve(); waiting = null; }
    else if (event.data.kind === "fm-deck-error") {
      const error = new Error(event.data.reason || "Deck runtime failed.");
      if (waiting) { waiting.reject(error); waiting = null; }
      else { invalidate(); status.textContent = `Presentation unavailable: ${error.message}`; }
    }
  });
  async function render() {
    if (disposed || !active) return;
    invalidate();
    const version = revision;
    const source = sourceEl.value;
    observedSource = source;
    const live = () => !disposed && active && version === revision && source === sourceEl.value;
    preview.setAttribute("aria-busy", "true");
    status.textContent = `Building presentation — ${backend.target}…`;
    let deadline;
    try {
      const result = await backend.renderDeck(source);
      if (!live()) return;
      const warningText = (result.warnings || []).map((warning) => typeof warning === "string" ? warning : warning.message || "Deck warning").join(" ");
      if (result.manifest == null) {
        status.textContent = `No presentation resolved. Add a deck directive for a supported diagram family. ${warningText}`;
        return;
      }
      const deck = checkedDeck(result);
      checkDeckElements(deck, host.DOMParser);
      const assets = await loadAssets();
      if (!live()) return;
      const built = buildDeckHtml(deck, assets);
      frame = document.createElement("iframe");
      frame.title = "Graph deck presentation preview";
      frame.setAttribute("sandbox", "allow-scripts");
      frame.setAttribute("allow", "fullscreen");
      frame.setAttribute("referrerpolicy", "no-referrer");
      frame.style.cssText = "width:100%;height:420px;border:1px solid #cbd5e1";
      const ready = new Promise((resolve, reject) => {
        const pending = { resolve, reject, nonce: built.nonce };
        waiting = pending;
        deadline = host.setTimeout(() => {
          if (waiting === pending) { waiting.reject(new Error("Presentation did not initialize. Check the runtime assets and content security policy.")); waiting = null; }
        }, previewTimeoutMs);
      });
      frame.srcdoc = built.html;
      preview.append(frame);
      await ready;
      if (!live()) return;
      artifact = { source, ...built };
      status.textContent = `${deck.manifest.slides.length} slides ready — ${backend.target}. ${warningText}` +
        (backend.fallbackReason ? ` Worker unavailable: ${backend.fallbackReason}` : "");
      sync();
    } catch (error) {
      if (live()) {
        frame?.remove(); frame = null;
        status.textContent = `Presentation unavailable: ${error.message || error}`;
      }
    } finally {
      host.clearTimeout(deadline);
      if (live()) preview.setAttribute("aria-busy", "false");
    }
  }
  function sourceChanged(force = false) {
    if (disposed) return;
    composer?.sourceChanged(force);
    if (!force && observedSource === sourceEl.value) return;
    observedSource = sourceEl.value;
    invalidate();
    status.textContent = "Source changed. Refresh the presentation to preview or export this revision.";
    if (active && automatic.checked) timer = host.setTimeout(() => { void render(); }, 350);
  }
  listen(sourceEl, "input", () => sourceChanged());
  listen(refresh, "click", () => { void render(); });
  listen(automatic, "change", () => {
    host.clearTimeout(timer);
    if (automatic.checked && !artifact) void render();
  });
  listen(close, "click", () => { active = false; composer?.suspend(); invalidate(); panelEl.hidden = true; });
  for (const [button, exportFile] of [[saveHtml, exportHtml], [saveManifest, exportManifest]]) {
    listen(button, "click", async () => {
      try { await (saveFile || download)(exportFile()); }
      catch (error) { if (!disposed) status.textContent = `Save failed: ${error.message || error}`; }
    });
  }
  panelEl.hidden = false;
  sync();
  return {
    render, sourceChanged, exportHtml, exportManifest,
    addSelectedNodes(source, ids) {
      if (disposed || source !== sourceEl.value) throw abortError();
      active = true; panelEl.hidden = false; composition.open = true;
      const editor = ensureComposer();
      editor.resume();
      editor.addSelectedNodes(source, ids);
    },
    documentChanged() { sourceChanged(true); },
    open() { if (!disposed) { active = true; panelEl.hidden = false; if (composition.open) composer?.resume(); return render(); } },
    dispose() {
      if (disposed) return;
      disposed = true; invalidate(); composer?.dispose(); backend.dispose();
      for (const remove of listeners) remove();
      for (const [url, timeout] of downloads) { host.clearTimeout(timeout); host.URL.revokeObjectURL(url); }
      downloads.clear();
    },
  };
}
