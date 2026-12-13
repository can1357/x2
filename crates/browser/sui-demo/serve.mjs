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

const filePaths = new Map([
  ['/', [join(here, 'index.html'), 'text/html; charset=utf-8']],
  ['/style.css', [join(here, 'style.css'), 'text/css; charset=utf-8']],
  ['/boot.mjs', [join(here, 'boot.mjs'), 'text/javascript; charset=utf-8']],
  ['/x2-ui-host.mjs', [join(here, 'x2-ui-host.mjs'), 'text/javascript; charset=utf-8']],
  ['/components/app.tsx', [join(here, 'components/app.tsx'), 'text/plain; charset=utf-8']],
  ['/components/kanban.sui', [join(here, 'components/kanban.sui'), 'text/plain; charset=utf-8']],
  ['/components/ts_kanban.sui', [join(here, 'components/ts_kanban.sui'), 'text/plain; charset=utf-8']],
  ['/components/py_counter.sui', [join(here, 'components/py_counter.sui'), 'text/plain; charset=utf-8']],
  ['/components/ts_counter.sui', [join(here, 'components/ts_counter.sui'), 'text/plain; charset=utf-8']],
  ['/components/status_pill.sui', [join(here, 'components/status_pill.sui'), 'text/plain; charset=utf-8']],
  ['/x2-browser.js', [join(artifacts, 'x2-browser.js'), 'text/javascript; charset=utf-8']],
  ['/x2_browser.wasm', [join(artifacts, 'x2_browser.wasm'), 'application/wasm']],
]);

const server = Bun.serve({
  hostname: '127.0.0.1',
  port: Number(process.env.PORT ?? 8090),
  fetch(request) {
    const path = new URL(request.url).pathname;
    const entry = filePaths.get(path);
    if (!entry) return new Response('Not found', { status: 404 });
    const [filePath, contentType] = entry;
    return new Response(Bun.file(filePath, { type: contentType }), {
      headers: {
        'Content-Type': contentType,
        'Cache-Control': 'no-store',
      },
    });
  },
});

console.log(`x2.ui WASM demo: ${server.url}`);
