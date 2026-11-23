"use strict";
// Node side of micro_worker, the reference for JavaScript and TypeScript programs: the same
// protocol as micro_worker_child.py. No benchmark data travels over stdin or stdout.
//
// Each request runs the source as `node FILE` would: a CommonJS module, its body a fresh function
// of the module wrapper's parameters (TypeScript with its types stripped first). A run ends when
// the event loop drains, so timers, I/O and promises the program starts count toward it.

const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { createRequire, stripTypeScriptTypes } = require("node:module");

const [descriptor, length, metric, , file, ...args] = process.argv.slice(2);
const fd = Number(descriptor);
const typescript = /\.[cm]?ts$/i.test(file);
const WRAPPER = ["exports", "require", "module", "__filename", "__dirname"];
const clock = metric === "cpu"
  ? () => { const { user, system } = process.cpuUsage(); return BigInt(user + system) * 1000n; }
  : () => process.hrtime.bigint();

/** Up to `size` bytes from the control FD; fewer only at end of file. */
function read(size) {
  const buffer = Buffer.alloc(size);
  let filled = 0;
  while (filled < size) {
    const got = fs.readSync(fd, buffer, filled, size - filled, null);
    if (got === 0) break;
    filled += got;
  }
  return buffer.subarray(0, filled);
}

const source = read(Number(length));
if (source.length !== Number(length)) throw new Error("incomplete benchmark source");
const text = source.toString("utf8");
const argv = [process.argv[0], file, ...args];
const cwd = process.cwd();
let running = null; // [start, compiled] of the run whose event loop has not drained yet

/** Wait for the next request, then compile and start one run; returns at end of requests. */
function serve() {
  if (read(1).length === 0) return;
  process.argv = argv.slice();
  process.chdir(cwd);
  const start = clock();
  const body = vm.compileFunction(typescript ? stripTypeScriptTypes(text) : text, WRAPPER, { filename: file });
  const compiled = clock();
  running = [start, compiled];
  const module = { exports: {} };
  body.call(module.exports, module.exports, createRequire(file), module, file, path.dirname(file));
}

process.on("beforeExit", () => {
  if (running === null) return;
  const finished = clock();
  const [start, compiled] = running;
  running = null;
  const reply = Buffer.alloc(16);
  reply.writeBigUInt64BE(compiled - start, 0);
  reply.writeBigUInt64BE(finished - compiled, 8);
  fs.writeSync(fd, reply);
  setImmediate(serve);
});

setImmediate(serve);
