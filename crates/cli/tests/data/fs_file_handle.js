// RUN: %tiers %s
// STDOUT-FILE: fs_file_handle.out
// fs/promises' FileHandle: every method, its 'close' event and disposal, Node's errors once it
// is closed, and close while operations run.
const fs = require("node:fs");
const path = require("node:path");
const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "x2-fh-"));
const file = path.join(dir, "a.txt");
const shown = (e) => [e.name, e.code, e.syscall, e.message.replaceAll(dir, "<dir>")].join(" | ");
const attempt = async (label, f) => {
  try {
    const value = await f();
    console.log(label, value === undefined ? "undefined" : JSON.stringify(value));
  } catch (e) {
    console.log(label, "throws", shown(e));
  }
};
const bytes = (b) => JSON.stringify(Buffer.from(b.buffer, b.byteOffset, b.byteLength).toString("latin1"));

(async () => {
  fs.writeFileSync(file, "0123456789abcdef");
  const fh = await fs.promises.open(file, "r+");
  console.log("class", fh.constructor.name, fh instanceof require("node:events"), typeof fh.fd, fh.fd > 2);
  console.log("keys", Object.keys(fh).join(","), Reflect.ownKeys(fh).map(String).join(","));
  const proto = Object.getPrototypeOf(fh);
  const methods = ["getAsyncId", "appendFile", "chmod", "chown", "datasync", "sync", "read", "readv", "readFile", "readLines", "stat", "truncate", "utimes", "write", "writev", "writeFile", "readableWebStream", "createReadStream", "createWriteStream"];
  console.log("proto", methods.every((m) => typeof proto[m] === "function"), Object.keys(proto).length, "close" in proto, typeof Object.getOwnPropertyDescriptor(proto, "fd").get, typeof proto[Symbol.asyncDispose]);
  console.log("close own", typeof fh.close, fh.close.name, fh.close.length, Object.prototype.hasOwnProperty.call(fh, "close"));
  console.log("async id", typeof fh.getAsyncId(), Number.isInteger(fh.getAsyncId()));

  // read: buffer, offset, length, position; options forms; the default buffer.
  let r = await fh.read(Buffer.alloc(4), 0, 4, 0);
  console.log("read", r.bytesRead, bytes(r.buffer), Object.getPrototypeOf(r) === null, Object.keys(r).join(","));
  r = await fh.read(Buffer.alloc(6), 2, 3, 10);
  console.log("read at", r.bytesRead, bytes(r.buffer));
  r = await fh.read(Buffer.alloc(4), { position: 4 });
  console.log("read options", r.bytesRead, bytes(r.buffer));
  r = await fh.read({ buffer: Buffer.alloc(3), position: 1 });
  console.log("read params", r.bytesRead, bytes(r.buffer));
  r = await fh.read({ position: 14n });
  console.log("read default", r.bytesRead, r.buffer.length, bytes(r.buffer.subarray(0, r.bytesRead)));
  r = await fh.read(Buffer.alloc(4), 0, 0, 0);
  console.log("read none", r.bytesRead);
  r = await fh.read(new Uint16Array(2), 0, 4, 0);
  console.log("read u16", r.bytesRead, Array.from(r.buffer).join(","));
  await attempt("read bad offset", () => fh.read(Buffer.alloc(4), -1, 1, 0));
  await attempt("read bad length", () => fh.read(Buffer.alloc(4), 0, 9, 0));
  await attempt("read bad position", () => fh.read(Buffer.alloc(4), 0, 1, "x"));
  await attempt("read empty buffer", () => fh.read(Buffer.alloc(0), 0, 1, 0));
  await attempt("read not buffer", () => fh.read(42));

  // write: buffer forms, strings and encodings.
  let w = await fh.write(Buffer.from("WXYZ"), 1, 2, 0);
  console.log("write", w.bytesWritten, bytes(w.buffer), Object.getPrototypeOf(w) === null, Object.keys(w).join(","));
  w = await fh.write(Buffer.from("QR"), { position: 4 });
  console.log("write options", w.bytesWritten);
  w = await fh.write("hi", 6);
  console.log("write string", w.bytesWritten, w.buffer);
  w = await fh.write("cafe", 8, "hex");
  console.log("write hex", w.bytesWritten);
  w = await fh.write(Buffer.alloc(0));
  console.log("write empty", w.bytesWritten);
  await attempt("write odd hex", () => fh.write("abc", 0, "hex"));
  await attempt("write bad", () => fh.write(42));
  await attempt("write bad offset", () => fh.write(Buffer.from("ab"), 5));
  console.log("after writes", JSON.stringify(fs.readFileSync(file, "latin1")));

  // readv / writev.
  const v = await fh.readv([Buffer.alloc(3), Buffer.alloc(2)], 0);
  console.log("readv", v.bytesRead, v.buffers.map(bytes).join(" "), Object.getPrototypeOf(v) === null);
  const wv = await fh.writev([Buffer.from("ab"), Buffer.from("cd")], 12);
  console.log("writev", wv.bytesWritten, wv.buffers.length);
  console.log("writev empty", (await fh.writev([])).bytesWritten);
  await attempt("readv bad", () => fh.readv([1]));

  // metadata.
  const st = await fh.stat();
  console.log("stat", st.constructor.name, st.size, st.isFile());
  console.log("stat bigint", typeof (await fh.stat({ bigint: true })).size);
  await fh.truncate(5);
  console.log("truncate", fs.statSync(file).size);
  await fh.truncate();
  console.log("truncate 0", fs.statSync(file).size);
  await attempt("truncate bad", () => fh.truncate("x"));
  console.log("sync", await fh.sync(), await fh.datasync());
  await fh.chmod(0o640);
  console.log("chmod", (fs.statSync(file).mode & 0o777).toString(8));
  await attempt("chmod bad", () => fh.chmod("abc"));
  await fh.chown(fs.statSync(file).uid, fs.statSync(file).gid);
  console.log("chown ok");
  await fh.utimes(1000, new Date(2000000));
  console.log("utimes", fs.statSync(file).atimeMs, fs.statSync(file).mtimeMs);

  // whole-file operations from the current position.
  await fh.writeFile("first line\nsecond line\n");
  await fh.appendFile(Buffer.from("third line\n"));
  console.log("file", JSON.stringify(fs.readFileSync(file, "utf8")));
  console.log("readFile at end", (await fh.readFile()).length);
  const fh2 = await fs.promises.open(file);
  console.log("readFile utf8", JSON.stringify(await fh2.readFile("utf8")));
  await fh2.close();
  const fh3 = await fs.promises.open(file);
  console.log("readFile latin1", JSON.stringify(await fh3.readFile({ encoding: "latin1" })));
  await attempt("readFile bad encoding", () => fh3.readFile({ encoding: "nope" }));
  await fh3.close();
  await fh.writeFile((function* () { yield "gen "; yield Buffer.from("chunks"); })());
  console.log("iterable", JSON.stringify(fs.readFileSync(file, "utf8")));

  // readLines and streams over a handle.
  fs.writeFileSync(file, "one\ntwo\nthree\n");
  const lines = await fs.promises.open(file);
  const seen = [];
  for await (const line of lines.readLines()) seen.push(line);
  console.log("readLines", seen.join(","), lines.fd);
  const rs = await fs.promises.open(file);
  const chunks = [];
  await new Promise((resolve, reject) => {
    rs.createReadStream({ encoding: "utf8", start: 4 }).on("data", (c) => chunks.push(c)).on("close", resolve).on("error", reject);
  });
  console.log("createReadStream", JSON.stringify(chunks.join("")), rs.fd);
  const ws = await fs.promises.open(path.join(dir, "w.txt"), "w");
  await new Promise((resolve, reject) => {
    const stream = ws.createWriteStream();
    stream.on("close", resolve).on("error", reject);
    stream.end("streamed\n");
  });
  console.log("createWriteStream", JSON.stringify(fs.readFileSync(path.join(dir, "w.txt"), "utf8")), ws.fd);

  // close: the 'close' event, a second close, operations afterwards.
  let events = 0;
  fh.on("close", () => events++);
  const closing = fh.close();
  console.log("closing", closing instanceof Promise, fh.fd, events);
  console.log("closed", await closing, events);
  console.log("close again", await fh.close(), events);
  for (const [label, run] of [
    ["read", () => fh.read(Buffer.alloc(1))], ["write", () => fh.write("x")], ["readv", () => fh.readv([])],
    ["writev", () => fh.writev([])], ["stat", () => fh.stat()], ["truncate", () => fh.truncate()],
    ["sync", () => fh.sync()], ["datasync", () => fh.datasync()], ["chmod", () => fh.chmod(0o600)],
    ["chown", () => fh.chown(0, 0)], ["utimes", () => fh.utimes(1, 1)], ["readFile", () => fh.readFile()],
    ["writeFile", () => fh.writeFile("x")], ["appendFile", () => fh.appendFile("x")],
  ]) {
    await attempt("closed " + label, run);
  }
  try { fh.readableWebStream(); } catch (e) { console.log("web stream closed", shown(e)); }
  await attempt("promises readFile closed", () => fs.promises.readFile(fh));

  // close while operations run: the descriptor closes after the last one.
  const busy = await fs.promises.open(file);
  const pending = busy.read(Buffer.alloc(3), 0, 3, 0);
  const closed = busy.close();
  console.log("close pending", busy.fd > 2, busy.close() === closed);
  const late = busy.read(Buffer.alloc(2), 0, 2, 4);
  const results = await Promise.all([pending, late, closed]);
  console.log("pending read", results[0].bytesRead, bytes(results[0].buffer), results[1].bytesRead, results[2], busy.fd);

  // Symbol.asyncDispose and the promise functions taking a handle.
  {
    await using disposed = await fs.promises.open(file);
    console.log("using", typeof disposed[Symbol.asyncDispose], (await fs.promises.readFile(disposed, "utf8")).length);
    globalThis.kept = disposed;
  }
  console.log("disposed", globalThis.kept.fd);
  const target = await fs.promises.open(path.join(dir, "p.txt"), "w+");
  await fs.promises.writeFile(target, "via promises");
  await fs.promises.appendFile(target, "!");
  console.log("promises on handle", JSON.stringify(fs.readFileSync(path.join(dir, "p.txt"), "utf8")));
  await target.close();
  await attempt("open missing", () => fs.promises.open(path.join(dir, "nope")));
  await attempt("open bad flags", () => fs.promises.open(file, "z"));

  // readableWebStream.
  const web = await fs.promises.open(file);
  const reader = web.readableWebStream().getReader();
  let text = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    text += Buffer.from(value).toString();
  }
  console.log("web stream", JSON.stringify(text));
  try { web.readableWebStream(); } catch (e) { console.log("web stream locked", shown(e)); }
  await web.close();
  console.log("web closed", web.fd);

  fs.rmSync(dir, { recursive: true });
})();
