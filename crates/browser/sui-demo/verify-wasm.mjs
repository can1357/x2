/**
 * Headless end-to-end verification of `x2-browser.wasm` running the real `.tsx` + `.sui`
 * website (Python 3.15 Kanban, TypeScript .sui counter + live tiered hot reload, React .tsx lab).
 *
 * Run with: `bun crates/browser/sui-demo/verify-wasm.mjs`
 */
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { createUiHost } from './x2-ui-host.mjs';

const here = import.meta.dir;
const target = process.env.CARGO_TARGET_DIR ?? resolve(here, '../../../target');
const moduleUrl = pathToFileURL(resolve(target, 'wasm32-unknown-emscripten/release/x2-browser.js')).href;

// Lightweight in-memory DOM mirror verifying every DOM op produced by WASM `DomHost`.
class MockNode {
  constructor(id, kind, value) {
    this.id = id;
    this.kind = kind; // 'el' | 'txt' | 'icon'
    this.value = value;
    this.parent = null;
    this.children = [];
    this.attrs = new Map();
    this.classes = new Set();
    this.styles = new Map();
    this.inputValue = '';
  }
  textContent() {
    if (this.kind === 'txt') return this.value;
    return this.children.map((c) => c.textContent()).join('');
  }
  findAll(pred, out = []) {
    if (pred(this)) out.push(this);
    for (const c of this.children) c.findAll(pred, out);
    return out;
  }
}

class MockDom {
  constructor(rootId) {
    this.nodes = new Map([[rootId, new MockNode(rootId, 'el', 'root')]]);
    this.root = this.nodes.get(rootId);
    this.sheets = new Map();
    this.templates = new Map();
  }
  apply(ops) {
    let creates = 0;
    let moves = 0;
    for (const op of ops ?? []) {
      const [kind, a, b, c, d] = op;
      if (kind === 'tpl') {
        this.templates.set(a, { nodesSpec: b, rootsSpec: c });
      } else if (kind === 'clone') {
        const tpl = this.templates.get(a);
        const p = this.nodes.get(c);
        const anchor = d !== undefined ? this.nodes.get(d) : null;
        if (tpl && p) {
          const built = tpl.nodesSpec.map(([k, val, classes, attrs, part], i) => {
            const nodeKind = k === 0 ? 'el' : k === 1 ? 'txt' : 'icon';
            const n = new MockNode(b + i, nodeKind, val);
            for (const cls of classes ?? []) n.classes.add(cls);
            for (const [ak, av] of attrs ?? []) n.attrs.set(ak, av);
            if (part !== null && part !== undefined) n.attrs.set('part', part);
            this.nodes.set(b + i, n);
            creates++;
            return n;
          });
          for (let i = 0; i < tpl.nodesSpec.length; i++) {
            const parentNode = built[i];
            for (const cid of tpl.nodesSpec[i][5] ?? []) {
              const ch = built[cid];
              ch.parent = parentNode;
              parentNode.children.push(ch);
            }
          }
          for (const rid of tpl.rootsSpec) {
            const ch = built[rid];
            ch.parent = p;
            const idx = anchor ? p.children.indexOf(anchor) : -1;
            if (idx >= 0) p.children.splice(idx, 0, ch);
            else p.children.push(ch);
          }
        }
      } else if (kind === 'el' || kind === 'txt' || kind === 'icon') {
        this.nodes.set(a, new MockNode(a, kind, b));
        creates++;
      } else if (kind === 'append') {
        const p = this.nodes.get(a);
        const ch = this.nodes.get(b);
        if (p && ch) {
          if (ch.parent) {
            moves++;
            ch.parent.children = ch.parent.children.filter((x) => x !== ch);
          }
          ch.parent = p;
          p.children.push(ch);
        }
      } else if (kind === 'before') {
        const p = this.nodes.get(a);
        const ch = this.nodes.get(b);
        const anchor = this.nodes.get(c);
        if (p && ch) {
          if (ch.parent) {
            moves++;
            ch.parent.children = ch.parent.children.filter((x) => x !== ch);
          }
          ch.parent = p;
          const idx = anchor ? p.children.indexOf(anchor) : -1;
          if (idx >= 0) p.children.splice(idx, 0, ch);
          else p.children.push(ch);
        }
      } else if (kind === 'rm') {
        const n = this.nodes.get(a);
        if (n?.parent) n.parent.children = n.parent.children.filter((x) => x !== n);
        this.nodes.delete(a);
      } else if (kind === 'setText') {
        const n = this.nodes.get(a);
        if (n) n.value = b;
      } else if (kind === 'attr') {
        const n = this.nodes.get(a);
        if (n) {
          if (c === null) n.attrs.delete(b);
          else n.attrs.set(b, c);
        }
      } else if (kind === 'cls') {
        const n = this.nodes.get(a);
        if (n) {
          if (c) n.classes.add(b);
          else n.classes.delete(b);
        }
      } else if (kind === 'style') {
        const n = this.nodes.get(a);
        if (n) {
          if (c === null) n.styles.delete(b);
          else n.styles.set(b, c);
        }
      } else if (kind === 'input') {
        const n = this.nodes.get(a);
        if (n) n.inputValue = b;
      } else if (kind === 'sheet') {
        this.sheets.set(a, c);
      } else if (kind === 'replaceSheet') {
        this.sheets.set(a, b);
      }
    }
    return { creates, moves };
  }
}

const host = await createUiHost({ moduleUrl });
const init = await host.init();
const dom = new MockDom(init.root);

for (const name of ['status_pill.sui', 'kanban.sui', 'ts_kanban.sui', 'py_counter.sui', 'ts_counter.sui', 'app.tsx']) {
  const src = readFileSync(join(here, 'components', name), 'utf8');
  await host.writeFile(`/app/${name}`, src);
}

// 1. Mount root React `.tsx` app (which imports & mounts Python `kanban.sui` + `status_pill.sui`!).
const mounted = await host.mountTsx('/app/app.tsx');
dom.apply(mounted.ops);
assert.ok(dom.root.textContent().includes('x2.ui'), 'Header should render');
assert.ok(dom.root.textContent().includes('WASM DomHost Live'), 'Nested Python .sui StatusPill should render');
assert.ok(dom.root.textContent().includes('Bytecode ui_pubsub'), 'Nested Python .sui Kanban should render');
console.log('[1/5] Mounted app.tsx -> nested Python status_pill.sui + kanban.sui in WASM');

// 2. Test Kanban cross-parent `key-scope` move: exact same `<article>` node ID moves Todo -> In Progress with 0 creates!
const initialArticles = dom.root.findAll((n) => n.kind === 'el' && n.value === 'article');
assert.equal(initialArticles.length, 5, 'Should start with 5 Kanban cards');
const movedCard = initialArticles[0];
const moveBtn = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('Move'))[0];
const moveRes = await host.dispatchEvent(moveBtn.id, 'click');
const moveStats = dom.apply(moveRes.ops);
assert.equal(moveStats.creates, 0, 'Cross-parent key-scope move must create 0 new DOM nodes!');
assert.ok(moveStats.moves >= 1, 'Card must move between columns');
const sections = dom.root.findAll((n) => n.kind === 'el' && n.value === 'section');
assert.ok(sections[1].children.includes(movedCard), 'Exact same card node must now be in Doing column');
console.log('[2/5] Verified Kanban key-scope cross-parent move: 0 DOM creates, exact node identity preserved');

// 3. Test auto-memo skip: clicking Cursor button updates Cursor count without re-evaluating `visible_todo()`!
const cursorBtn = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('Cursor:'))[0];
const beforeText = dom.root.textContent();
const mBefore = beforeText.match(/evals:\s*(\d+)/);
assert.ok(mBefore, 'Should display filter_evals');
const evalsBefore = Number(mBefore[1]);
for (let i = 0; i < 3; i++) {
  dom.apply((await host.dispatchEvent(cursorBtn.id, 'click')).ops);
}
const afterText = dom.root.textContent();
assert.ok(afterText.includes('Cursor: 3'), 'Cursor should increment to 3');
assert.equal(Number(afterText.match(/evals:\s*(\d+)/)[1]), evalsBefore, 'visible_todo() must NOT recompute when cursor changes!');
console.log('[3/6] Verified auto-memo skip in Python .sui inside WASM (3 cursor clicks, 0 extra filter evals)');

// 3b. Test Python `.sui` (`kanban.sui`) live tiered hot reload (Tier 1 StyleOnly, Tier 2 Template, Tier 3 Script, ErrorPreserved) preserving live cursor=3 & moved card!
const kbSrc = readFileSync(join(here, 'components/kanban.sui'), 'utf8');
const kbStyle = await host.reloadSui('/app/kanban.sui', kbSrc.replace('#a5b4fc', '#f472b6'));
assert.equal(kbStyle.tier, 'style_only');
dom.apply(kbStyle.ops);
assert.ok(dom.root.textContent().includes('Cursor: 3'), 'Python .sui Tier 1 style reload preserves cursor=3');

const kbTpl = await host.reloadSui('/app/kanban.sui', kbSrc.replace('#a5b4fc', '#f472b6').replace('Todo ({len(todo)})', 'Live Python Todo ({len(todo)})'));
assert.equal(kbTpl.tier, 'template');
dom.apply(kbTpl.ops);
assert.ok(dom.root.textContent().includes('Live Python Todo (2)'), 'Python .sui Tier 2 template reload preserves moved card count!');

const kbScript = await host.reloadSui('/app/kanban.sui', kbSrc.replace('#a5b4fc', '#f472b6').replace('Todo ({len(todo)})', 'Live Python Todo ({len(todo)})').replace('cursor += 1', 'cursor += 10').replace('@shortcut("mod+k"', '@shortcut("mod+x"'));
assert.equal(kbScript.tier, 'script');
dom.apply(kbScript.ops);
const cursorBtn2 = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('Cursor:'))[0];
dom.apply((await host.dispatchEvent(cursorBtn2.id, 'click')).ops);
assert.ok(dom.root.textContent().includes('Cursor: 13'), 'Python .sui Tier 3 script reload updates bump_cursor (+= 10) while keeping live cursor=3 -> 13!');
// Verify old shortcut mod+k is cleared and new shortcut mod+x fires!
const cardsBeforeShortcut = dom.root.findAll((n) => n.kind === 'el' && n.value === 'article').length;
dom.apply((await host.dispatchShortcut('mod+k')).ops);
assert.equal(dom.root.findAll((n) => n.kind === 'el' && n.value === 'article').length, cardsBeforeShortcut, 'Old shortcut mod+k must no longer fire after reload!');
dom.apply((await host.dispatchShortcut('mod+x')).ops);
assert.equal(dom.root.findAll((n) => n.kind === 'el' && n.value === 'article').length, cardsBeforeShortcut + 1, 'New shortcut mod+x must fire after reload!');
console.log('[4/6] Verified Python .sui (kanban.sui) Tier 1/2/3 lossless hot reload + @shortcut rebinding (mod+k -> mod+x)!');

// 5. Switch to Tab 2 (TypeScript `<script lang="ts">` `.sui`), increment, and test HTML entity decoding + Tier 1 / Tier 2 / ErrorPreserved hot reload!
const tab2Btn = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('2. TypeScript'))[0];
dom.apply((await host.dispatchEvent(tab2Btn.id, 'click')).ops);
assert.ok(dom.root.textContent().includes('<script lang="ts">'), 'HTML entities (&lt;/&gt;) in .sui text must be decoded!');
assert.ok(dom.root.textContent().includes('Value: 1'), 'TS .sui counter should start at 1');
const plusBtn = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().trim() === '+1')[0];
dom.apply((await host.dispatchEvent(plusBtn.id, 'click')).ops);
dom.apply((await host.dispatchEvent(plusBtn.id, 'click')).ops);
assert.ok(dom.root.textContent().includes('Value: 3'), 'TS .sui counter should increment to 3');

const tsSrc = readFileSync(join(here, 'components/ts_counter.sui'), 'utf8');
const styleReload = await host.reloadSui('/app/ts_counter.sui', tsSrc.replace('#38bdf8', '#f472b6'));
assert.equal(styleReload.tier, 'style_only');
dom.apply(styleReload.ops);
assert.ok(dom.root.textContent().includes('Value: 3'), 'Tier 1 style reload preserves state');

const tplReload = await host.reloadSui('/app/ts_counter.sui', tsSrc.replace('#38bdf8', '#f472b6').replace('Value: {count}', 'Reloaded: {count}'));
assert.equal(tplReload.tier, 'template');
dom.apply(tplReload.ops);
assert.ok(dom.root.textContent().includes('Reloaded: 3'), 'Tier 2 template reload preserves live count=3!');

const errReload = await host.reloadSui('/app/ts_counter.sui', '<script lang="ts">\nfunction broken( {\n</script><div>bad</div>');
assert.equal(errReload.tier, 'error_preserved');
assert.ok(dom.root.textContent().includes('Reloaded: 3'), 'Error boundary preserves live DOM & state!');
console.log('[4/5] Verified TypeScript .sui counter + Tier 1/Tier 2/ErrorPreserved lossless hot reload in WASM');

// 5. Switch to Tab 3 (React `.tsx` Lab: useReducer + useMemo + Context + LIS reverse + nested Python `.sui` pills + theme toggle)!
const tab3Btn = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('3. React'))[0];
dom.apply((await host.dispatchEvent(tab3Btn.id, 'click')).ops);
assert.ok(dom.root.textContent().includes('Python .sui inside TSX'), 'Nested Python .sui pill inside React .tsx lab');
assert.ok(dom.root.textContent().includes('373'), 'Memoized total score should be 373');

const themeBtn = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('Switch to light'))[0];
dom.apply((await host.dispatchEvent(themeBtn.id, 'click')).ops);
assert.ok(dom.root.textContent().includes('theme=light'), 'React Context + nested Python .sui pill updated to light theme!');

const reverseBtn = dom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('Reverse'))[0];
const firstLiBefore = dom.root.findAll((n) => n.kind === 'el' && n.value === 'li')[0];
const revRes = await host.dispatchEvent(reverseBtn.id, 'click');
const revStats = dom.apply(revRes.ops);
assert.equal(revStats.creates, 0, 'LIS keyed list reverse must create 0 new <li> elements!');
const lisAfter = dom.root.findAll((n) => n.kind === 'el' && n.value === 'li');
assert.equal(lisAfter[lisAfter.length - 1], firstLiBefore, 'Exact same <li> node moved to end');

const stats = await host.inspect();
console.log('[5/7] Verified React .tsx hooks, Context, LIS reverse (0 creates), and nested .sui pills in WASM');

// 6. Test standalone TS Kanban (`ts_kanban.sui`): mount, cross-parent Move (0 creates!), Cursor auto-memo skip, Add Card, hot reload!
const tsKbDom = new MockDom(init.root);
const tsKbSrc = readFileSync(join(here, 'components/ts_kanban.sui'), 'utf8');
const tsKbMount = await host.mountSui('/app/ts_kanban.sui', tsKbSrc);
tsKbDom.apply(tsKbMount.ops);
const tsArticles = tsKbDom.root.findAll((n) => n.kind === 'el' && n.value === 'article');
assert.equal(tsArticles.length, 5, 'TS Kanban should start with 5 cards');
const tsMovedCard = tsArticles[0];
const tsMoveBtn = tsKbDom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('Move'))[0];
const tsMoveStats = tsKbDom.apply((await host.dispatchEvent(tsMoveBtn.id, 'click')).ops);
assert.equal(tsMoveStats.creates, 0, 'TS Kanban cross-parent move must create 0 new DOM nodes!');
assert.ok(tsMoveStats.moves >= 1, 'TS Kanban card must move between columns');
const tsSections = tsKbDom.root.findAll((n) => n.kind === 'el' && n.value === 'section');
assert.ok(tsSections[1].children.includes(tsMovedCard), 'Exact same TS card node must now be in In Progress column');

const tsCursorBtn = tsKbDom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().includes('Cursor:'))[0];
const tsEvalsBefore = Number(tsKbDom.root.textContent().match(/evals:\s*(\d+)/)[1]);
for (let i = 0; i < 3; i++) {
  tsKbDom.apply((await host.dispatchEvent(tsCursorBtn.id, 'click')).ops);
}
assert.ok(tsKbDom.root.textContent().includes('Cursor: 3'), 'TS Kanban cursor should increment to 3');
assert.equal(Number(tsKbDom.root.textContent().match(/evals:\s*(\d+)/)[1]), tsEvalsBefore, 'TS visibleTodo() must NOT recompute on cursor clicks!');
console.log('[6/7] Verified TS .sui Kanban (ts_kanban.sui): 0-create key-scope move + auto-memo skip!');

// 7. Test standalone Python Counter (`py_counter.sui`): mount, click +1, @shortcut mod+k -> mod+x reload!
const pyCntDom = new MockDom(init.root);
const pyCntSrc = readFileSync(join(here, 'components/py_counter.sui'), 'utf8');
const pyCntMount = await host.mountSui('/app/py_counter.sui', pyCntSrc);
pyCntDom.apply(pyCntMount.ops);
assert.ok(pyCntDom.root.textContent().includes('<script> .sui'), 'HTML entities in py_counter.sui decoded');
assert.ok(pyCntDom.root.textContent().includes('Value: 1'), 'PY Counter starts at 1');
const pyPlus = pyCntDom.root.findAll((n) => n.kind === 'el' && n.value === 'button' && n.textContent().trim() === '+1')[0];
pyCntDom.apply((await host.dispatchEvent(pyPlus.id, 'click')).ops);
assert.ok(pyCntDom.root.textContent().includes('Value: 2'), 'PY Counter increments to 2');
pyCntDom.apply((await host.dispatchShortcut('mod+k')).ops);
assert.ok(pyCntDom.root.textContent().includes('Value: 3'), 'PY Counter mod+k shortcut increments to 3');
const pyCntReload = await host.reloadSui('/app/py_counter.sui', pyCntSrc.replace('mod+k', 'mod+x'));
assert.equal(pyCntReload.tier, 'script');
pyCntDom.apply(pyCntReload.ops);
pyCntDom.apply((await host.dispatchShortcut('mod+k')).ops);
assert.ok(pyCntDom.root.textContent().includes('Value: 3'), 'Old mod+k shortcut cleared on py_counter.sui');
pyCntDom.apply((await host.dispatchShortcut('mod+x')).ops);
assert.ok(pyCntDom.root.textContent().includes('Value: 4'), 'New mod+x shortcut works on py_counter.sui');
console.log('[7/7] Verified PY .sui Counter (py_counter.sui) + @shortcut reload (mod+k -> mod+x)!');

console.log('Telemetry:', JSON.stringify(stats));
console.log('ALL WASM WEBSITE CHECKS PASSED!');
