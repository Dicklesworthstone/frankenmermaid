'use strict';
// Composition/session fixtures plus existing-source tests against the shipped native WASM.
// Only the unused browser-backend import is replaced. Fixture tests do not prove parsing;
// the existing-directive section explicitly invokes parseLens and renderDeck from pkg/.
const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const code = fs.readFileSync(path.join(__dirname, 'fm-deck-editor.js'), 'utf8');
const specifier = 'import { createSourceEditorBackend } from "./fm-source-editor.js";';
assert.equal(code.split(specifier).length, 2);
const modulePromise = import('data:text/javascript;base64,' + Buffer.from(code.replace(specifier,
  'const createSourceEditorBackend = () => { throw Error("unused browser fixture"); };')).toString('base64'));
const draft = (changes = {}) => JSON.stringify({ slides: [{ id: 'intro', title: 'Introduction', nodes: ['a', 'b'], ...changes }] });
const rect = { x: 0, y: 0, width: 100, height: 80 };
function slide(id = 'intro', overrides = {}) {
  return { id, title: id === 'intro' ? 'Introduction' : id, bounds: { ...rect }, fitMargin: 150, zoomMax: 1.4,
    nodes: [{ sourceId: 'a', elementId: 'fm-node-a-0', step: 0 }, { sourceId: 'b', elementId: 'fm-node-b-1', step: 0 }],
    maxStep: 0, ...overrides };
}
function result(slides = [slide()]) {
  return { svg: '<svg xmlns="http://www.w3.org/2000/svg"><g id="fm-node-a-0"/><g id="fm-node-b-1"/></svg>',
    warnings: [], manifest: slides === null ? null : { schemaVersion: '1.1.0', viewBox: { ...rect },
      options: { fitMargin: 150, zoomMax: 1.4, dimOpacity: .07, autoAdvanceMs: 0 }, slides } };
}
const tick = () => new Promise(resolve => setImmediate(resolve));
const deferred = () => { let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve }; };
async function session({ source = 'flowchart LR\n a --> b', before = result(null), after = result(), render, check } = {}) {
  const { DeckAuthoringSession } = await modulePromise;
  const calls = [], validations = [];
  let cancels = 0;
  const s = new DeckAuthoringSession({ renderDeck: async input => { calls.push(input); return render ? render(input, calls.length) : calls.length % 2 ? before : after; },
    cancelRender: () => { cancels++; }, checkElements: check || (deck => { validations.push(deck); }) });
  s.setSource(source);
  return { s, calls, validations, cancels: () => cancels };
}

test('draft supports selector groups, reveal, edge policies, tips and complete presentation options', async () => {
  const { deckDraft } = await modulePromise;
  const spec = { title: 'Architecture 雪', options: { fitMargin: 100, zoomMax: 2, dimOpacity: .1, autoAdvanceMs: 3000 },
    tips: { a: 'Go here' }, overview: { enabled: true, tour: false, title: 'All', caption: 'Overview' },
    slides: [{ id: 'intro', nodes: ['a', 'subgraph:storage', '*'], reveal: [['a'], ['subgraph:storage']], edges: 'touching', fitMargin: 0, zoomMax: 3 }] };
  const parsed = deckDraft(JSON.stringify(spec));
  assert.deepEqual(parsed, spec);
  assert.ok(Object.isFrozen(parsed.slides[0].reveal[0]));
});

test('speaker notes retain line breaks and Unicode and require a note-aware render before Apply', async () => {
  const notes = 'Ask why.\nPause for 雪 😀 </script>';
  const h = await session({ after: result([slide('intro', { notes })]) });
  const prepared = await h.s.prepare(draft({ notes }));
  const updated = h.s.commit(prepared);
  assert.ok(updated.includes(JSON.stringify(notes).slice(1, -1)));
  assert.equal(prepared.deck.manifest.slides[0].notes, notes);
  const stale = await session();
  await assert.rejects(stale.s.prepare(draft({ notes })));
  assert.equal(stale.s.source, 'flowchart LR\n a --> b');
});

test('source append preserves BOM, mixed line endings, JSON5 comments and every existing byte', async () => {
  const { appendDeckDraft } = await modulePromise;
  const source = '\uFEFF---\r\ntitle: Existing\r\n---\r\n%%{deck: {slides: [], /* keep */}}%%\nflowchart LR\r\n a["}%%"] --> b';
  const plan = appendDeckDraft(source, draft());
  assert.equal(plan.source, source);
  assert.equal(plan.updatedSource.slice(0, source.length), source);
  assert.equal(plan.updatedSource.slice(source.length), '\r\n' + plan.block);
  assert.ok(plan.block.endsWith('\r\n'));
  assert.equal(plan.block.split('\r\n').length, 2);
});

test('caption and identifier delimiter text cannot escape an authored directive', async () => {
  const { appendDeckDraft } = await modulePromise;
  const caption = 'quote " backslash \\ }%%\n%%{init: {}}%%\u2028雪';
  const plan = appendDeckDraft('flowchart TD\n a', draft({ caption, nodes: ['a}%%'] }));
  assert.equal(plan.block.match(/}\%\%/g).length, 1);
  assert.equal(plan.block.split('\n').length, 2);
  const decoded = JSON.parse(plan.block.slice('%%{deck: '.length, plan.block.lastIndexOf('}%%')));
  assert.equal(decoded.slides[0].caption, caption);
  assert.deepEqual(decoded.slides[0].nodes, ['a}%%']);
});

test('bounded draft rejects malformed or silently lossy schema inputs', async () => {
  const { deckDraft } = await modulePromise;
  for (const input of ['null', '[]', '{}', '{"slides":[]}', '{"slides":[],"__proto__":{}}',
    draft({ nodes: [] }), draft({ nodes: ['a', 'a'] }), draft({ id: '' }), draft({ nodes: ['\ud800'] }),
    draft({ edges: 'all' }), draft({ reveal: 'random' }), draft({ reveal: [['a'], ['a']] }),
    draft({ reveal: [[]] }), draft({ title: '😀'.repeat(513) }), draft({ fitMargin: -1 }),
    draft({ zoomMax: 0 }), draft({ typo: true }), '{"options":{"zoomMax":1e999},"slides":[{"id":"s","nodes":["a"]}]}']) {
    assert.throws(() => deckDraft(input), Error, input.slice(0, 90));
  }
  assert.throws(() => deckDraft(JSON.stringify({ slides: [JSON.parse(draft()).slides[0], JSON.parse(draft()).slides[0]] })), /unique/);
});

test('limits count UTF-8 bytes after escaping and permit exactly 64 short slides', async () => {
  const { appendDeckDraft, deckDraft } = await modulePromise;
  const slides = Array.from({ length: 64 }, (_, i) => ({ id: `s${i}`, nodes: ['a'] }));
  assert.equal(deckDraft(JSON.stringify({ slides })).slides.length, 64);
  assert.throws(() => deckDraft(JSON.stringify({ slides: [...slides, { id: 'more', nodes: ['a'] }] })), /1–64/);
  const large = JSON.stringify({ slides: Array.from({ length: 30 }, (_, i) => ({ id: `s${i}`, nodes: ['a'], caption: '雪'.repeat(512) })) });
  assert.ok(large.length < 32768);
  assert.throws(() => appendDeckDraft('a', large), /32 KiB/);
  assert.throws(() => appendDeckDraft('x'.repeat(8 * 1024 * 1024), draft()), /Updated source/);
});

test('prepare resolves the exact base and candidate without changing authoritative source', async () => {
  const h = await session();
  const prepared = await h.s.prepare(draft());
  assert.deepEqual(h.calls, [prepared.source, prepared.updatedSource]);
  assert.equal(h.s.source, prepared.source);
  assert.equal(h.validations.length, 1);
  assert.equal(prepared.existingSlides, 0);
  assert.ok(Object.isFrozen(prepared.deck.manifest.slides[0].nodes));
});

test('commit is an identity-bound single-use token and never accepts a forged preview', async () => {
  const h = await session();
  const prepared = await h.s.prepare(draft());
  assert.throws(() => h.s.commit({ ...prepared }), { name: 'AbortError' });
  assert.equal(h.s.commit(prepared), prepared.updatedSource);
  assert.equal(h.s.source, prepared.updatedSource);
  assert.equal(h.s.ownsComposition, true);
  assert.throws(() => h.s.commit(prepared), { name: 'AbortError' });
});

test('revising a committed composition replaces only its owned suffix rather than appending duplicates', async () => {
  const h = await session();
  const first = await h.s.prepare(draft());
  h.s.commit(first);
  const second = await h.s.prepare(draft());
  assert.equal(second.source, first.updatedSource);
  assert.equal(second.updatedSource, first.updatedSource);
  assert.equal(h.calls[2], first.source);
  assert.equal(second.updatedSource.match(/%%\{deck:/g).length, 1);
});

test('external source replacement clears suffix ownership and revokes an old review even for equal text', async () => {
  const h = await session();
  const prepared = await h.s.prepare(draft());
  h.s.setSource(h.s.source);
  assert.throws(() => h.s.commit(prepared), { name: 'AbortError' });
  assert.equal(h.s.ownsComposition, false);
  const fresh = await h.s.prepare(draft());
  h.s.commit(fresh);
  h.s.setSource(h.s.source);
  assert.equal(h.s.ownsComposition, false);
});

test('invalid external text revokes a prepared review before rejecting the new source', async () => {
  const h = await session();
  const prepared = await h.s.prepare(draft());
  assert.throws(() => h.s.setSource('\ud800'), /surrogate/);
  assert.throws(() => h.s.commit(prepared), { name: 'AbortError' });
});

test('existing slides are retained in order and new IDs cannot alias an existing slide', async () => {
  const before = result([slide('old')]);
  const h = await session({ before, after: result([slide('old'), slide()]) });
  const prepared = await h.s.prepare(draft());
  assert.equal(prepared.existingSlides, 1);
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.id), ['old', 'intro']);
  const collision = await session({ before: result([slide()]) });
  await assert.rejects(collision.s.prepare(draft()), /already used/);
  assert.equal(collision.calls.length, 1);
});

test('existing presentation capacity is checked before rendering a truncated candidate', async () => {
  const h = await session({ before: result(Array.from({ length: 64 }, (_, i) => slide(`s${i}`))) });
  await assert.rejects(h.s.prepare(draft()), /exceeds 64/);
  assert.equal(h.calls.length, 1);
});

test('dropped, reordered, renamed, empty and text-truncated slides cannot authorize source changes', async () => {
  for (const after of [result([]), result([slide('renamed')]), result([slide('intro', { nodes: [] })]),
    result([slide('intro', { title: 'truncated' })]), result([slide('intro', { caption: 'unexpected' })]),
    result([slide('intro', { nodes: [slide().nodes[0]] })])]) {
    const h = await session({ after });
    await assert.rejects(h.s.prepare(draft()));
    assert.equal(h.s.source, 'flowchart LR\n a --> b');
  }
  const h = await session({ before: result([slide('old')]), after: result([slide(), slide('old')]) });
  await assert.rejects(h.s.prepare(draft()), /order/);
});

test('manual reveals are checked against actual member steps, not recomputed graph ranks', async () => {
  const actual = slide('intro', { nodes: [slide().nodes[0], { ...slide().nodes[1], step: 1 }], maxStep: 1 });
  const good = await session({ after: result([actual]) });
  assert.equal((await good.s.prepare(draft({ reveal: [['b']] }))).deck.manifest.slides[0].maxStep, 1);
  const bad = await session();
  await assert.rejects(bad.s.prepare(draft({ reveal: [['b']] })), /reveal 'b'/);
});

test('no-reveal and no-edge requests are not silently changed by the engine', async () => {
  const h = await session({ after: result([slide('intro', { maxStep: 1 })]) });
  await assert.rejects(h.s.prepare(draft()), /unexpected reveal/);
  const edges = await session({ after: result([slide('intro', { edges: [{ elementId: 'edge', step: 0 }] })]) });
  await assert.rejects(edges.s.prepare(draft({ edges: 'none' })), /still contains edges/);
});

test('engine-owned group expansion and auto reveal remain in the review with warnings', async () => {
  const after = result([slide('intro', { maxStep: 2 })]);
  after.warnings = [{ message: 'a warning to review', severity: 'Warning' }];
  const h = await session({ after });
  const reviewed = await h.s.prepare(draft({ nodes: ['subgraph:storage', '*'], reveal: 'auto' }));
  assert.equal(reviewed.deck.manifest.slides[0].maxStep, 2);
  assert.deepEqual(reviewed.deck.warnings, after.warnings);
  after.warnings[0].message = 'transport mutation';
  after.manifest.slides[0].nodes[0].sourceId = 'changed';
  assert.equal(reviewed.deck.warnings[0].message, 'a warning to review');
  assert.equal(reviewed.deck.manifest.slides[0].nodes[0].sourceId, 'a');
});

test('unsupported family or malformed engine response cannot produce a review', async () => {
  for (const after of [result(null), null, {}, { svg: '', warnings: 'wrong' }]) {
    const h = await session({ after });
    await assert.rejects(h.s.prepare(draft()));
  }
  const h = await session({ before: {} });
  await assert.rejects(h.s.prepare(draft()), /Invalid original/);
  assert.equal(h.calls.length, 1);
});

test('failed SVG-element validation prevents a commit and preserves source', async () => {
  const h = await session({ check: () => { throw new Error('missing actual SVG element'); } });
  await assert.rejects(h.s.prepare(draft()), /missing actual/);
  assert.equal(h.s.ownsComposition, false);
});

test('typing during the base render cancels before the candidate can enter the engine', async () => {
  const gate = deferred();
  const h = await session({ render: () => gate.promise });
  const pending = h.s.prepare(draft());
  h.s.setSource('new source');
  gate.resolve(result(null));
  await assert.rejects(pending, { name: 'AbortError' });
  assert.equal(h.calls.length, 1);
});

test('cancellation after candidate rendering or during asynchronous SVG checking revokes publication', async () => {
  for (const at of ['render', 'check']) {
    const gate = deferred();
    const h = await session({ render: (_s, n) => n === 1 ? result(null) : at === 'render' ? gate.promise : result(),
      check: () => at === 'check' ? gate.promise : undefined });
    const pending = h.s.prepare(draft());
    await tick();
    h.s.cancel();
    gate.resolve(result());
    await assert.rejects(pending, { name: 'AbortError' });
  }
});

test('superseded review cannot replace the newer request and its immutable source', async () => {
  const gate = deferred();
  const h = await session({ render: (_s, n) => n === 1 ? gate.promise : n === 2 ? result(null) : result() });
  const old = h.s.prepare(draft());
  const fresh = await h.s.prepare(draft());
  gate.resolve(result(null));
  await assert.rejects(old, { name: 'AbortError' });
  assert.equal(h.s.commit(fresh), fresh.updatedSource);
});

test('disposal cancels pending work and permanently revokes all edit methods', async () => {
  const gate = deferred(), h = await session({ render: () => gate.promise });
  const pending = h.s.prepare(draft());
  h.s.dispose(); h.s.dispose();
  gate.resolve(result(null));
  await assert.rejects(pending, { name: 'AbortError' });
  await assert.rejects(h.s.prepare(draft()), { name: 'AbortError' });
  assert.throws(() => h.s.setSource('x'), { name: 'AbortError' });
  assert.throws(() => h.s.commit({}), { name: 'AbortError' });
});

test('editing diagram text retains only the exact known composition suffix', async () => {
  const h = await session();
  const first = await h.s.prepare(draft());
  h.s.commit(first);
  const updated = '%% added diagram comment\n' + first.updatedSource;
  assert.equal(h.s.observeSource(updated), true);
  assert.equal(h.s.ownsComposition, true);
  assert.equal(h.s.canUndo, false);
  const next = await h.s.prepare(draft());
  assert.equal(h.calls[2], '%% added diagram comment\n' + first.source);
  assert.equal(next.updatedSource, updated);
  assert.equal(h.s.commit(next), updated);
});

test('editing or moving the authored suffix loses ownership rather than overwriting user edits', async () => {
  for (const change of [source => source.replace('Introduction', 'Hand edited'), source => source + '\n%% another directive']) {
    const h = await session();
    const first = await h.s.prepare(draft());
    h.s.commit(first);
    const source = change(first.updatedSource);
    assert.equal(h.s.observeSource(source), false);
    assert.equal(h.s.source, source);
    assert.equal(h.s.ownsComposition, false);
  }
});

test('undo and redo restore exact source and revoke pending reviews without losing the owned base', async () => {
  const h = await session();
  const first = await h.s.prepare(draft());
  assert.equal(h.s.canUndo, false);
  h.s.commit(first);
  assert.equal(h.s.canUndo, true);
  assert.equal(h.s.undo(), first.source);
  assert.equal(h.s.canRedo, true);
  assert.equal(h.s.ownsComposition, false);
  const prepared = await h.s.prepare(draft());
  assert.equal(h.s.redo(), first.updatedSource);
  assert.throws(() => h.s.commit(prepared), { name: 'AbortError' });
  assert.equal(h.s.ownsComposition, true);
  const next = await h.s.prepare(draft());
  assert.equal(next.updatedSource, first.updatedSource);
});

test('playback fields read authored values, patch nested JSON5 and preserve sibling settings and source', async () => {
  const { deckSourceDocument, deckSourceDraft, planDeckSourceEdit } = await modulePromise;
  const prefix = 'flowchart LR\r\n a\r\n';
  const raw = "%%{deck:{slides:[{id:'s', nodes:['a']}], options:{autoAdvanceMs:3e3, /*camera*/ zoomMax:2, extra:47}," +
    " overview:{enabled:false,tour:true, title:'Map', custom:'keep'}}}%%";
  const suffix = '\r\n%% trailing text';
  const target = deckSourceDocument(prefix + raw + suffix, { parsed: { format_complement: { directives: [
    { text: raw, textRange: { startByte: prefix.length, endByte: prefix.length + raw.length } },
  ] } } });
  const snapshot = { parsed: { warnings: [], ir: { deck: { slides: [{ id: 's', nodes: ['a'] }],
    options: { auto_advance_ms: 3000, zoom_max: 2 }, overview: { enabled: false, tour: true, title: 'Map', caption: '' } } } } };
  const original = deckSourceDraft(target.targets[0], snapshot);
  assert.deepEqual(original.options, { autoAdvanceMs: 3000, zoomMax: 2 });
  assert.deepEqual(original.overview, { enabled: false, tour: true, title: 'Map' });
  assert.equal(planDeckSourceEdit(target, 0, original, JSON.stringify(original), [0]).updatedSource, prefix + raw + suffix);
  const changed = { ...original, options: { ...original.options, autoAdvanceMs: 0 }, overview: { enabled: true, tour: false, caption: 'Map }%% 雪' } };
  const edited = planDeckSourceEdit(target, 0, original, JSON.stringify(changed), [0]).updatedSource;
  for (const text of [prefix, suffix, "nodes:['a']", 'autoAdvanceMs:0', '/*camera*/ zoomMax:2, extra:47',
    'enabled:true', 'tour:false', "custom:'keep'"]) {
    assert.ok(edited.includes(text), text);
  }
  assert.equal(edited.includes("title:'Map'"), false);
  assert.equal(edited.match(/}\%\%/g).length, 1);
  const cleared = planDeckSourceEdit(target, 0, original, JSON.stringify({ slides: original.slides }), [0]).updatedSource;
  assert.ok(cleared.includes("custom:'keep'"));
  assert.ok(cleared.includes('/*camera*/'));
  assert.ok(cleared.includes('extra:47'));
  assert.ok(!cleared.includes('zoomMax'));
  for (const key of ['autoAdvanceMs', 'enabled:', 'tour:', "title:'Map'"]) assert.equal(cleared.includes(key), false);
});

test('opaque playback objects survive independent slide edits and reject ambiguous setting changes', async () => {
  const { deckSourceDocument, deckSourceDraft, planDeckSourceEdit } = await modulePromise;
  const raw = "%%{deck:{options:{autoAdvanceMs:100,autoAdvanceMs:200},slides:[{id:'s',nodes:['a']}]}}%%";
  const snapshot = { parsed: { format_complement: { directives: [{ text: raw, textRange: { startByte: 0, endByte: raw.length } }] },
    warnings: [], ir: { deck: { options: { auto_advance_ms: 200 }, slides: [{ id: 's', nodes: ['a'] }] } } } };
  const document = deckSourceDocument(raw, snapshot), spec = deckSourceDraft(document.targets[0], snapshot);
  assert.equal(document.targets[0].playback.options, null);
  const slideEdit = { slides: [{ ...spec.slides[0], caption: 'New caption' }] };
  const edited = planDeckSourceEdit(document, 0, spec, JSON.stringify(slideEdit), [0]).updatedSource;
  assert.ok(edited.includes('options:{autoAdvanceMs:100,autoAdvanceMs:200}'));
  assert.throws(() => planDeckSourceEdit(document, 0, spec, JSON.stringify({ ...slideEdit, options: { autoAdvanceMs: 10 } }), [0]), /directly in the source/);
});

test('an appended draft requires the rendered manifest to honor its playback settings', async () => {
  const spec = { ...JSON.parse(draft()), options: { autoAdvanceMs: 3500 }, overview: { tour: false, caption: '' } };
  const good = result();
  good.manifest.options.autoAdvanceMs = 3500;
  good.manifest.overview = { enabled: true, tour: false, title: 'Overview' };
  const h = await session({ after: good });
  const preview = await h.s.prepare(JSON.stringify(spec));
  assert.equal(preview.deck.manifest.options.autoAdvanceMs, 3500);
  for (const field of ['autoAdvanceMs', 'tour']) {
    const bad = JSON.parse(JSON.stringify(good));
    if (field === 'tour') bad.manifest.overview.tour = true;
    else bad.manifest.options.autoAdvanceMs = 0;
    const stale = await session({ after: bad });
    await assert.rejects(stale.s.prepare(JSON.stringify(spec)), new RegExp(field));
    assert.equal(stale.s.canUndo, false);
  }
});

test('successive applications undo and redo exactly; a no-op keeps redo and a new edit forks history', async () => {
  const h = await session({ source: '\uFEFF%% 雪\r\nflowchart LR\r\n a --> b', render: input => {
    const marker = input.indexOf('%%{deck: ');
    if (marker < 0) return result(null);
    const spec = JSON.parse(input.slice(marker + '%%{deck: '.length, input.lastIndexOf('}%%')));
    return result([slide('intro', { title: spec.slides[0].title })]);
  } });
  const apply = async title => h.s.commit(await h.s.prepare(draft({ title })));
  const original = h.s.source;
  const first = await apply('Before 雪');
  const second = await apply('After 😀');
  assert.equal(h.s.undo(), first);
  const noop = await h.s.prepare(draft({ title: 'Before 雪' }));
  assert.equal(h.s.commit(noop), first);
  assert.throws(() => h.s.commit(noop), { name: 'AbortError' });
  assert.equal(h.s.canRedo, true);
  assert.equal(h.s.undo(), original);
  assert.equal(h.s.canUndo, false);
  assert.equal(h.s.redo(), first);
  assert.equal(h.s.redo(), second);
  assert.equal(h.s.undo(), first);
  const replacement = await apply('A different ending');
  assert.equal(h.s.canRedo, false);
  assert.equal(h.s.undo(), first);
  assert.equal(h.s.undo(), original);
  assert.equal(h.s.redo(), first);
  assert.equal(h.s.redo(), replacement);
});

test('starting another composition preserves history until an external source revision', async () => {
  const h = await session();
  const first = await h.s.prepare(draft());
  h.s.commit(first);
  h.s.startComposition();
  assert.equal(h.s.ownsComposition, false);
  assert.equal(h.s.undo(), first.source);
  assert.equal(h.s.redo(), first.updatedSource);
  assert.equal(h.s.ownsComposition, false);
  h.s.observeSource('%% someone edited this\n' + h.s.source);
  assert.equal(h.s.canUndo, false);
  assert.equal(h.s.canRedo, false);
});

test('history retains the latest 64 applications and never rewinds past the oldest retained edit', async () => {
  let title;
  const h = await session({ render: (_input, call) => call % 2 ? result(null) : result([slide('intro', { title })]) });
  const revisions = [h.s.source];
  for (let i = 0; i < 66; i++) {
    title = `Revision ${i}`;
    revisions.push(h.s.commit(await h.s.prepare(draft({ title }))));
  }
  for (let i = 65; i >= 2; i--) assert.equal(h.s.undo(), revisions[i]);
  assert.equal(h.s.canUndo, false);
  for (let i = 3; i <= 66; i++) assert.equal(h.s.redo(), revisions[i]);
  assert.equal(h.s.canRedo, false);
});

test('external document replacement revokes undo and cannot erase the new document', async () => {
  const h = await session();
  const first = await h.s.prepare(draft());
  h.s.commit(first);
  h.s.setSource(first.updatedSource);
  assert.equal(h.s.canUndo, false);
  assert.equal(h.s.canRedo, false);
  assert.throws(() => h.s.undo(), { name: 'AbortError' });
  assert.throws(() => h.s.redo(), { name: 'AbortError' });
});

let nativePromise;
function nativeEngine() {
  return nativePromise ||= (async () => {
    const { pathToFileURL } = require('node:url');
    const directory = path.join(__dirname, '../pkg');
    const wasm = await import(pathToFileURL(path.join(directory, 'frankenmermaid.js')).href);
    await wasm.default({ module_or_path: fs.readFileSync(path.join(directory, 'frankenmermaid_bg.wasm')) });
    return wasm;
  })();
}
const authoredBlock = "%%{deck: {title: 'Authored 雪', extension: {keep: 'yes'}, slides: [\r\n" +
  "  /* preserve intro */ {id:'intro', title:'Introduction', nodes:['a','b'], custom:{value:42}},\r\n" +
  "  {id:'detail', nodes:['b'], reveal:'auto'}, // preserve tail\r\n]}}%%";
const authoredSource = '\uFEFF%% emoji 😀 and CRLF\r\nflowchart LR\r\n a[Alpha] --> b[Beta]\r\n' +
  authoredBlock + '\r\n%%{deck: {options:{zoomMax:1.8}, slides:[{id:"last", nodes:["a"]}]}}%%\r\n';

async function nativeSourceEdit(source = authoredSource) {
  const wasm = await nativeEngine();
  const api = await modulePromise;
  const s = new api.DeckAuthoringSession({
    renderDeck: async input => wasm.renderDeck(input),
    renderSource: async input => ({ snapshot: wasm.parseLens(input) }),
    checkElements: () => {}, // Actual DOM reference validation is exercised by the browser suite.
  });
  s.setSource(source);
  const document = await s.loadDirectives();
  const original = await s.editDirective(document, 0);
  return { api, wasm, s, document, original };
}

test('explicit step assignments move selectors atomically and keep occupied steps contiguous', async () => {
  const { assignRevealStep } = await modulePromise;
  const steps = [['subgraph:db', 'a'], ['b']];
  assert.strictEqual(assignRevealStep(steps, 'a', 1), steps);
  assert.deepEqual(assignRevealStep(steps, 'a', 2), [['subgraph:db'], ['b', 'a']]);
  assert.deepEqual(assignRevealStep(steps, 'b', 0), [['subgraph:db', 'a']]);
  assert.deepEqual(assignRevealStep([['a'], ['b']], 'a', 3), [['b'], ['a']]);
  assert.deepEqual(assignRevealStep([], '*', 1), [['*']]);
  assert.throws(() => assignRevealStep(steps, ' ', 1));
  assert.throws(() => assignRevealStep(steps, 'a', 4));
  assert.throws(() => assignRevealStep([['a'], ['a']], 'b', 1));
  const full = Array.from({ length: 64 }, (_, i) => [String(i)]);
  assert.throws(() => assignRevealStep(full, 'overflow', 65), /64/);
  assert.equal(assignRevealStep(full, '0', 65).at(-1)[0], '0');
  assert.deepEqual(steps, [['subgraph:db', 'a'], ['b']]);
});

test('picker-authored reveal changes resolve native steps and preserve sibling source through undo', async () => {
  const h = await nativeSourceEdit();
  const intro = h.original.slides[0];
  const step1 = h.api.assignRevealStep([], 'b', 1);
  const reveal = h.api.assignRevealStep(step1, 'a', 2);
  const prepared = await h.s.prepare(JSON.stringify({ ...h.original, slides: [
    { ...intro, reveal }, h.original.slides[1],
  ] }), [0, 1]);
  const actual = prepared.deck.manifest.slides[0];
  assert.deepEqual(Object.fromEntries(actual.nodes.map(n => [n.sourceId, n.step])), { a: 2, b: 1 });
  const updated = h.s.commit(prepared);
  assert.ok(updated.includes('/* preserve intro */'));
  assert.ok(updated.endsWith(authoredSource.slice(authoredSource.indexOf('%%{deck: {options:'))));
  assert.equal(h.s.undo(), authoredSource);
  assert.equal(h.s.redo(), updated);
});

test('native composer repairs an entirely unresolved deck, including a null base manifest', async () => {
  const source = "flowchart LR\r\n a-->b\r\n%%{deck:{slides:[{id:'fix',nodes:[/*keep*/'deleted']}]}}%%";
  const h = await nativeSourceEdit(source);
  assert.equal(h.wasm.renderDeck(source).manifest ?? null, null);
  const form = structuredClone(h.original);
  form.slides[0].nodes = ['a', 'b'];
  const prepared = await h.s.prepare(JSON.stringify(form), [0]);
  assert.deepEqual(prepared.deck.manifest.slides[0].nodes.map(n => n.sourceId), ['a', 'b']);
  assert.equal(h.s.source, source);
  assert.ok(h.s.commit(prepared).includes('/*keep*/'));
  assert.equal(h.s.undo(), source);
  assert.equal(h.s.redo(), prepared.updatedSource);
});

test('a repaired slide returns between its siblings and unresolved sibling IDs remain reserved', async () => {
  const prefix = "flowchart LR\n a-->b\n%%{deck:{slides:[{id:'before',nodes:['a']},{id:'reserved',nodes:['gone']}]}}%%\n";
  const raw = "%%{deck:{slides:[{id:'fix',nodes:['typo']},{id:'ok',nodes:['a']}]}}%%";
  const suffix = "\n%%{deck:{slides:[{id:'after',nodes:['b']}]}}%%";
  const h = await nativeSourceEdit(prefix + raw + suffix);
  const form = structuredClone(await h.s.editDirective(h.document, 1));
  form.slides[0].nodes = ['b'];
  const edit = await h.s.prepare(JSON.stringify(form), [0, 1]);
  assert.equal(edit.updatedSource, prefix + raw.replace("'typo'", '"b"') + suffix);
  assert.deepEqual(edit.deck.manifest.slides.map(slide => slide.id), ['before', 'fix', 'ok', 'after']);
  form.slides[0].id = 'reserved';
  await assert.rejects(h.s.prepare(JSON.stringify(form), [0, 1]), /already used/);
});

test('native existing-deck load reads JSON5, original selectors and exact UTF-8 ranges', async () => {
  const h = await nativeSourceEdit();
  assert.equal(h.document.targets.length, 2);
  assert.equal(h.document.targets[0].line, 4);
  assert.equal(h.document.targets[0].raw, authoredBlock);
  assert.equal(h.original.title, 'Authored 雪');
  assert.deepEqual(h.original.slides.map(s => s.id), ['intro', 'detail']);
  assert.equal(h.original.slides[1].reveal, 'auto');
  assert.equal(h.s.source, authoredSource);
  assert.equal(h.s.editingSource, true);
});

test('an unchanged existing deck is byte-identical including JSON5 comments and extensions', async () => {
  const h = await nativeSourceEdit();
  const form = structuredClone(h.original);
  form.slides.forEach(s => { s.edges = 'induced'; }); // The form's implicit default is not a source edit.
  const plan = h.api.planDeckSourceEdit(h.document, 0, h.original, JSON.stringify(form), [0, 1]);
  assert.equal(plan.updatedSource, authoredSource);
  const prepared = await h.s.prepare(JSON.stringify(form), [0, 1]);
  assert.equal(prepared.updatedSource, authoredSource);
  assert.equal(prepared.editingSource, true);
  assert.equal(prepared.existingSlides, 1);
});

test('native directive comments around the JSON5 object remain verbatim', async () => {
  const source = "flowchart LR\n a\n%%{deck: /*before*/ {slides:[{id:'s',nodes:['a']}]} /*after*/ }%%";
  const h = await nativeSourceEdit(source);
  const form = structuredClone(h.original); form.slides[0].title = 'Edited';
  const prepared = await h.s.prepare(JSON.stringify(form), [0]);
  assert.ok(prepared.updatedSource.includes('deck: /*before*/ {'));
  assert.ok(prepared.updatedSource.endsWith(' /*after*/ }%%'));
  assert.equal(prepared.deck.manifest.slides[0].title, 'Edited');
});

test('native editing and reordering changes only requested values and retains other directives', async () => {
  const h = await nativeSourceEdit();
  const form = structuredClone(h.original);
  form.slides[0].title = 'Revised 😀';
  form.slides.reverse();
  const prepared = await h.s.prepare(JSON.stringify(form), [1, 0]);
  const source = h.s.commit(prepared);
  const target = h.document.targets[0];
  assert.equal(source.slice(0, target.from), authoredSource.slice(0, target.from));
  assert.ok(source.endsWith(authoredSource.slice(target.to)));
  for (const text of ["extension: {keep: 'yes'}", 'custom:{value:42}', '/* preserve intro */', '// preserve tail']) {
    assert.ok(source.includes(text), text);
  }
  assert.ok(source.includes("/* preserve intro */ {id:'intro'"));
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.id), ['detail', 'intro', 'last']);
  assert.equal(prepared.deck.manifest.slides[1].title, 'Revised 😀');
  assert.equal(prepared.deck.manifest.slides[0].zoomMax, Math.fround(1.8));
  assert.equal(h.s.undo(), authoredSource);
  assert.equal(h.s.redo(), source);
  const again = await h.s.prepare(JSON.stringify(form), [1, 0]);
  assert.equal(again.updatedSource, source);
});

test('reordering keeps leading and inline comments with their authored slide', async () => {
  const source = "flowchart LR\n a-->b\n%%{deck:{slides:[\n" +
    " // intro lead\n {id:'intro',nodes:['a']} /* intro before comma */, // intro tail\n" +
    " /* detail lead */ {id:'detail',nodes:['b']} // detail tail\n" +
    " // array footer\n]}}%%";
  const h = await nativeSourceEdit(source);
  const noop = await h.s.prepare(JSON.stringify(h.original), [0, 1]);
  assert.equal(noop.updatedSource, source);
  const form = structuredClone(h.original); form.slides.reverse();
  const prepared = await h.s.prepare(JSON.stringify(form), [1, 0]);
  assert.ok(prepared.updatedSource.includes("/* detail lead */ {id:'detail',nodes:['b']} // detail tail\n,"));
  assert.ok(prepared.updatedSource.includes("// intro lead\n {id:'intro',nodes:['a']} /* intro before comma */ // intro tail\n"));
  assert.ok(prepared.updatedSource.endsWith(" // array footer\n]}}%%"));
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.id), ['detail', 'intro']);
});

test('editing a later directive retains both earlier slides and last-writer-wins settings', async () => {
  const h = await nativeSourceEdit();
  const spec = await h.s.editDirective(h.document, 1);
  const form = structuredClone(spec);
  form.slides[0].title = 'Finale';
  const prepared = await h.s.prepare(JSON.stringify(form), [0]);
  assert.ok(prepared.updatedSource.startsWith(authoredSource.slice(0, h.document.targets[1].from)));
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.title), ['Introduction', 'detail', 'Finale']);
  assert.equal(prepared.deck.manifest.options.zoomMax, Math.fround(1.8));
});

test('undo crosses directive edits without reusing stale ranges or overwriting sibling source', async () => {
  const h = await nativeSourceEdit();
  const firstDraft = structuredClone(h.original);
  firstDraft.slides[0].caption = 'Longer first directive 😀';
  const first = h.s.commit(await h.s.prepare(JSON.stringify(firstDraft), [0, 1]));
  const document = await h.s.loadDirectives();
  const secondDraft = structuredClone(await h.s.editDirective(document, 1));
  assert.equal(h.s.canUndo, true);
  secondDraft.slides[0].caption = 'Second directive';
  const second = h.s.commit(await h.s.prepare(JSON.stringify(secondDraft), [0]));
  assert.equal(h.s.undo(), first);
  assert.equal(h.s.editingSource, true);
  assert.equal(h.s.undo(), authoredSource);
  assert.equal(h.s.editingSource, false);
  await assert.rejects(h.s.prepare(JSON.stringify(secondDraft), [0]), /Reload the directive/);
  assert.equal(h.s.redo(), first);
  assert.equal(h.s.redo(), second);
  assert.equal(h.s.ownsComposition, false);
  assert.ok(second.includes('/* preserve intro */'));
  assert.deepEqual(h.wasm.renderDeck(second).manifest.slides.map(s => s.caption ?? ''),
    ['Longer first directive 😀', '', 'Second directive']);
});

test('native playback edit preserves sibling directives, resolves overrides, and reloads only local controls', async () => {
  const prefix = "flowchart TD\r\n a\r\n%%{deck:{options:{autoAdvanceMs:800},overview:{caption:'Inherited'}}}%%\r\n";
  const raw = "%%{deck:{slides:[{id:'s',nodes:['a']}],options:{/*keep*/zoomMax:2,other:47},overview:{tour:true,extra:9}}}%%";
  const suffix = "\r\n%%{deck:{options:{autoAdvanceMs:4000}}}%%\r\n";
  const h = await nativeSourceEdit(prefix + raw + suffix);
  assert.deepEqual(h.original.options, { zoomMax: 2 });
  assert.deepEqual(h.original.overview, { tour: true });
  const form = { ...h.original, options: { ...h.original.options, autoAdvanceMs: 1700 }, overview: { enabled: true, tour: false, title: 'End', caption: 'Local 雪' } };
  const prepared = await h.s.prepare(JSON.stringify(form), [0]);
  const edited = h.s.commit(prepared);
  assert.ok(edited.startsWith(prefix));
  assert.ok(edited.endsWith(suffix));
  assert.ok(edited.includes('/*keep*/zoomMax:2,other:47'));
  assert.ok(edited.includes('extra:9'));
  assert.equal(prepared.deck.manifest.options.autoAdvanceMs, 4000);
  assert.deepEqual(prepared.deck.manifest.overview, form.overview);
  const reloaded = await h.s.editDirective(await h.s.loadDirectives(), 0);
  assert.deepEqual(reloaded.options, { zoomMax: 2, autoAdvanceMs: 1700 });
  assert.deepEqual(reloaded.overview, form.overview);
  const remove = await h.s.prepare(JSON.stringify({ slides: reloaded.slides, options: { zoomMax: 2 } }), [0]);
  assert.equal(remove.deck.manifest.overview.caption, 'Inherited');
  assert.equal(remove.deck.manifest.overview.tour, true);
  assert.equal(remove.deck.manifest.options.zoomMax, 2);
  assert.ok(remove.updatedSource.includes('extra:9'));
  assert.equal(h.s.undo(), prefix + raw + suffix);
});

test('native camera edits propagate through inherited slides, preserve equal explicit overrides, and undo exactly', async () => {
  const prefix = "flowchart LR\n a-->b\n%%{deck:{options:{fitMargin:32,zoomMax:1.5},slides:[" +
    "{id:'inherit',nodes:['a']},{id:'explicit',nodes:['a'],fitMargin:32,zoomMax:1.5}]}}%%\n";
  const raw = "%%{deck:{slides:[{id:'editing',nodes:['b']}],options:{/*lens*/dimOpacity:.2,extra:4}}}%%";
  const suffix = "\n%%{deck:{slides:[{id:'after',nodes:['b']}]}}%%";
  const h = await nativeSourceEdit(prefix + raw + suffix);
  const spec = await h.s.editDirective(h.document, 1);
  assert.deepEqual(spec.options, { dimOpacity: Math.fround(.2) });
  const form = { ...spec, options: { fitMargin: 0, zoomMax: 2.5, dimOpacity: .39 } };
  const plan = await h.s.prepare(JSON.stringify(form), [0]);
  assert.deepEqual(plan.deck.manifest.slides.map(slide => [slide.fitMargin, slide.zoomMax]),
    [[0,2.5], [32,1.5], [0,2.5], [0,2.5]]);
  assert.equal(plan.deck.manifest.options.dimOpacity, Math.fround(.39));
  assert.ok(plan.updatedSource.includes('/*lens*/dimOpacity:0.39,extra:4'));
  assert.ok(plan.updatedSource.startsWith(prefix));
  assert.ok(plan.updatedSource.endsWith(suffix));
  h.s.commit(plan);
  const reread = await h.s.editDirective(await h.s.loadDirectives(), 1);
  const cleared = await h.s.prepare(JSON.stringify({ slides: reread.slides }), [0]);
  assert.equal(cleared.deck.manifest.options.fitMargin, 32);
  assert.equal(cleared.deck.manifest.options.zoomMax, 1.5);
  assert.equal(h.s.undo(), prefix + raw + suffix);
});

test('native new compositions verify resolved camera values at manifest precision', async () => {
  const wasm = await nativeEngine();
  const h = await session({ render: source => wasm.renderDeck(source) });
  const spec = { slides: [{ id: 'one', nodes: ['a'] }], options: { dimOpacity: .3456, zoomMax: 1.234, fitMargin: 12.34 } };
  const plan = await h.s.prepare(JSON.stringify(spec));
  assert.equal(plan.deck.manifest.options.dimOpacity, Math.fround(.35));
  assert.equal(plan.deck.manifest.slides[0].zoomMax, Math.fround(1.23));
  const stale = await session({ render: source => {
    const result = wasm.renderDeck(source);
    if (result.manifest) result.manifest.options.fitMargin = 15;
    return result;
  } });
  await assert.rejects(stale.s.prepare(JSON.stringify(spec)), /did not apply options.fitMargin/);
});

test('native property additions, removals and delimiter text remain valid and preserve unknown keys', async () => {
  const source = "flowchart LR\n a-->b\n%%{deck:{slides:[{id:'s',title:'Before',nodes:['a'],fitMargin:20,custom:{keep:true}}]}}%%";
  const h = await nativeSourceEdit(source);
  const form = structuredClone(h.original);
  delete form.slides[0].title;
  delete form.slides[0].fitMargin;
  form.slides[0].caption = 'literal }%% and newline\n雪';
  form.slides[0].nodes = ['a', 'b'];
  const prepared = await h.s.prepare(JSON.stringify(form), [0]);
  assert.ok(prepared.updatedSource.includes('custom:{keep:true}'));
  assert.equal(prepared.deck.manifest.slides[0].title, 's');
  assert.equal(prepared.deck.manifest.slides[0].caption, form.slides[0].caption);
  assert.equal(prepared.deck.manifest.slides[0].fitMargin, 150);
  assert.equal(prepared.deck.manifest.slides[0].nodes.length, 2);
  assert.equal((prepared.updatedSource.match(/}\%\%/g) || []).length, 1);
});

test('removing final optional properties leaves a valid JSON5 object without dropping comments', async () => {
  const source = "flowchart LR\n a\n%%{deck:{slides:[{id:'s',nodes:['a'], /*keep*/ caption:'old'}], title:'old'}}%%";
  const h = await nativeSourceEdit(source);
  const form = structuredClone(h.original);
  delete form.title; delete form.slides[0].caption;
  const prepared = await h.s.prepare(JSON.stringify(form), [0]);
  assert.ok(prepared.updatedSource.includes('/*keep*/'));
  assert.equal(prepared.deck.manifest.title, undefined);
  assert.equal(prepared.deck.manifest.slides[0].caption ?? '', '');
});

test('native membership edits preserve selector comments, spelling and reveal groups', async () => {
  const source = "flowchart LR\n a-->b-->c-->d\n%%{deck:{slides:[{id:'talk'," +
    "nodes:[/*entry*/ '\\u0061', 'b' /*middle*/, // next\n 'd',]," +
    "reveal /*policy*/ : [ [/*step one*/ 'b'], [ /*step two*/ 'd'], ]}]}}%%";
  const h = await nativeSourceEdit(source);
  const draft = structuredClone(h.original);
  draft.slides[0].nodes.splice(2, 0, 'c');
  draft.slides[0].reveal[0].push('c');
  let prepared = await h.s.prepare(JSON.stringify(draft), [0]);
  assert.equal(prepared.updatedSource, source
    .replace("/*middle*/,", '/*middle*/,"c",')
    .replace("/*step one*/ 'b'", "/*step one*/ 'b', \"c\""));
  assert.deepEqual(prepared.deck.manifest.slides[0].nodes.map(n => n.step), [0, 1, 1, 2]);

  draft.slides[0].nodes = ['a', 'd'];
  draft.slides[0].reveal = [['d']];
  prepared = await h.s.prepare(JSON.stringify(draft), [0]);
  assert.deepEqual(prepared.deck.manifest.slides[0].nodes.map(n => n.sourceId), ['a', 'd']);
  assert.ok(prepared.updatedSource.includes("/*entry*/ '\\u0061'"));
  assert.ok(prepared.updatedSource.includes("/*step two*/ 'd'"));
  for (const marker of ['/*middle*/', '// next\n', '/*step one*/']) assert.ok(prepared.updatedSource.includes(marker));

  for (const mode of ['auto', undefined]) {
    draft.slides[0].reveal = mode;
    prepared = await h.s.prepare(JSON.stringify(draft), [0]);
    for (const marker of ['/*policy*/', '/*step one*/', '/*step two*/']) {
      assert.equal(prepared.updatedSource.split(marker).length, 2);
    }
  }
  assert.equal(h.s.commit(prepared), prepared.updatedSource);
  assert.equal(h.s.undo(), source);
});

test('existing-source mode refuses duplicate keys, escaped property names and lossy native normalization', async () => {
  const { deckSourceDocument } = await modulePromise;
  const wasm = await nativeEngine();
  for (const block of [
    "%%{deck:{slides:[{id:'s',id:'other',nodes:['a']}]}}%%",
    "%%{deck:{'slid\\u0065s':[{id:'s',nodes:['a']}]}}%%",
  ]) {
    const source = 'flowchart LR\n a\n' + block;
    const doc = deckSourceDocument(source, wasm.parseLens(source));
    assert.equal(doc.targets.length, 0);
    assert.equal(doc.unavailable[0].line, 3);
    assert.match(doc.unavailable[0].reason, /property names/);
  }
  await assert.rejects(nativeSourceEdit("flowchart LR\n a\n%%{deck:{slides:[{id:'s',nodes:['a'],fitMargin:-1}]}}%%"), /source repair/);
});

test('native editing preserves uneditable sibling directives and their resolved slides', async () => {
  const sibling = "%%{deck:{'slid\\u0065s':[{id:'original',nodes:['b']}]}}%%";
  const source = `flowchart LR\r\n a-->b\r\n${sibling}\r\n${authoredBlock}`;
  const h = await nativeSourceEdit(source);
  assert.deepEqual(h.document.targets.map(target => target.line), [4]);
  assert.deepEqual(h.document.unavailable.map(item => item.line), [3]);
  const spec = structuredClone(h.original);
  spec.slides[0].title = 'Edited around sibling';
  const prepared = await h.s.prepare(JSON.stringify(spec), [0, 1]);
  assert.deepEqual(prepared.deck.manifest.slides.map(slide => slide.id), ['original', 'intro', 'detail']);
  assert.equal(h.s.commit(prepared), source.replace("title:'Introduction'", 'title:"Edited around sibling"'));
  assert.equal(h.s.undo(), source);
});

test('existing-source mode rejects aliasing another directive and invalid source identities', async () => {
  const h = await nativeSourceEdit();
  const form = structuredClone(h.original); form.slides[0].id = 'last';
  await assert.rejects(h.s.prepare(JSON.stringify(form), [0, 1]), /already used/);
  for (const order of [[0, 0], [1], [0, 2], [0, -1], [0, 0.5], [0, undefined], [0, ,],
    [0, {}], [0, { copyOf: 2 }], [0, { copyOf: 0, extra: true }], [0, [1]], [0, '1']]) {
    await assert.rejects(h.s.prepare(JSON.stringify(h.original), order), /source identity/);
  }
  await assert.rejects(h.s.prepare(JSON.stringify({ ...h.original, tips: { a: "Hi" } }), [0, 1]), /node tips/);
  assert.equal(h.s.source, authoredSource);
});

test('native structural editing inserts and reorders slides between unchanged directives', async () => {
  const prefix = "%%{deck:{slides:[{id:'before',nodes:['a'],caption:'Keep before'}]}}%%\r\n";
  const source = authoredSource.replace(authoredBlock, prefix + authoredBlock);
  const h = await nativeSourceEdit(source);
  const original = await h.s.editDirective(h.document, 1);
  const renamed = { ...original.slides[0], id: 'renamed', caption: 'Snow 雪 and literal }%%\nnext line' };
  const form = { ...original, slides: [
    { id: 'new-first', nodes: ['a'] }, original.slides[1],
    { id: 'new-middle', nodes: ['a', 'b'], reveal: [['b']] }, renamed,
    { id: 'new-last', nodes: ['b'], edges: 'none' },
  ] };
  const order = [null, 1, null, 0, null];
  const prepared = await h.s.prepare(JSON.stringify(form), order);
  const target = h.document.targets[1];
  assert.equal(prepared.updatedSource.slice(0, target.from), source.slice(0, target.from));
  assert.ok(prepared.updatedSource.endsWith(source.slice(target.to)));
  assert.ok(prepared.updatedSource.includes('custom:{value:42}'));
  assert.ok(prepared.updatedSource.includes('/* preserve intro */'));
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.id), ['before', 'new-first', 'detail', 'new-middle', 'renamed', 'new-last', 'last']);
  assert.equal(prepared.deck.manifest.slides[4].caption, renamed.caption);
  assert.equal(prepared.deck.manifest.slides[3].nodes.find(node => node.sourceId === 'b').step, 1);
  assert.equal(prepared.existingSlides, 2);
  assert.equal(h.s.source, source);
  const updated = h.s.commit(prepared);
  assert.equal(h.s.undo(), source);
  assert.equal(h.s.redo(), updated);
  assert.equal((await h.s.prepare(JSON.stringify(form), order)).updatedSource, updated);
});

test('native slide duplication keeps source extensions and comments while giving the copy its own fields', async () => {
  const h = await nativeSourceEdit();
  const duplicate = { ...h.original.slides[0], id: 'copy', title: 'Copied', nodes: ['b'], edges: 'none' };
  const form = { ...h.original, slides: [h.original.slides[0], duplicate, h.original.slides[1]] };
  const prepared = await h.s.prepare(JSON.stringify(form), [0, { copyOf: 0 }, 1]);
  assert.equal(prepared.updatedSource.split('custom:{value:42}').length - 1, 2);
  assert.equal(prepared.updatedSource.split('/* preserve intro */').length - 1, 2);
  assert.ok(prepared.updatedSource.includes("{id:'intro', title:'Introduction', nodes:['a','b'], custom:{value:42}}"));
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.id), ['intro', 'copy', 'detail', 'last']);
  assert.equal(prepared.deck.manifest.slides[1].title, 'Copied');
  assert.deepEqual(prepared.deck.manifest.slides[1].nodes.map(node => node.sourceId), ['b']);
  assert.equal((prepared.deck.manifest.slides[1].edges || []).length, 0);
});

test('native removal keeps retained slide comments, array footer and source outside the selected block', async () => {
  const block = "%%{deck:{extension:'keep',slides:[\n" +
    " // first lead\n {id:'first',nodes:['a'],extra:1}, // first tail\n" +
    " /* middle lead */ {id:'middle',nodes:['b'],extra:2}, /* middle tail */\n" +
    " // last lead\n {id:'last-in-block',nodes:['a'],extra:3} // last tail\n" +
    " // array footer\n]}}%%";
  const source = 'flowchart LR\n a-->b\n' + block + "\n%%{deck:{slides:[{id:'outside',nodes:['a']}]}}%%";
  const h = await nativeSourceEdit(source);
  const form = { slides: [h.original.slides[1]] };
  const prepared = await h.s.prepare(JSON.stringify(form), [1]);
  assert.ok(prepared.updatedSource.includes("/* middle lead */ {id:'middle',nodes:['b'],extra:2} /* middle tail */"));
  assert.ok(prepared.updatedSource.includes(" // array footer\n]}}%%"));
  assert.ok(prepared.updatedSource.includes("extension:'keep'"));
  for (const removed of ['first lead', 'first tail', 'last lead', 'last tail', 'extra:1', 'extra:3']) {
    assert.ok(!prepared.updatedSource.includes(removed), removed);
  }
  assert.ok(prepared.updatedSource.endsWith(source.slice(h.document.targets[0].to)));
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.id), ['middle', 'outside']);
});

test('replacing all original slides retains the directive but refuses removing its final slide', async () => {
  const h = await nativeSourceEdit();
  const form = { ...h.original, slides: [{ id: 'replacement', nodes: ['b'] }] };
  const prepared = await h.s.prepare(JSON.stringify(form), [null]);
  assert.deepEqual(prepared.deck.manifest.slides.map(s => s.id), ['replacement', 'last']);
  assert.ok(prepared.updatedSource.includes("extension: {keep: 'yes'}"));
  assert.ok(!prepared.updatedSource.includes('custom:{value:42}'));
  await assert.rejects(h.s.prepare(JSON.stringify({ ...h.original, slides: [] }), []), /1–64/);
  assert.equal(h.s.source, authoredSource);
});

test('structural edits enforce merged capacity and may reuse an ID removed from the same directive', async () => {
  const additional = JSON.stringify({ slides: Array.from({ length: 62 }, (_, i) => ({ id: `other-${i}`, nodes: ['a'] })) });
  const source = 'flowchart LR\n a-->b\n' + authoredBlock + `\n%%{deck:${additional}}%%`;
  const h = await nativeSourceEdit(source);
  assert.equal(h.document.slideIds.length, 64);
  const over = { ...h.original, slides: [...h.original.slides, { id: 'overflow', nodes: ['a'] }] };
  await assert.rejects(h.s.prepare(JSON.stringify(over), [0, 1, null]), /exceeds 64/);
  const replacement = { ...h.original, slides: [h.original.slides[0], { id: 'detail', title: 'Replacement', nodes: ['a'] }] };
  const prepared = await h.s.prepare(JSON.stringify(replacement), [0, null]);
  assert.equal(prepared.deck.manifest.slides.length, 64);
  assert.equal(prepared.deck.manifest.slides[1].title, 'Replacement');
  replacement.slides[1].id = 'other-61';
  await assert.rejects(h.s.prepare(JSON.stringify(replacement), [0, null]), /already used/);
});

test('new or copied source slides cannot exceed the engine block byte or line limits', async () => {
  const largeSource = `flowchart LR\n a\n%%{deck:{slides:[{id:'s',nodes:['a'],extra:'${'雪'.repeat(5500)}'}]}}%%`;
  const h = await nativeSourceEdit(largeSource);
  const doubled = { slides: [h.original.slides[0], { ...h.original.slides[0], id: 'copy' }] };
  await assert.rejects(h.s.prepare(JSON.stringify(doubled), [0, { copyOf: 0 }]), /source limits/);
  const manyLines = "flowchart LR\n a\n%%{deck:{slides:[\n" + '\n'.repeat(396) + "{id:'s',nodes:['a']}\n]}}%%";
  const lined = await nativeSourceEdit(manyLines);
  const form = { slides: [lined.original.slides[0], { id: 'new-1', nodes: ['a'] }, { id: 'new-2', nodes: ['a'] }] };
  await assert.rejects(lined.s.prepare(JSON.stringify(form), [0, null, null]), /source limits/);
});

test('changed-count validation rejects native results that alter untouched prefix or suffix slides', async () => {
  const source = authoredSource.replace(authoredBlock, "%%{deck:{slides:[{id:'before',nodes:['a']}]}}%%\r\n" + authoredBlock);
  const wasm = await nativeEngine(), { DeckAuthoringSession } = await modulePromise;
  for (const change of [deck => { deck.manifest.slides[0].title = 'Changed prefix'; },
    deck => { deck.manifest.slides.at(-1).caption = 'Changed suffix'; },
    deck => { deck.manifest.slides.pop(); }]) {
    const s = new DeckAuthoringSession({ renderDeck: async text => {
      const deck = wasm.renderDeck(text);
      if (text !== source) change(deck);
      return deck;
    }, renderSource: async text => ({ snapshot: wasm.parseLens(text) }), checkElements: () => {} });
    s.setSource(source);
    const document = await s.loadDirectives(), original = await s.editDirective(document, 1);
    await assert.rejects(s.prepare(JSON.stringify({ ...original, slides: [original.slides[1]] }), [1]), /another directive/);
    assert.equal(s.source, source);
    assert.equal(s.canUndo, false);
  }
});

test('source range verification refuses mismatched bytes, UTF-8 splits, overlaps and forged handles', async () => {
  const h = await nativeSourceEdit();
  for (const mutate of [
    snapshot => { snapshot.parsed.format_complement.directives[0].text += 'x'; },
    snapshot => { snapshot.parsed.format_complement.directives[0].textRange.startByte = 1; },
    snapshot => { snapshot.parsed.format_complement.directives.reverse(); },
  ]) {
    const snapshot = structuredClone(h.wasm.parseLens(authoredSource)); mutate(snapshot);
    assert.throws(() => h.api.deckSourceDocument(authoredSource, snapshot), /source ranges/);
  }
  await assert.rejects(h.s.editDirective({ ...h.document }, 0), { name: 'AbortError' });
});

test('typing or document replacement revokes a loaded directive and any prepared source edit', async () => {
  const h = await nativeSourceEdit();
  const form = structuredClone(h.original); form.slides[0].title = 'Changed';
  const prepared = await h.s.prepare(JSON.stringify(form), [0, 1]);
  const external = authoredSource.replace('Alpha', 'Externally edited');
  assert.equal(h.s.observeSource(external), false);
  assert.equal(h.s.editingSource, false);
  assert.throws(() => h.s.commit(prepared), { name: 'AbortError' });
  await assert.rejects(h.s.editDirective(h.document, 0), { name: 'AbortError' });
  assert.equal(h.s.source, external);
  assert.equal(h.s.canUndo, false);
});

test('cancelling a native directive load or selection prevents stale source ownership', async () => {
  const wasm = await nativeEngine(), { DeckAuthoringSession } = await modulePromise;
  let hold = false, gate;
  const s = new DeckAuthoringSession({ renderDeck: async text => wasm.renderDeck(text), checkElements: () => {},
    renderSource: async text => hold ? (gate = deferred()).promise : { snapshot: wasm.parseLens(text) } });
  s.setSource(authoredSource);
  hold = true;
  const pending = s.loadDirectives();
  s.setSource(authoredSource + '\n%% new revision');
  gate.resolve({ snapshot: wasm.parseLens(authoredSource) });
  await assert.rejects(pending, { name: 'AbortError' });
  hold = false; s.setSource(authoredSource);
  const document = await s.loadDirectives(); hold = true;
  const loading = s.editDirective(document, 0); s.cancel();
  gate.resolve({ snapshot: wasm.parseLens('flowchart LR\n' + authoredBlock) });
  await assert.rejects(loading, { name: 'AbortError' });
  assert.equal(s.editingSource, false);
});
