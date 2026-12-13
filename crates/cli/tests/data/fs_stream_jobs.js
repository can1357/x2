// RUN: %tiers %s
// STDOUT-FILE: fs_stream_jobs.out
// File streams whose open and first read, end-of-file read and close, and last write and
// close run as combined jobs: events in Node's order, data appended between reads still
// read, start/end ranges, errors, autoClose off, and many streams in a loop.
const fs = require("node:fs");
const path = require("node:path");
const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "x2-streams-"));
const file = path.join(dir, "a.txt");
fs.writeFileSync(file, "abcdefghij");
const run = (label, make) => new Promise((resolve) => {
  const events = [];
  const stream = make();
  for (const name of ["open", "ready", "end", "finish", "close"]) stream.on(name, () => events.push(name));
  stream.on("error", (e) => events.push("error " + e.code + " " + e.syscall));
  stream.on("data", (chunk) => events.push("data " + JSON.stringify(String(chunk))));
  stream.on("close", () => { console.log(label, events.join(", ")); resolve(stream); });
});
(async () => {
  await run("whole", () => fs.createReadStream(file));
  await run("range", () => fs.createReadStream(file, { start: 2, end: 5 }));
  await run("small hwm", () => fs.createReadStream(file, { highWaterMark: 4 }));
  await run("missing", () => fs.createReadStream(path.join(dir, "nope")));
  await run("directory", () => fs.createReadStream(dir));
  const grown = await run("appended", () => {
    fs.writeFileSync(file, "one");
    const stream = fs.createReadStream(file, { highWaterMark: 3 });
    let first = true;
    stream.on("data", () => { if (first) { first = false; fs.appendFileSync(file, "two"); } });
    return stream;
  });
  console.log("bytesRead", grown.bytesRead);
  const kept = fs.createReadStream(file, { autoClose: false });
  kept.on("data", () => {});
  await new Promise((resolve) => kept.on("end", resolve));
  console.log("autoClose false fd open", typeof kept.fd === "number" && fs.fstatSync(kept.fd).size);
  await new Promise((resolve) => kept.close(resolve));
  const out = path.join(dir, "out.txt");
  await run("write", () => { const w = fs.createWriteStream(out); w.write("x"); w.write("y"); w.end("z"); return w; });
  console.log("written", fs.readFileSync(out, "utf8"));
  await run("write buffered", () => { const w = fs.createWriteStream(out); for (let i = 0; i < 100; i++) w.write(i + ","); w.end(); return w; });
  console.log("written", fs.readFileSync(out, "utf8").length);
  await run("write start", () => { const w = fs.createWriteStream(out, { flags: "r+", start: 2 }); w.end("__"); return w; });
  console.log("written", fs.readFileSync(out, "utf8").slice(0, 6));
  await run("write flush", () => { const w = fs.createWriteStream(out, { flush: true }); w.end("f"); return w; });
  await run("write bad dir", () => fs.createWriteStream(path.join(dir, "no", "f")).on("error", () => {}));
  let total = 0;
  for (let i = 0; i < 300; i++) {
    await new Promise((resolve) => fs.createReadStream(file).on("data", (c) => total += c.length).on("close", resolve));
    await new Promise((resolve) => fs.createWriteStream(out).on("close", resolve).end(String(i)));
  }
  console.log("total", total, fs.readFileSync(out, "utf8"));
  fs.rmSync(dir, { recursive: true });
})();
