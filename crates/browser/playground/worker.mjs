import { createInterpreter } from '/x2.mjs';

const OUTPUT_LIMIT = 64 * 1024;
const OUTPUT_BATCH = 2048;
let interpreter;
let write;

function getInterpreter() {
  return interpreter ??= createInterpreter(undefined, {
    stdout: (line) => write?.('stdout', line),
    stderr: (line) => write?.('stderr', line),
  });
}

function createOutput(id) {
  let chunks = [];
  let buffered = 0;
  let remaining = OUTPUT_LIMIT;
  let timer;
  let truncated = false;

  function flush() {
    clearTimeout(timer);
    timer = undefined;
    if (chunks.length === 0) return;
    self.postMessage({ id, kind: 'output', chunks });
    chunks = [];
    buffered = 0;
  }

  function append(stream, line) {
    if (truncated) return;
    const first = remaining === OUTPUT_LIMIT;
    const text = `${line}\n`;
    const last = chunks.at(-1);
    const kept = text.slice(0, remaining);
    if (last?.stream === stream) last.text += kept;
    else if (kept) chunks.push({ stream, text: kept });
    remaining -= kept.length;
    buffered += kept.length;
    if (kept.length < text.length) {
      chunks.push({ stream: 'system', text: '\n[Console output truncated.]\n' });
      truncated = true;
    }
    // Deliver the first line even when the guest does not yield after printing it.
    if (first || truncated || buffered >= OUTPUT_BATCH) flush();
    else timer ??= setTimeout(flush, 40);
  }

  return { append, flush };
}

// The UI sends one job at a time; Stop terminates this worker even if Wasm never yields.
self.addEventListener('message', async ({ data: { id, type, language, source } }) => {
  const output = type === 'run' ? createOutput(id) : undefined;
  write = output?.append;
  try {
    const instance = await getInterpreter();
    const result = output
      ? { status: await instance.run(source, { language }) }
      : await instance.compile(source, { language });
    output?.flush();
    self.postMessage({ id, kind: 'result', ...result });
  } catch (error) {
    interpreter = undefined;
    output?.flush();
    self.postMessage({ id, kind: 'error', message: String(error) });
  } finally {
    write = undefined;
  }
});
