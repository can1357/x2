import { join, resolve } from 'node:path';

const here = import.meta.dir;
const target = process.env.CARGO_TARGET_DIR ?? join(here, '../../../target');
const artifacts = resolve(target, 'wasm32-unknown-emscripten/release');
const glue = Bun.file(join(artifacts, 'x2-browser.js'));
const wasm = Bun.file(join(artifacts, 'x2_browser.wasm'));

if (!(await glue.exists()) || !(await wasm.exists())) {
  throw new Error(
    'Build x2-browser first:\n' +
    '  EMSYSROOT="$(em-config CACHE)/sysroot"\n' +
    '  BINDGEN_EXTRA_CLANG_ARGS="--sysroot=$EMSYSROOT -I$EMSYSROOT/include" \\\n' +
    '    cargo build --release --target wasm32-unknown-emscripten -p x2-browser',
  );
}

const files = new Map([
  ['/', Bun.file(join(here, 'index.html'), { type: 'text/html; charset=utf-8' })],
  ['/style.css', Bun.file(join(here, 'style.css'), { type: 'text/css; charset=utf-8' })],
  ['/boot.mjs', Bun.file(join(here, 'boot.mjs'), { type: 'text/javascript; charset=utf-8' })],
  ['/x2-ui-host.mjs', Bun.file(join(here, 'x2-ui-host.mjs'), { type: 'text/javascript; charset=utf-8' })],
  ['/components/app.tsx', Bun.file(join(here, 'components/app.tsx'), { type: 'text/plain; charset=utf-8' })],
  ['/components/kanban.sui', Bun.file(join(here, 'components/kanban.sui'), { type: 'text/plain; charset=utf-8' })],
  ['/components/ts_counter.sui', Bun.file(join(here, 'components/ts_counter.sui'), { type: 'text/plain; charset=utf-8' })],
  ['/components/status_pill.sui', Bun.file(join(here, 'components/status_pill.sui'), { type: 'text/plain; charset=utf-8' })],
  ['/x2-browser.js', glue],
  ['/x2_browser.wasm', wasm],
]);

const server = Bun.serve({
  hostname: '127.0.0.1',
  port: Number(process.env.PORT ?? 8090),
  fetch(request) {
    const path = new URL(request.url).pathname;
    const file = files.get(path);
    return file ? new Response(file) : new Response('Not found', { status: 404 });
  },
});

console.log(`x2.ui WASM demo: ${server.url}`);
