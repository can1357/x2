import { basicSetup } from 'codemirror';
import { EditorState } from '@codemirror/state';
import { EditorView } from '@codemirror/view';
import { python } from '@codemirror/lang-python';
import { javascript } from '@codemirror/lang-javascript';
import { oneDark } from '@codemirror/theme-one-dark';

const examples = {
  py: `def fibonacci(n):
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a

for i in range(10):
    print("fib", i, fibonacci(i))
`,
  js: `function fibonacci(n) {
  let a = 0;
  let b = 1;
  for (let i = 0; i < n; i += 1) {
    const next = a + b;
    a = b;
    b = next;
  }
  return a;
}

for (let i = 0; i < 10; i += 1) {
  console.log("fib", i, fibonacci(i));
}
`,
};

const $ = (id) => document.getElementById(id);
const languageSelect = $('language');
const runButton = $('run');
const stopButton = $('stop');
const runStatus = $('run-status');
const compileStatus = $('compile-status');
const bytecode = $('bytecode');
const consoleOutput = $('console-output');
const watSelect = $('wat-function');
const watStatus = $('wat-status');
const wat = $('wat');

let language = 'py';
let revision = 0;
let nextJobId = 0;
let compileTimer;
let compileDue = false;
let queuedRun;
let activeJob;
let worker;

const editorTheme = EditorView.theme({
  '&': { height: '100%', backgroundColor: 'var(--code)', fontSize: '.875rem' },
  '.cm-scroller': { fontFamily: 'var(--mono)', lineHeight: '1.6' },
  '.cm-content, .cm-gutter': { paddingBlock: '.65rem' },
  '.cm-content': { paddingInline: '.35rem' },
  '.cm-gutters': { backgroundColor: 'var(--code)', borderRight: '1px solid var(--border)' },
  '&.cm-focused': { outline: '2px solid var(--link)', outlineOffset: '-2px' },
}, { dark: true });

function createEditorState(lang) {
  return EditorState.create({
    doc: examples[lang],
    extensions: [
      basicSetup,
      editorTheme,
      oneDark,
      lang === 'py' ? python() : javascript(),
      EditorView.contentAttributes.of({ 'aria-label': `${lang === 'py' ? 'Python' : 'JavaScript'} source code` }),
      EditorView.updateListener.of((update) => {
        if (update.docChanged) scheduleCompile(350);
      }),
    ],
  });
}

const drafts = new Map();
const editor = new EditorView({ state: createEditorState(language), parent: $('editor') });

function setStatus(element, text, isError = false) {
  element.textContent = text;
  element.dataset.error = String(isError);
}

function appendOutput(chunks) {
  const follow = consoleOutput.scrollHeight - consoleOutput.scrollTop - consoleOutput.clientHeight < 24;
  const fragment = document.createDocumentFragment();
  for (const { stream, text } of chunks) {
    const span = document.createElement('span');
    if (stream === 'stderr') span.className = 'error-output';
    if (stream === 'system') span.className = 'system-output';
    span.textContent = text;
    fragment.append(span);
  }
  consoleOutput.append(fragment);
  if (follow) consoleOutput.scrollTop = consoleOutput.scrollHeight;
}

function enableRun(isRunning) {
  runButton.disabled = isRunning;
  stopButton.disabled = !isRunning;
}

function scheduleCompile(delay) {
  revision += 1;
  clearTimeout(compileTimer);
  compileDue = false;
  bytecode.textContent = '';
  setStatus(compileStatus, 'Waiting to compile…');
  compileTimer = setTimeout(() => {
    compileDue = true;
    if (activeJob?.type === 'run') setStatus(compileStatus, 'Waiting for the current run…');
    dispatchJob();
  }, delay);
}

function dispatchJob() {
  if (activeJob) return;
  if (queuedRun) {
    activeJob = queuedRun;
    queuedRun = undefined;
    setStatus(runStatus, `Running ${activeJob.language === 'py' ? 'Python' : 'JavaScript'}…`);
    if (compileDue) setStatus(compileStatus, 'Waiting for the current run…');
  } else if (compileDue) {
    compileDue = false;
    activeJob = { type: 'compile', id: ++nextJobId, revision, language, source: editor.state.doc.toString() };
    setStatus(compileStatus, 'Compiling…');
  } else {
    return;
  }

  try {
    worker ??= createWorker();
    worker.postMessage(activeJob);
  } catch (error) {
    workerFailed(error.message);
  }
}

function createWorker() {
  const instance = new Worker('/worker.mjs', { type: 'module' });
  instance.addEventListener('message', ({ data }) => {
    if (worker !== instance || activeJob?.id !== data.id) return;
    if (data.kind === 'output') {
      appendOutput(data.chunks);
      return;
    }

    const job = activeJob;
    activeJob = undefined;
    if (job.type === 'run') {
      enableRun(false);
      if (data.kind === 'error') {
        setStatus(runStatus, 'Run failed', true);
        appendOutput([{ stream: 'stderr', text: `${data.message}\n` }]);
      } else {
        setStatus(runStatus, `Exited with status ${data.status}`, data.status !== 0);
      }
    } else if (job.revision === revision) {
      if (data.kind === 'error') {
        setStatus(compileStatus, 'Compilation unavailable', true);
        bytecode.textContent = data.message;
      } else {
        bytecode.textContent = [data.bytecode, data.diagnostics].filter(Boolean).join('\n');
        setStatus(compileStatus, data.status === 0 ? 'Compiled' : `Compilation failed (status ${data.status})`, data.status !== 0);
      }
    }
    dispatchJob();
  });
  instance.addEventListener('error', (event) => {
    if (worker === instance) {
      event.preventDefault();
      workerFailed(event.message || 'Could not load the interpreter worker');
    }
  });
  instance.addEventListener('messageerror', () => {
    if (worker === instance) workerFailed('Could not read the interpreter worker response');
  });
  return instance;
}

function workerFailed(message) {
  worker?.terminate();
  worker = undefined;
  if (activeJob?.type === 'run' || queuedRun) {
    enableRun(false);
    setStatus(runStatus, 'Interpreter unavailable', true);
    appendOutput([{ stream: 'stderr', text: `${message}\n` }]);
  }
  if (activeJob?.revision === revision || compileDue) {
    setStatus(compileStatus, 'Compilation unavailable', true);
    bytecode.textContent = message;
  }
  activeJob = undefined;
  queuedRun = undefined;
  compileDue = false;
}

function run() {
  if (runButton.disabled) return;
  consoleOutput.textContent = '';
  enableRun(true);
  queuedRun = { type: 'run', id: ++nextJobId, language, source: editor.state.doc.toString() };
  setStatus(runStatus, 'Queued after compilation…');
  dispatchJob();
}

runButton.addEventListener('click', run);
stopButton.addEventListener('click', () => {
  if (activeJob?.type === 'run') {
    worker.terminate();
    worker = undefined;
    activeJob = undefined;
  }
  queuedRun = undefined;
  enableRun(false);
  setStatus(runStatus, 'Stopped');
  appendOutput([{ stream: 'system', text: 'Execution stopped.\n' }]);
  dispatchJob();
});

document.addEventListener('keydown', (event) => {
  if (event.key !== 'Enter' || (!event.ctrlKey && !event.metaKey) || event.altKey || event.isComposing) return;
  event.preventDefault();
  if (!event.repeat) run();
});

languageSelect.value = language;
languageSelect.addEventListener('change', () => {
  drafts.set(language, editor.state);
  language = languageSelect.value;
  editor.setState(drafts.get(language) ?? createEditorState(language));
  scheduleCompile(0);
});

const tabs = [...document.querySelectorAll('[role="tab"]')];
function activateTab(tab) {
  for (const item of tabs) {
    const selected = item === tab;
    item.setAttribute('aria-selected', String(selected));
    item.tabIndex = selected ? 0 : -1;
    $(item.getAttribute('aria-controls')).hidden = !selected;
  }
  if (tab.id === 'wat-tab') loadWatIndex();
}

for (const [index, tab] of tabs.entries()) {
  tab.addEventListener('click', () => activateTab(tab));
  tab.addEventListener('keydown', (event) => {
    let next;
    if (event.key === 'ArrowLeft') next = (index + tabs.length - 1) % tabs.length;
    if (event.key === 'ArrowRight') next = (index + 1) % tabs.length;
    if (event.key === 'Home') next = 0;
    if (event.key === 'End') next = tabs.length - 1;
    if (next === undefined) return;
    event.preventDefault();
    tabs[next].focus();
    activateTab(tabs[next]);
  });
}

let watIndexPending = false;
let watIndexLoaded = false;
let watRequest;

async function fetchAsset(path, options) {
  const response = await fetch(path, options);
  if (!response.ok) throw new Error(`HTTP ${response.status} for ${path}`);
  return response;
}

async function loadWatIndex() {
  if (watIndexPending || watIndexLoaded) return;
  watIndexPending = true;
  setStatus(watStatus, 'Loading runtime function index…');
  try {
    const entries = await (await fetchAsset('/wasm.json')).json();
    const options = document.createDocumentFragment();
    for (const { name, file } of entries) options.append(new Option(name, file));
    watSelect.replaceChildren(options);
    watIndexLoaded = true;
    watSelect.disabled = entries.length === 0;
    if (entries.length) loadWatFunction();
    else setStatus(watStatus, 'No runtime function excerpts in the index.');
  } catch (error) {
    setStatus(watStatus, `Could not load runtime WAT: ${error.message}`, true);
  } finally {
    watIndexPending = false;
  }
}

async function loadWatFunction() {
  watRequest?.abort();
  const request = new AbortController();
  watRequest = request;
  wat.textContent = '';
  setStatus(watStatus, 'Loading disassembly…');
  try {
    const response = await fetchAsset(watSelect.value, { signal: request.signal });
    const listing = await response.text();
    if (watRequest === request) {
      wat.textContent = listing;
      setStatus(watStatus, '');
    }
  } catch (error) {
    if (!request.signal.aborted) setStatus(watStatus, `Could not load function disassembly: ${error.message}`, true);
  }
}

watSelect.addEventListener('change', loadWatFunction);
scheduleCompile(0);
