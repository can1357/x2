"use strict";
// JavaScript side of micro_worker, the reference for JavaScript and TypeScript programs under node
// or bun: the same protocol as micro_worker_child.py. No benchmark data travels over stdin or
// stdout.
//
// Each request runs the source as `node FILE` would: a CommonJS module, its body a fresh function
// of the module wrapper's parameters (TypeScript with its types stripped first: node's
// stripTypeScriptTypes, or under bun the transpiler `bun FILE` uses). A run ends when the event
// loop drains, so timers, I/O and promises the program starts count toward it.
//
// V8 keeps every compiled source in a per-isolate compilation cache (JavaScriptCore a per-VM code
// cache), so compiling the same text again costs a lookup, not a parse. Each request therefore
// appends a comment naming the request after stripping types (Bun's transpiler drops comments),
// and every timed compilation parses and compiles the program as the first one did.
//
// Counting instructions, the parent reads this process's counter instead: `mark` writes a byte
// before and after compilation and blocks until the parent, having read the counter, writes one
// back; execution ends at the DONE byte. Each phase carries the fixed tail and head of one
// handshake (`writeSync` returning, `readSync` blocking). The `cpu` clock is the process's own
// user plus system time: node has no reading of its children's, and no JavaScript program here
// starts any.

const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");
const { createRequire, stripTypeScriptTypes } = require("node:module");

const [descriptor, metric] = process.argv.slice(2);
const fd = Number(descriptor);
const WRAPPER = ["exports", "require", "module", "__filename", "__dirname"];
const transpiler = typeof Bun === "undefined" ? null : new Bun.Transpiler({ loader: "ts" });
const stripTypes = transpiler === null ? stripTypeScriptTypes : (text) => transpiler.transformSync(text);
const counting = metric === "instructions";
const clock = counting
  ? () => 0n
  : metric === "cpu"
    ? () => { const { user, system } = process.cpuUsage(); return BigInt(user + system) * 1000n; }
    : () => process.hrtime.bigint();
const ack = Buffer.alloc(1);
const DONE = Buffer.from([1]); // counting: the run finished, in place of the two durations

/** A compilation boundary: the clock, or when counting a handshake with the parent. */
function mark() {
  if (!counting) return clock();
  fs.writeSync(fd, ack);
  if (fs.readSync(fd, ack, 0, 1, null) !== 1) throw new Error("benchmark parent went away");
  return 0n;
}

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

const runtime = process.argv[0];
const baselineEnv = { ...process.env };
const baselineCwd = process.cwd();
const baselineArgv = process.argv.slice();
let running = null; // [start, compiled] of the run whose event loop has not drained yet
let requests = 0; // requests served, naming each compiled text apart from the cached ones

/** Wait for the next request, then compile and start one run; returns at end of requests. */
function serve() {
  const header = read(8);
  if (header.length === 0) return;
  if (header.length !== 8) throw new Error("incomplete benchmark metadata length");
  const metadataLength = Number(header.readBigUInt64BE());
  const metadata = read(metadataLength);
  if (metadata.length !== metadataLength) throw new Error("incomplete benchmark metadata");
  const { path: file, args, cwd, env } = JSON.parse(metadata.toString("utf8"));
  const sourceHeader = read(8);
  if (sourceHeader.length !== 8) throw new Error("incomplete benchmark source length");
  const sourceLength = Number(sourceHeader.readBigUInt64BE());
  const source = read(sourceLength);
  if (source.length !== sourceLength) throw new Error("incomplete benchmark source");

  for (const key of Object.keys(process.env)) delete process.env[key];
  Object.assign(process.env, baselineEnv, env);
  process.chdir(baselineCwd);
  process.argv = baselineArgv.slice();
  process.chdir(cwd);
  process.argv = [runtime, file, ...args];
  const text = source.toString("utf8");
  const marker = `\n// micro_worker request ${++requests}\n`;
  const start = mark();
  const script = (/\.[cm]?ts$/i.test(file) ? stripTypes(text) : text) + marker;
  const body = vm.compileFunction(script, WRAPPER, { filename: file });
  const compiled = mark();
  running = [start, compiled];
  const module = { exports: {} };
  body.call(module.exports, module.exports, createRequire(file), module, file, path.dirname(file));
}

process.on("beforeExit", () => {
  if (running === null) return;
  const finished = clock();
  const [start, compiled] = running;
  running = null;
  if (counting) {
    fs.writeSync(fd, DONE);
  } else {
    const reply = Buffer.alloc(16);
    reply.writeBigUInt64BE(compiled - start, 0);
    reply.writeBigUInt64BE(finished - compiled, 8);
    fs.writeSync(fd, reply);
  }
  setImmediate(serve);
});

setImmediate(serve);
