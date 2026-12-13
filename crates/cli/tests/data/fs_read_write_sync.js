// RUN: %tiers %s
// STDOUT-FILE: fs_read_write_sync.out
// readSync/writeSync on files (offsets, lengths, positions, options, strings and encodings,
// Node's errors) and on descriptor 1 between console.log and process.stdout.write; the
// whole-file functions' signals, iterables and `buffer` option.
const fs = require("node:fs");
const path = require("node:path");
const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "x2-rw-"));
const file = path.join(dir, "a.bin");
const shown = (e) => [e.name, e.code, e.syscall, e.message.replaceAll(dir, "<dir>")].join(" | ");
const attempt = (label, f) => {
  try {
    console.log(label, JSON.stringify(f()));
  } catch (e) {
    console.log(label, "throws", shown(e));
  }
};
const text = (b) => JSON.stringify(Buffer.from(b.buffer, b.byteOffset, b.byteLength).toString("latin1"));

fs.writeFileSync(file, "abcdefghij");
const fd = fs.openSync(file, "r+");
const buf = Buffer.alloc(6, ".");
console.log("read all", fs.readSync(fd, buf), text(buf));
console.log("read eof", fs.readSync(fd, buf));
console.log("read at", fs.readSync(fd, buf, 1, 3, 2), text(buf));
console.log("read options", fs.readSync(fd, buf, { offset: 2, length: 2, position: 8 }), text(buf));
console.log("read options null", fs.readSync(fd, Buffer.alloc(3), null), "next");
console.log("read bigint position", fs.readSync(fd, buf, 0, 2, 4n), text(buf));
console.log("read length undefined", fs.readSync(fd, buf, 0, undefined, 0));
console.log("read zero", fs.readSync(fd, buf, 0, 0, 0));
const u32 = new Uint32Array(1);
console.log("read u32", fs.readSync(fd, u32, 0, 4, 0), u32[0]);
const view = new DataView(new ArrayBuffer(8), 2, 4);
console.log("read dataview", fs.readSync(fd, view, 0, 4, 6), view.getUint8(0));
attempt("read not buffer", () => fs.readSync(fd, "x"));
attempt("read bad options", () => fs.readSync(fd, buf, 5));
attempt("read bad offset", () => fs.readSync(fd, buf, -1, 1, 0));
attempt("read bad length", () => fs.readSync(fd, buf, 0, 7, 0));
attempt("read bad position", () => fs.readSync(fd, buf, 0, 1, "1"));
attempt("read empty", () => fs.readSync(fd, Buffer.alloc(0), 0, 1, 0));
attempt("read bad fd", () => fs.readSync(-1, buf, 0, 1, 0));
attempt("read closed fd", () => fs.readSync(1234, buf, 0, 1, 0));

console.log("write buffer", fs.writeSync(fd, Buffer.from("XYZ"), 1, 2, 0));
console.log("write options", fs.writeSync(fd, Buffer.from("QRST"), { offset: 1, length: 2, position: 4 }));
console.log("write string", fs.writeSync(fd, "café", 6));
console.log("write latin1", fs.writeSync(fd, "é!", 11, "latin1"));
console.log("write hex", fs.writeSync(fd, "4142", 13, "hex"));
console.log("write empty", fs.writeSync(fd, ""));
console.log("write u16", fs.writeSync(fd, new Uint16Array([0x4443]), 0, 2, 15));
attempt("write odd hex", () => fs.writeSync(fd, "abc", 0, "hex"));
attempt("write bad", () => fs.writeSync(fd, 42));
attempt("write bad offset", () => fs.writeSync(fd, Buffer.from("ab"), 3));
attempt("write bad length", () => fs.writeSync(fd, Buffer.from("ab"), 0, 3));
attempt("write closed fd", () => fs.writeSync(1234, "x"));
fs.closeSync(fd);
console.log("contents", JSON.stringify(fs.readFileSync(file, "latin1")));

// Descriptor 1 keeps its order with console.log and process.stdout.write.
console.log("console 1");
fs.writeSync(1, "direct 1\n");
process.stdout.write("stream 1\n");
fs.writeSync(1, Buffer.from("direct 2\n"));
console.log("console 2");
fs.writeSync(1, "direct 3\n", null, "utf8");
fs.writeFileSync(1, "whole 1\n");
console.log("console 3");
fs.appendFileSync(1, Buffer.from("whole 2\n"));
process.stdout.write("stream 2\n");
console.log("readSync of a pipe end", typeof fs.readSync);

// The whole-file functions' other forms.
fs.writeFileSync(file, "0123456789");
const target = Buffer.alloc(16);
attempt("readFileSync buffer", () => fs.readFileSync(file, { buffer: target }).toString());
attempt("readFileSync buffer fn", () => fs.readFileSync(file, { encoding: "utf8", buffer: (size) => Buffer.alloc(size + 1) }));
attempt("readFileSync small buffer", () => fs.readFileSync(file, { buffer: Buffer.alloc(4) }));
attempt("readFileSync bad buffer", () => fs.readFileSync(file, { buffer: 5 }));
attempt("readFileSync fd", () => {
  const descriptor = fs.openSync(file, "r");
  try { return fs.readFileSync(descriptor, "utf8"); } finally { fs.closeSync(descriptor); }
});
attempt("writeFileSync bad data", () => fs.writeFileSync(file, 42));
attempt("writeFileSync bad flag", () => fs.writeFileSync(file, "x", { flag: "nope" }));
attempt("writeFileSync bad flush", () => fs.writeFileSync(file, "x", { flush: 1 }));
attempt("writeFileSync bad encoding", () => fs.writeFileSync(file, "x", { encoding: "nope" }));
attempt("writeFileSync base64", () => { fs.writeFileSync(file, "aGVsbG8=", "base64"); return fs.readFileSync(file, "utf8"); });
attempt("appendFileSync fd", () => {
  const descriptor = fs.openSync(file, "r+");
  try { fs.appendFileSync(descriptor, "!"); } finally { fs.closeSync(descriptor); }
  return fs.readFileSync(file, "utf8");
});

(async () => {
  const p = fs.promises;
  const ac = new AbortController();
  ac.abort(new Error("stop"));
  const cb = (f) => new Promise((resolve) => f((e, v) => resolve(e ? "error " + shown(e) : JSON.stringify(v === undefined ? null : String(v)))));
  let sync = true;
  const order = cb((k) => fs.readFile(file, { signal: ac.signal }, (e, v) => k(e, v)));
  sync = false;
  console.log("aborted callback", await order, sync);
  console.log("aborted write callback", await cb((k) => fs.writeFile(file, "x", { signal: ac.signal }, k)));
  for (const [label, run] of [
    ["aborted read", () => p.readFile(file, { signal: ac.signal })],
    ["aborted write", () => p.writeFile(file, "x", { signal: ac.signal })],
    ["live signal read", () => p.readFile(file, { encoding: "utf8", signal: new AbortController().signal })],
    ["buffer read", () => p.readFile(file, { buffer: Buffer.alloc(8), encoding: "latin1" })],
    ["iterable write", async () => { await p.writeFile(file, (async function* () { yield "a"; yield Buffer.from("b"); yield "c"; })()); return fs.readFileSync(file, "utf8"); }],
    ["iterable append", async () => { await p.appendFile(file, ["d", "e"]); return fs.readFileSync(file, "utf8"); }],
    ["bad data", () => p.writeFile(file, 42)],
    ["fd path", () => p.readFile(0)],
    ["callback buffer", () => cb((k) => fs.readFile(file, { buffer: Buffer.alloc(10) }, k))],
    ["callback fd", () => { const d = fs.openSync(file, "r"); return cb((k) => fs.readFile(d, "utf8", (e, v) => { fs.closeSync(d); k(e, v); })); }],
    ["callback append fd", () => { const d = fs.openSync(file, "a"); return cb((k) => fs.appendFile(d, "f", (e) => { fs.closeSync(d); k(e, fs.readFileSync(file, "utf8")); })); }],
  ]) {
    try { console.log(label, JSON.stringify(String(await run()))); } catch (e) { console.log(label, "rejects", shown(e)); }
  }
  fs.rmSync(dir, { recursive: true });
})();
