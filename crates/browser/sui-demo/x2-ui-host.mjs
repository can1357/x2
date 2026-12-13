/**
 * Browser DOM `UiHost` driver for `x2-browser.wasm`.
 *
 * Applies compact JSON mutation ops produced by Rust's `DomHost` directly onto
 * real browser DOM elements, handles synchronous event modifiers, keyboard
 * shortcuts, FLIP layout animations, echo-proof controlled inputs, and Tier-1
 * stylesheet hot-swapping.
 */

const encoder = new TextEncoder();
const decoder = new TextDecoder();
const asyncCall = { async: true };
const uiTextSize = 3 * 4;

const SVG_ICONS = {
  spark: '<path d="M12 2l2.4 7.2L22 12l-7.6 2.8L12 22l-2.4-7.2L2 12l7.6-2.8z"/>',
  check: '<path d="M20 6L9 17l-5-5"/>',
  plus: '<path d="M12 5v14M5 12h14"/>',
  arrow: '<path d="M5 12h14M13 5l7 7-7 7"/>',
  bolt: '<path d="M13 2L3 14h8l-1 8 10-12h-8l1-8z"/>',
  layers: '<path d="M12 2L2 7l10 5 10-5-10-5zM2 17l10 5 10-5M2 12l10 5 10-5"/>',
  refresh: '<path d="M21 12a9 9 0 1 1-2.64-6.36M21 3v6h-6"/>',
  trash: '<path d="M3 6h18M8 6V4h8v2M19 6l-1 14H6L5 6"/>',
  sun: '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M4.93 19.07l1.41-1.41M17.66 6.34l1.41-1.41"/>',
  moon: '<path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z"/>',
};

function makeSvgIcon(name) {
  const ns = 'http://www.w3.org/2000/svg';
  const svg = document.createElementNS(ns, 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('width', '16');
  svg.setAttribute('height', '16');
  svg.setAttribute('fill', 'none');
  svg.setAttribute('stroke', 'currentColor');
  svg.setAttribute('stroke-width', '2');
  svg.setAttribute('stroke-linecap', 'round');
  svg.setAttribute('stroke-linejoin', 'round');
  svg.classList.add('sui-icon');
  svg.innerHTML = SVG_ICONS[name] ?? SVG_ICONS.spark;
  return svg;
}

function formatChord(ev) {
  const parts = [];
  if (ev.metaKey || ev.ctrlKey) parts.push('mod');
  if (ev.altKey) parts.push('alt');
  if (ev.shiftKey) parts.push('shift');
  const k = ev.key.toLowerCase();
  if (!['meta', 'control', 'alt', 'shift'].includes(k)) {
    parts.push(k === ' ' ? 'space' : k);
  }
  return parts.join('+');
}

function isInputField(el) {
  if (!el || !el.tagName) return false;
  const tag = el.tagName.toLowerCase();
  return tag === 'input' || tag === 'textarea' || tag === 'select' || el.isContentEditable;
}

export async function createUiHost({
  moduleUrl = '/x2-browser.js',
  mountEl = null,
  onTelemetry = () => {},
  onError = (msg) => console.error('[x2-ui]', msg),
  stdout = console.log,
  stderr = console.error,
} = {}) {
  const { default: instantiate } = await import(moduleUrl);
  const mod = await instantiate({ print: stdout, printErr: stderr });

  // Serialize every call into WASM so Asyncify never re-enters concurrently.
  let queue = Promise.resolve();
  function serialized(fn) {
    const next = queue.then(fn, fn);
    queue = next.catch(() => {});
    return next;
  }

  async function callUiText(fnName, strArgs = [], numArgs = []) {
    return serialized(async () => {
      const encoded = strArgs.map((s) => encoder.encode(s));
      const totalBytes = uiTextSize + encoded.reduce((acc, b) => acc + Math.max(1, b.length), 0);
      const base = mod._malloc(totalBytes);
      if (!base) throw new Error('WASM OOM');
      const outputPtr = base;
      const argTypes = [];
      const argValues = [];
      for (const n of numArgs) {
        argTypes.push('number');
        argValues.push(n);
      }
      let cursor = base + uiTextSize;
      for (const bytes of encoded) {
        mod.HEAPU8.set(bytes, cursor);
        argTypes.push('number', 'number');
        argValues.push(cursor, bytes.length);
        cursor += Math.max(1, bytes.length);
      }
      argTypes.push('number');
      argValues.push(outputPtr);
      try {
        const status = await mod.ccall(fnName, 'number', argTypes, argValues, asyncCall);
        try {
          const heap = mod.HEAPU8;
          const view = new DataView(heap.buffer, outputPtr, uiTextSize);
          const start = view.getUint32(0, true);
          const len = view.getUint32(4, true);
          const text = decoder.decode(heap.subarray(start, start + len));
          return { status, data: JSON.parse(text) };
        } finally {
          mod._x2_ui_free_text(outputPtr);
        }
      } finally {
        mod._free(base);
      }
    });
  }

  // Browser DOM node map (`HostNode -> Element | Text`), stylesheets, FLIP durations, events.
  const nodes = new Map();
  const templates = new Map(); // tplId -> { proto, count, roots, edges }
  const sheets = new Map();
  const flipMs = new Map();
  const boundEvents = new Map(); // `${id}:${event}` -> { stop, prevent, selfOnly, notInField }
  const shortcuts = new Set();

  function buildBlueprintTemplate(nodesSpec, rootsSpec) {
    const count = nodesSpec.length;
    const built = new Array(count);
    for (let i = 0; i < count; i++) {
      const [kind, val, classes, attrs, part] = nodesSpec[i];
      let node;
      if (kind === 0) {
        node = val === 'svg' || val === 'path' || val === 'circle'
          ? document.createElementNS('http://www.w3.org/2000/svg', val)
          : document.createElement(val);
        if (classes && classes.length > 0) {
          if (node.classList) node.classList.add(...classes);
        }
        if (attrs) {
          for (const [k, v] of attrs) node.setAttribute(k, v);
        }
        if (part !== null && part !== undefined) node.setAttribute('part', part);
      } else if (kind === 1) {
        node = document.createTextNode(val);
      } else {
        node = makeSvgIcon(val);
      }
      built[i] = node;
    }
    const edges = [];
    const queue = [...rootsSpec];
    while (queue.length > 0) {
      const i = queue.shift();
      const children = nodesSpec[i][5];
      if (!children || children.length === 0) continue;
      const parent = built[i];
      for (let pos = 0; pos < children.length; pos++) {
        const cid = children[pos];
        parent.appendChild(built[cid]);
        edges.push([i, pos, cid]);
        queue.push(cid);
      }
    }
    const proto = document.createDocumentFragment();
    const roots = [];
    for (let pos = 0; pos < rootsSpec.length; pos++) {
      const rid = rootsSpec[pos];
      proto.appendChild(built[rid]);
      roots.push([rid, pos]);
    }
    return { proto, count, roots, edges };
  }

  function captureFlipRects(ops) {
    if (typeof document === 'undefined' || flipMs.size === 0) return null;
    const hasMove = ops.some((op) => op[0] === 'append' || op[0] === 'before');
    if (!hasMove) return null;
    const rects = new Map();
    for (const [id] of flipMs) {
      const el = nodes.get(id);
      if (el && el.isConnected && el.getBoundingClientRect) {
        rects.set(id, el.getBoundingClientRect());
      }
    }
    return rects;
  }

  function playFlipAnimations(beforeRects) {
    if (!beforeRects || beforeRects.size === 0) return;
    for (const [id, before] of beforeRects) {
      const el = nodes.get(id);
      const ms = flipMs.get(id);
      if (!el || !el.isConnected || !ms) continue;
      const after = el.getBoundingClientRect();
      const dx = before.left - after.left;
      const dy = before.top - after.top;
      if (Math.abs(dx) < 0.5 && Math.abs(dy) < 0.5) continue;
      el.style.transition = 'none';
      el.style.transform = `translate(${dx}px, ${dy}px)`;
      // Force layout flush so the transition animates from the old rect to identity.
      void el.offsetWidth;
      el.style.transition = `transform ${ms}ms cubic-bezier(0.22, 1, 0.36, 1)`;
      el.style.transform = '';
    }
  }

  function applyOps(ops) {
    if (!mountEl || typeof document === 'undefined' || !ops || ops.length === 0) return;
    const beforeRects = captureFlipRects(ops);

    for (const op of ops) {
      const kind = op[0];
      switch (kind) {
        case 'tpl': {
          const [, tplId, nodesSpec, rootsSpec] = op;
          templates.set(tplId, buildBlueprintTemplate(nodesSpec, rootsSpec));
          break;
        }
        case 'clone': {
          const [, tplId, baseId, parentId, anchorId] = op;
          const tpl = templates.get(tplId);
          const parent = nodes.get(parentId);
          if (!tpl || !parent) break;
          const frag = tpl.proto.cloneNode(true);
          const cloned = new Array(tpl.count);
          const fragChildren = frag.childNodes;
          for (let i = 0; i < tpl.roots.length; i++) {
            const [rid, pos] = tpl.roots[i];
            const n = fragChildren[pos];
            cloned[rid] = n;
            nodes.set(baseId + rid, n);
          }
          for (let i = 0; i < tpl.edges.length; i++) {
            const [pid, pos, cid] = tpl.edges[i];
            const n = cloned[pid].childNodes[pos];
            cloned[cid] = n;
            nodes.set(baseId + cid, n);
          }
          if (anchorId !== undefined) {
            const anchor = nodes.get(anchorId);
            parent.insertBefore(frag, anchor ?? null);
          } else {
            parent.appendChild(frag);
          }
          break;
        }
        case 'el': {
          const [, id, tag] = op;
          const el = tag === 'svg' || tag === 'path' || tag === 'circle'
            ? document.createElementNS('http://www.w3.org/2000/svg', tag)
            : document.createElement(tag);
          el.dataset.x2Node = String(id);
          nodes.set(id, el);
          break;
        }
        case 'txt': {
          const [, id, text] = op;
          nodes.set(id, document.createTextNode(text));
          break;
        }
        case 'icon': {
          const [, id, name] = op;
          nodes.set(id, makeSvgIcon(name));
          break;
        }
        case 'append': {
          const [, parentId, childId] = op;
          const parent = nodes.get(parentId);
          const child = nodes.get(childId);
          if (parent && child) parent.appendChild(child);
          break;
        }
        case 'before': {
          const [, parentId, childId, anchorId] = op;
          const parent = nodes.get(parentId);
          const child = nodes.get(childId);
          const anchor = nodes.get(anchorId);
          if (parent && child) parent.insertBefore(child, anchor ?? null);
          break;
        }
        case 'rm': {
          const [, id] = op;
          const node = nodes.get(id);
          if (node && node.parentNode) node.parentNode.removeChild(node);
          nodes.delete(id);
          flipMs.delete(id);
          break;
        }
        case 'setText': {
          const [, id, text] = op;
          const node = nodes.get(id);
          if (node) node.nodeValue = text;
          break;
        }
        case 'attr': {
          const [, id, name, val] = op;
          const el = nodes.get(id);
          if (!el || !el.setAttribute) break;
          if (val === null) {
            el.removeAttribute(name);
            if (name === 'checked') el.checked = false;
            if (name === 'disabled') el.disabled = false;
          } else {
            el.setAttribute(name, val);
            if (name === 'checked') el.checked = val !== 'false';
            if (name === 'disabled') el.disabled = val !== 'false';
          }
          break;
        }
        case 'cls': {
          const [, id, cls, on] = op;
          const el = nodes.get(id);
          if (el && el.classList && cls) el.classList.toggle(cls, Boolean(on));
          break;
        }
        case 'style': {
          const [, id, prop, val] = op;
          const el = nodes.get(id);
          if (!el || !el.style) break;
          if (val === null) el.style.removeProperty(prop);
          else el.style.setProperty(prop, val);
          break;
        }
        case 'input': {
          const [, id, value] = op;
          const el = nodes.get(id);
          if (el && el.value !== value) {
            const start = el.selectionStart;
            const end = el.selectionEnd;
            el.value = value;
            if (document.activeElement === el && typeof start === 'number') {
              try { el.setSelectionRange(start, end); } catch {}
            }
          }
          break;
        }
        case 'ev': {
          const [, id, event, stop, prevent, selfOnly, notInField] = op;
          const el = nodes.get(id);
          if (!el || !el.addEventListener) break;
          if (el.dataset) el.dataset.x2Node = String(id);
          const key = `${id}:${event}`;
          const spec = { stop, prevent, selfOnly, notInField };
          const already = boundEvents.has(key);
          boundEvents.set(key, spec);
          if (!already) {
            el.addEventListener(event, (domEv) => {
              const cur = boundEvents.get(key);
              if (!cur) return;
              if (cur.selfOnly && domEv.target !== el) return;
              if (cur.notInField && isInputField(document.activeElement)) return;
              if (cur.stop) domEv.stopPropagation();
              if (cur.prevent) domEv.preventDefault();
              if (event === 'input' && 'value' in el) {
                void dispatchInput(id, el.value);
              } else {
                const payload = event === 'keydown' ? domEv.key : '';
                void dispatchEvent(id, event, payload);
              }
            });
          }
          break;
        }
        case 'shortcut': {
          const [, chord] = op;
          shortcuts.add(chord.toLowerCase());
          break;
        }
        case 'clearShortcuts': {
          shortcuts.clear();
          break;
        }
        case 'sheet': {
          const [, sheetId, scope, css] = op;
          const styleEl = document.createElement('style');
          styleEl.dataset.x2Sheet = String(sheetId);
          styleEl.dataset.x2Scope = scope;
          styleEl.textContent = css;
          document.head.appendChild(styleEl);
          sheets.set(sheetId, styleEl);
          break;
        }
        case 'replaceSheet': {
          const [, sheetId, css] = op;
          const styleEl = sheets.get(sheetId);
          if (styleEl) styleEl.textContent = css;
          break;
        }
        case 'flip': {
          const [, id, ms] = op;
          if (ms === null) flipMs.delete(id);
          else flipMs.set(id, ms);
          break;
        }
        case 'err': {
          const [, , msg] = op;
          onError(msg);
          break;
        }
      }
    }

    playFlipAnimations(beforeRects);
  }

  async function emitTelemetry(lastOpsCount = 0, extra = {}) {
    const res = await callUiText('x2_ui_inspect');
    onTelemetry({ ...res.data, lastOpsCount, ...extra });
    return res.data;
  }

  async function init() {
    const res = await callUiText('x2_ui_init');
    if (res.status !== 0) throw new Error(res.data.error ?? 'x2_ui_init failed');
    nodes.clear();
    boundEvents.clear();
    if (mountEl) {
      mountEl.innerHTML = '';
      nodes.set(res.data.root, mountEl);
    }
    return res.data;
  }

  async function writeFile(path, source) {
    const res = await callUiText('x2_ui_write_file', [path, source]);
    if (res.status !== 0) throw new Error(res.data.error ?? `writeFile(${path}) failed`);
    return res.data;
  }

  async function mountSui(path, source) {
    const res = await callUiText('x2_ui_mount_sui', [path, source]);
    applyOps(res.data.ops);
    await emitTelemetry(res.data.ops?.length ?? 0);
    if (res.status !== 0) throw new Error(res.data.error ?? `mountSui(${path}) failed`);
    return res.data;
  }

  async function mountTsx(path) {
    const res = await callUiText('x2_ui_mount_tsx', [path]);
    applyOps(res.data.ops);
    await emitTelemetry(res.data.ops?.length ?? 0);
    if (res.status !== 0) throw new Error(res.data.error ?? `mountTsx(${path}) failed`);
    return res.data;
  }

  async function dispatchEvent(nodeId, event, payload = '') {
    const res = await callUiText('x2_ui_dispatch_event', [event, payload], [nodeId]);
    applyOps(res.data.ops);
    await emitTelemetry(res.data.ops?.length ?? 0, { lastEvent: event });
    return res.data;
  }

  async function dispatchInput(nodeId, value) {
    const res = await callUiText('x2_ui_dispatch_input', [value], [nodeId]);
    applyOps(res.data.ops);
    await emitTelemetry(res.data.ops?.length ?? 0, { lastEvent: 'input' });
    return res.data;
  }

  async function dispatchShortcut(chord) {
    const res = await callUiText('x2_ui_dispatch_shortcut', [chord]);
    applyOps(res.data.ops);
    await emitTelemetry(res.data.ops?.length ?? 0, { lastEvent: `shortcut:${chord}` });
    return res.data;
  }

  async function reloadSui(path, newSource) {
    const res = await callUiText('x2_ui_reload_sui', [path, newSource]);
    applyOps(res.data.ops);
    await emitTelemetry(res.data.ops?.length ?? 0, { lastReloadTier: res.data.tier });
    return res.data;
  }

  async function inspect() {
    return (await callUiText('x2_ui_inspect')).data;
  }

  if (typeof window !== 'undefined') {
    window.addEventListener('keydown', (ev) => {
      if (ev.target && ev.target.closest && ev.target.closest('.source-pane')) return;
      const chord = formatChord(ev);
      if (shortcuts.has(chord)) {
        ev.preventDefault();
        void dispatchShortcut(chord);
      }
    });
  }

  return {
    init,
    writeFile,
    mountSui,
    mountTsx,
    dispatchEvent,
    dispatchInput,
    dispatchShortcut,
    reloadSui,
    inspect,
    nodes,
  };
}
