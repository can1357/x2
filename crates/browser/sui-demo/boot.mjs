import { createUiHost } from '/x2-ui-host.mjs';

const workspaceEl = document.getElementById('workspace');
const outputPaneEl = document.getElementById('output-pane');
const splitterEl = document.getElementById('splitter');
const mountEl = document.getElementById('app');
const telemetryEl = document.getElementById('telemetry');
const lastOpsBadge = document.getElementById('last-ops-badge');
const outputSubtitle = document.getElementById('output-subtitle');
const sourceFilenameEl = document.getElementById('source-filename');
const sourceLangTagEl = document.getElementById('source-lang-tag');
const hrEditor = document.getElementById('hr-editor');
const codeHighlight = document.getElementById('code-highlight');
const gutterEl = document.getElementById('gutter');
const hrStatus = document.getElementById('hr-status');
const implTabsEl = document.getElementById('impl-tabs');
const autoChk = document.getElementById('chk-auto');
const fullscreenBtn = document.getElementById('btn-fullscreen');

const IMPLS = {
  kanban: {
    path: '/app/kanban.sui',
    url: '/components/kanban.sui',
    kind: 'sui',
    tagText: 'PY .sui',
    tagClass: 'ftag py',
    subtitle: 'Python 3.15 .sui · bytecode ui_pubsub + __sui_mask__ + key-scope FLIP',
  },
  ts_kanban: {
    path: '/app/ts_kanban.sui',
    url: '/components/ts_kanban.sui',
    kind: 'sui',
    tagText: 'TS .sui',
    tagClass: 'ftag ts',
    subtitle: 'TypeScript <script lang="ts"> .sui · same-line pub/sub + key-scope FLIP',
  },
  py_counter: {
    path: '/app/py_counter.sui',
    url: '/components/py_counter.sui',
    kind: 'sui',
    tagText: 'PY .sui',
    tagClass: 'ftag py',
    subtitle: 'Python 3.15 .sui counter · live tiered lossless hot reload + @shortcut',
  },
  ts_counter: {
    path: '/app/ts_counter.sui',
    url: '/components/ts_counter.sui',
    kind: 'sui',
    tagText: 'TS .sui',
    tagClass: 'ftag ts',
    subtitle: 'TypeScript <script lang="ts"> .sui counter · live tiered lossless hot reload',
  },
  app_tsx: {
    path: '/app/app.tsx',
    url: '/components/app.tsx',
    kind: 'tsx',
    tagText: 'React .tsx',
    tagClass: 'ftag tsx',
    subtitle: 'React .tsx hooks + Context nesting Python & TypeScript .sui components',
  },
};

// ── Syntax Highlighter (Python 3.15, TypeScript, CSS, .sui Template, React TSX) ───────────

function escHtml(s) {
  return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

const PY_KW = new Set([
  'def', 'class', 'return', 'if', 'elif', 'else', 'for', 'in', 'while', 'import', 'from',
  'as', 'global', 'nonlocal', 'not', 'and', 'or', 'is', 'None', 'True', 'False', 'pass',
  'break', 'continue', 'with', 'try', 'except', 'finally', 'raise', 'lambda', 'async', 'await',
  'match', 'case', 'yield', 'del',
]);

const TS_KW = new Set([
  'import', 'export', 'default', 'from', 'function', 'const', 'let', 'var', 'return',
  'if', 'else', 'for', 'while', 'type', 'interface', 'extends', 'implements', 'new',
  'true', 'false', 'null', 'undefined', 'void', 'number', 'string', 'boolean', 'any',
  'async', 'await', 'as', 'readonly', 'typeof', 'keyof',
]);

function highlightCodeTokens(src, lang) {
  const kw = lang === 'py' ? PY_KW : TS_KW;
  const re = lang === 'py'
    ? /(#[^\n]*|f?"""[\s\S]*?"""|f?'''[\s\S]*?'''|f?"(?:\\.|[^"\\\n])*"|f?'(?:\\.|[^'\\\n])*'|@\w+|\b\d+(?:\.\d+)?\b|\b[A-Za-z_]\w*\b)/g
    : /(\/\/[^\n]*|\/\*[\s\S]*?\*\/|`(?:\\.|[^`\\])*`|"(?:\\.|[^"\\\n])*"|'(?:\\.|[^'\\\n])*'|\b\d+(?:\.\d+)?\b|\b[A-Za-z_$][\w$]*\b)/g;

  let out = '';
  let last = 0;
  for (const m of src.matchAll(re)) {
    const idx = m.index;
    const tok = m[0];
    if (idx > last) out += escHtml(src.slice(last, idx));
    last = idx + tok.length;

    if (tok.startsWith('#') || tok.startsWith('//') || tok.startsWith('/*')) {
      out += `<span class="tok-com">${escHtml(tok)}</span>`;
    } else if (tok.startsWith('"') || tok.startsWith("'") || tok.startsWith('`') || tok.startsWith('f"') || tok.startsWith("f'")) {
      out += `<span class="tok-str">${escHtml(tok)}</span>`;
    } else if (tok.startsWith('@')) {
      out += `<span class="tok-dec">${escHtml(tok)}</span>`;
    } else if (/^\d/.test(tok)) {
      out += `<span class="tok-num">${escHtml(tok)}</span>`;
    } else if (kw.has(tok)) {
      out += `<span class="tok-kw">${escHtml(tok)}</span>`;
    } else if (/^[A-Z]/.test(tok)) {
      out += `<span class="tok-type">${escHtml(tok)}</span>`;
    } else if (src[last] === '(') {
      out += `<span class="tok-fn">${escHtml(tok)}</span>`;
    } else {
      out += escHtml(tok);
    }
  }
  if (last < src.length) out += escHtml(src.slice(last));
  return out;
}

function highlightCss(src) {
  const re = /(\/\*[\s\S]*?\*\/|@[a-z-]+|\.[A-Za-z_-][\w-]*|#[0-9a-fA-F]{3,8}\b|[a-z-]+(?=\s*:)|"(?:\\.|[^"\\])*"|\b\d+(?:\.\d+)?(?:px|rem|em|%|vh|vw|ms|s)?\b)/g;
  let out = '';
  let last = 0;
  for (const m of src.matchAll(re)) {
    const idx = m.index;
    const tok = m[0];
    if (idx > last) out += escHtml(src.slice(last, idx));
    last = idx + tok.length;
    if (tok.startsWith('/*')) out += `<span class="tok-com">${escHtml(tok)}</span>`;
    else if (tok.startsWith('@')) out += `<span class="tok-kw">${escHtml(tok)}</span>`;
    else if (tok.startsWith('.')) out += `<span class="tok-css-sel">${escHtml(tok)}</span>`;
    else if (tok.startsWith('#') || /^\d/.test(tok)) out += `<span class="tok-num">${escHtml(tok)}</span>`;
    else if (tok.startsWith('"')) out += `<span class="tok-str">${escHtml(tok)}</span>`;
    else out += `<span class="tok-css-prop">${escHtml(tok)}</span>`;
  }
  if (last < src.length) out += escHtml(src.slice(last));
  return out;
}

function highlightTemplate(src) {
  const re = /(<!--[\s\S]*?-->|\{[#:\/][a-z]+[^}]*\}|\{[^}]+\}|<\/?[#i:]?[A-Za-z_][\w.:-]*|\/?>|(?:on|bind|class|style|animate|out|use|x2):[A-Za-z_][\w.:|-]*|[A-Za-z_-]+(?==)|"(?:\\.|[^"\\])*")/g;
  let out = '';
  let last = 0;
  for (const m of src.matchAll(re)) {
    const idx = m.index;
    const tok = m[0];
    if (idx > last) out += escHtml(src.slice(last, idx));
    last = idx + tok.length;

    if (tok.startsWith('<!--')) out += `<span class="tok-com">${escHtml(tok)}</span>`;
    else if (/^\{[#:\/]/.test(tok)) out += `<span class="tok-ctrl">${escHtml(tok)}</span>`;
    else if (tok.startsWith('{')) out += `<span class="tok-expr">${escHtml(tok)}</span>`;
    else if (tok.startsWith('<') || tok === '>' || tok === '/>') out += `<span class="tok-tag">${escHtml(tok)}</span>`;
    else if (/^(?:on|bind|class|style|animate|out|use|x2):/.test(tok)) out += `<span class="tok-dir">${escHtml(tok)}</span>`;
    else if (tok.startsWith('"')) out += `<span class="tok-str">${escHtml(tok)}</span>`;
    else out += `<span class="tok-attr">${escHtml(tok)}</span>`;
  }
  if (last < src.length) out += escHtml(src.slice(last));
  return out;
}

function highlightSui(src) {
  const sectionRe = /(<script\b[^>]*>)([\s\S]*?)(<\/script>)|(<style\b[^>]*>)([\s\S]*?)(<\/style>)|(---\n[\s\S]*?\n---)/g;
  let out = '';
  let last = 0;
  for (const m of src.matchAll(sectionRe)) {
    const idx = m.index;
    if (idx > last) out += highlightTemplate(src.slice(last, idx));
    last = idx + m[0].length;

    if (m[1]) {
      const lang = /lang\s*=\s*["']ts["']/.test(m[1]) ? 'ts' : 'py';
      out += `<span class="tok-tag">${escHtml(m[1])}</span>${highlightCodeTokens(m[2], lang)}<span class="tok-tag">${escHtml(m[3])}</span>`;
    } else if (m[4]) {
      out += `<span class="tok-tag">${escHtml(m[4])}</span>${highlightCss(m[5])}<span class="tok-tag">${escHtml(m[6])}</span>`;
    } else if (m[7]) {
      out += `<span class="tok-com">${escHtml(m[7])}</span>`;
    }
  }
  if (last < src.length) out += highlightTemplate(src.slice(last));
  return out;
}

function syncEditorVisuals(filePath) {
  const text = hrEditor.value;
  codeHighlight.innerHTML = (filePath.endsWith('.sui') ? highlightSui(text) : highlightCodeTokens(text, 'ts')) + '\n';
  const lineCount = text.split('\n').length;
  let nums = '';
  for (let i = 1; i <= lineCount; i++) nums += i + '\n';
  gutterEl.textContent = nums;
}

hrEditor.addEventListener('scroll', () => {
  codeHighlight.scrollTop = hrEditor.scrollTop;
  codeHighlight.scrollLeft = hrEditor.scrollLeft;
  gutterEl.scrollTop = hrEditor.scrollTop;
});

// ── Draggable Godbolt Splitter ────────────────────────────────────────────────────────────

let dragging = false;
splitterEl.addEventListener('mousedown', () => {
  dragging = true;
  splitterEl.classList.add('dragging');
  document.body.style.userSelect = 'none';
});
window.addEventListener('mousemove', (ev) => {
  if (!dragging) return;
  const pct = Math.min(75, Math.max(25, (ev.clientX / window.innerWidth) * 100));
  outputPaneEl.style.width = `${pct}%`;
});
window.addEventListener('mouseup', () => {
  if (!dragging) return;
  dragging = false;
  splitterEl.classList.remove('dragging');
  document.body.style.userSelect = '';
});

// ── Telemetry & Boot ──────────────────────────────────────────────────────────────────────

function renderTelemetry(stats) {
  const pills = [
    `inst:${stats.mountedInstances ?? 0}`,
    `slots:${stats.activeSlots ?? 0}`,
    `topics:${stats.pubsubTopics ?? 0}`,
    `pubs:${stats.pubsubPublishes ?? 0}`,
    `creates:${stats.domCreates ?? 0}`,
    `moves:${stats.domMoves ?? 0}`,
    `setText:${stats.domSetText ?? 0}`,
  ];
  telemetryEl.innerHTML = pills.map((p) => `<span class="t-pill">${p}</span>`).join('');
  const tierPart = stats.lastReloadTier ? ` · ${stats.lastReloadTier}` : '';
  lastOpsBadge.textContent = `last patch: ${stats.lastOpsCount ?? 0} ops${tierPart}`;
}

async function fetchText(url) {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`Failed to fetch ${url}: ${res.status}`);
  return res.text();
}

async function main() {
  const host = await createUiHost({
    moduleUrl: '/x2-browser.js',
    mountEl,
    onTelemetry: renderTelemetry,
    onError(msg) {
      hrStatus.textContent = `Boundary caught error (live state preserved): ${msg}`;
      hrStatus.className = 'hr-status err';
    },
  });

  await host.init();

  const sources = new Map();
  const entries = Object.entries(IMPLS);
  const [statusPillSrc, ...fetched] = await Promise.all([
    fetchText('/components/status_pill.sui'),
    ...entries.map(([, cfg]) => fetchText(cfg.url)),
  ]);
  await host.writeFile('/app/status_pill.sui', statusPillSrc);
  for (let i = 0; i < entries.length; i++) {
    const [, cfg] = entries[i];
    sources.set(cfg.path, fetched[i]);
    await host.writeFile(cfg.path, fetched[i]);
  }

  let activeKey = 'kanban';

  async function mountImpl(key) {
    activeKey = key;
    const cfg = IMPLS[key];
    for (const btn of implTabsEl.querySelectorAll('.itab')) {
      btn.classList.toggle('active', btn.dataset.impl === key);
    }
    sourceFilenameEl.textContent = cfg.path;
    sourceLangTagEl.textContent = cfg.tagText;
    sourceLangTagEl.className = cfg.tagClass;
    outputSubtitle.textContent = cfg.subtitle;

    const src = sources.get(cfg.path) ?? '';
    hrEditor.value = src;
    syncEditorVisuals(cfg.path);

    mountEl.innerHTML = '';
    if (cfg.kind === 'sui') {
      await host.mountSui(cfg.path, src);
    } else {
      await host.mountTsx(cfg.path);
    }
    hrStatus.textContent = `Mounted ${cfg.path} on Left · edit Right to hot-reload live!`;
    hrStatus.className = 'hr-status info';
  }

  await mountImpl('kanban');

  let tsxRev = 0;

  async function applyHotReload(source) {
    const cfg = IMPLS[activeKey];
    sources.set(cfg.path, source);
    if (hrEditor.value !== source) hrEditor.value = source;
    syncEditorVisuals(cfg.path);
    await host.writeFile(cfg.path, source);

    if (cfg.kind === 'sui') {
      const res = await host.reloadSui(cfg.path, source);
      if (res.error) {
        hrStatus.textContent = `[${cfg.path}] tier=${res.tier} | live state preserved: ${res.error}`;
        hrStatus.className = 'hr-status err';
      } else {
        hrStatus.textContent = `[${cfg.path}] Hot reloaded: tier=${res.tier}, instances=${res.instances}, domOps=${res.ops?.length ?? 0}`;
        hrStatus.className = 'hr-status';
      }
    } else {
      try {
        tsxRev += 1;
        const revPath = `/app/app_rev_${tsxRev}.tsx`;
        await host.writeFile(revPath, source);
        mountEl.innerHTML = '';
        await host.mountTsx(revPath);
        hrStatus.textContent = `[${cfg.path}] Recompiled & mounted TSX rev #${tsxRev} cleanly`;
        hrStatus.className = 'hr-status';
      } catch (err) {
        hrStatus.textContent = `[${cfg.path}] TSX error: ${String(err)}`;
        hrStatus.className = 'hr-status err';
      }
    }
  }

  // Top bar tabs switch BOTH Output (Left) and Source (Right)
  implTabsEl.addEventListener('click', (ev) => {
    const btn = ev.target.closest('.itab');
    if (btn && btn.dataset.impl && btn.dataset.impl !== activeKey) {
      clearTimeout(autoTimer);
      void mountImpl(btn.dataset.impl);
    }
  });

  // Live syntax highlighting + debounced auto hot-reload on edit
  let autoTimer = null;
  hrEditor.addEventListener('input', () => {
    const cfg = IMPLS[activeKey];
    sources.set(cfg.path, hrEditor.value);
    syncEditorVisuals(cfg.path);
    if (autoChk.checked && cfg.kind === 'sui') {
      clearTimeout(autoTimer);
      autoTimer = setTimeout(() => {
        void applyHotReload(hrEditor.value);
      }, 250);
    }
  });

  // Tab inserts 2 spaces; Cmd/Ctrl+S hot-reloads immediately
  hrEditor.addEventListener('keydown', (ev) => {
    if ((ev.metaKey || ev.ctrlKey) && ev.key.toLowerCase() === 's') {
      ev.preventDefault();
      clearTimeout(autoTimer);
      void applyHotReload(hrEditor.value);
      return;
    }
    if (ev.key === 'Tab') {
      ev.preventDefault();
      const start = hrEditor.selectionStart;
      const end = hrEditor.selectionEnd;
      hrEditor.value = hrEditor.value.slice(0, start) + '  ' + hrEditor.value.slice(end);
      hrEditor.selectionStart = hrEditor.selectionEnd = start + 2;
      sources.set(IMPLS[activeKey].path, hrEditor.value);
      syncEditorVisuals(IMPLS[activeKey].path);
    }
  });

  fullscreenBtn.addEventListener('click', () => {
    const fs = workspaceEl.classList.toggle('code-fullscreen');
    fullscreenBtn.textContent = fs ? '⤡' : '⤢';
  });

  document.getElementById('btn-hr-apply').addEventListener('click', () => {
    clearTimeout(autoTimer);
    void applyHotReload(hrEditor.value);
  });

  document.getElementById('btn-hr-style').addEventListener('click', () => {
    const cur = hrEditor.value;
    let next = cur;
    if (activeKey === 'kanban') {
      next = cur.includes('#a5b4fc')
        ? cur.replace('#a5b4fc', '#f472b6').replace('rgba(99, 102, 241, 0.18)', 'rgba(244, 114, 182, 0.22)')
        : cur.replace('#f472b6', '#a5b4fc').replace('rgba(244, 114, 182, 0.22)', 'rgba(99, 102, 241, 0.18)');
    } else if (activeKey === 'ts_kanban') {
      next = cur.includes('#38bdf8')
        ? cur.replace('#38bdf8', '#f472b6').replace('rgba(56, 189, 248, 0.18)', 'rgba(244, 114, 182, 0.22)')
        : cur.replace('#f472b6', '#38bdf8').replace('rgba(244, 114, 182, 0.22)', 'rgba(56, 189, 248, 0.18)');
    } else if (activeKey === 'py_counter') {
      next = cur.includes('#facc15')
        ? cur.replaceAll('#facc15', '#f472b6')
        : cur.replaceAll('#f472b6', '#facc15');
    } else if (activeKey === 'ts_counter') {
      next = cur.includes('#38bdf8')
        ? cur.replace('#38bdf8', '#f472b6')
        : cur.replace('#f472b6', '#38bdf8');
    }
    void applyHotReload(next);
  });

  document.getElementById('btn-hr-tpl').addEventListener('click', () => {
    const cur = hrEditor.value;
    let next = cur;
    if (activeKey === 'kanban') {
      next = cur.includes('Live Python Todo ({len(todo)})')
        ? cur.replace('Live Python Todo ({len(todo)})', 'Todo ({len(todo)})')
        : cur.replace('Todo ({len(todo)})', 'Live Python Todo ({len(todo)})');
    } else if (activeKey === 'ts_kanban') {
      next = cur.includes('Live TS Todo ({todo.length})')
        ? cur.replace('Live TS Todo ({todo.length})', 'Todo ({todo.length})')
        : cur.replace('Todo ({todo.length})', 'Live TS Todo ({todo.length})');
    } else if (activeKey === 'py_counter' || activeKey === 'ts_counter') {
      next = cur.includes('Live Hot-Reloaded Value: {count}')
        ? cur.replace('Live Hot-Reloaded Value: {count}', 'Value: {count}')
        : cur.replace('Value: {count}', 'Live Hot-Reloaded Value: {count}');
    }
    void applyHotReload(next);
  });

  document.getElementById('btn-hr-script').addEventListener('click', () => {
    const cur = hrEditor.value;
    let next = cur;
    if (activeKey === 'kanban') {
      next = cur.includes('cursor += 10')
        ? cur.replace('cursor += 10', 'cursor += 1')
        : cur.replace('cursor += 1', 'cursor += 10');
    } else if (activeKey === 'ts_kanban') {
      next = cur.includes('cursor += 10;')
        ? cur.replace('cursor += 10;', 'cursor += 1;')
        : cur.replace('cursor += 1;', 'cursor += 10;');
    } else if (activeKey === 'py_counter') {
      next = cur.includes('count += step * 10')
        ? cur.replace('count += step * 10', 'count += step')
        : cur.replace('count += step', 'count += step * 10');
    } else if (activeKey === 'ts_counter') {
      next = cur.includes('count += step * 10;')
        ? cur.replace('count += step * 10;', 'count += step;')
        : cur.replace('count += step;', 'count += step * 10;');
    }
    void applyHotReload(next);
  });

  document.getElementById('btn-hr-broken').addEventListener('click', () => {
    const broken = (activeKey === 'ts_counter' || activeKey === 'ts_kanban')
      ? '<script lang="ts">\nfunction broken( {\n</script><div>bad</div>'
      : '<script>\ndef broken(:\n</script><div>bad</div>';
    void applyHotReload(broken);
  });
}

main().catch((err) => {
  mountEl.innerHTML = `<div class="boot-banner" style="color:#f87171">Boot failed: ${String(err)}</div>`;
  console.error(err);
});
