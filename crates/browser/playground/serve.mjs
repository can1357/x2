import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { Readable } from 'node:stream';

const here = import.meta.dir;
const target = process.env.CARGO_TARGET_DIR ?? join(here, '../../../target');
const artifacts = resolve(target, 'wasm32-unknown-emscripten/release');
const glue = Bun.file(join(artifacts, 'x2-browser.js'));
const wasm = Bun.file(join(artifacts, 'x2_browser.wasm'));
if (!(await glue.exists()) || !(await wasm.exists())) {
  throw new Error('Build x2 first: cargo build --release --target wasm32-unknown-emscripten -p x2-browser');
}

const wasmTools = Bun.which('wasm-tools');
if (!wasmTools) throw new Error('Install wasm-tools and put it on PATH to show the runtime disassembly');

const sections = [
  { name: 'Interpreter entry', file: '/entry.wat', symbol: '$x2_browser_run' },
  { name: 'Compiler entry', file: '/compiler.wat', symbol: '$x2_browser_compile' },
  { name: 'VM dispatch entry', file: '/dispatch.wat', symbol: '$vm::dispatch::execute' },
  { name: 'Integer arithmetic', file: '/integer.wat', symbol: '$vm::ops::arith::int_binary' },
];

function printWasm() {
  return Bun.spawn([wasmTools, 'print', '--name-unnamed', wasm.name], {
    stdout: 'pipe', stderr: 'inherit',
  });
}

async function readSections() {
  const printer = printWasm();
  const bodies = new Map();
  let body;
  const lines = createInterface({ input: Readable.fromWeb(printer.stdout), crlfDelay: Infinity });
  for await (const line of lines) {
    // wasm-tools indents top-level declarations by two spaces and instructions by four or more.
    if (line.startsWith('  (')) {
      const section = sections.find(({ symbol }) => line.startsWith(`  (func ${symbol} `));
      body = section ? [line] : undefined;
      if (section) bodies.set(section.file, body);
    } else {
      body?.push(line);
      if (line === '  )' && body) {
        body = undefined;
        if (bodies.size === sections.length) {
          // All these bodies are complete; don't parse the rest of the full-module listing.
          printer.kill();
          await printer.exited;
          return bodies;
        }
      }
    }
  }
  if (await printer.exited !== 0 || !bodies.has('/entry.wat')) {
    throw new Error('Could not disassemble x2_browser_run from the browser build');
  }
  return bodies;
}

const bundle = await Bun.build({ entrypoints: [join(here, 'app.mjs')], target: 'browser', minify: true });
if (!bundle.success) throw new AggregateError(bundle.logs, 'Could not bundle the playground');
let disassembly;
function excerpts() {
  return disassembly ??= readSections();
}
const files = new Map([
  ['/', Bun.file(join(here, 'index.html'), { type: 'text/html; charset=utf-8' })],
  ['/app.js', bundle.outputs[0]],
  ['/style.css', Bun.file(join(here, 'style.css'), { type: 'text/css; charset=utf-8' })],
  ['/worker.mjs', Bun.file(join(here, 'worker.mjs'), { type: 'text/javascript; charset=utf-8' })],
  ['/x2.mjs', Bun.file(join(here, '../x2.mjs'), { type: 'text/javascript; charset=utf-8' })],
  ['/x2-browser.js', glue],
  ['/x2_browser.wasm', wasm],
]);
const watHeaders = { 'content-type': 'text/plain; charset=utf-8' };
const server = Bun.serve({
  hostname: '127.0.0.1',
  port: Number(process.env.PORT ?? 8080),
  idleTimeout: 60,
  async fetch(request) {
    const path = new URL(request.url).pathname;
    if (path === '/wasm.json') {
      const bodies = await excerpts();
      return Response.json(sections.filter(({ file }) => bodies.has(file))
        .map(({ name, file }) => ({ name, file })));
    }
    if (path === '/runtime.wat') {
      const printer = printWasm();
      request.signal.addEventListener('abort', () => printer.kill(), { once: true });
      return new Response(printer.stdout, { headers: {
        ...watHeaders,
        'content-disposition': 'attachment; filename="x2-runtime.wat"',
      } });
    }
    if (sections.some(({ file }) => path === file)) {
      const body = (await excerpts()).get(path);
      if (body) return new Response(body.join('\n') + '\n', { headers: watHeaders });
    }
    const file = files.get(path);
    return file ? new Response(file) : new Response('Not found', { status: 404 });
  },
});
console.log(`x2 playground: ${server.url}`);
