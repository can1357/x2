// RUN: %tiers %s
// STDOUT-FILE: fs_whole_files.out
// readFile and writeFile of a path in their sync, callback and promise forms, each a single
// native job: contents, flags, modes, append, flush, and Node's error for the call that failed.
const fs = require("node:fs");
const path = require("node:path");
const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "x2-whole-"));
const file = path.join(dir, "a.txt");
const shown = (e) => [e.name, e.code, e.syscall, e.errno, e.message.replaceAll(dir, "<dir>"), e.path === undefined ? "-" : e.path.replace(dir, "<dir>")].join(" | ");
const trySync = (label, f) => { try { console.log(label, JSON.stringify(f())); } catch (e) { console.log(label, "throws", shown(e)); } };
fs.writeFileSync(file, "caf\u00e9\n");
trySync("read utf8", () => fs.readFileSync(file, "utf8"));
trySync("read buffer", () => [...fs.readFileSync(file)]);
fs.appendFileSync(file, Buffer.from("more\n"));
trySync("appended", () => fs.readFileSync(file, { encoding: "latin1" }));
fs.writeFileSync(file, "x", { flag: "a" });
trySync("flag a", () => fs.readFileSync(file, "utf8"));
trySync("excl", () => fs.writeFileSync(file, "y", { flag: "wx" }));
fs.writeFileSync(path.join(dir, "m.txt"), "m", { mode: 0o600 });
console.log("mode", (fs.statSync(path.join(dir, "m.txt")).mode & 0o777).toString(8));
trySync("missing", () => fs.readFileSync(path.join(dir, "nope")));
trySync("dir read", () => fs.readFileSync(dir));
trySync("dir write", () => fs.writeFileSync(dir, "z"));
trySync("missing parent", () => fs.writeFileSync(path.join(dir, "no", "f"), "z"));
trySync("empty", () => { fs.writeFileSync(file, ""); return fs.readFileSync(file, "utf8"); });
const big = "0123456789".repeat(100000);
fs.writeFileSync(file, big);
console.log("big", fs.readFileSync(file, "utf8") === big);
(async () => {
  const cb = (f) => new Promise((resolve) => f((e, v) => resolve(e ? "error " + shown(e) : JSON.stringify(v))));
  console.log("cb write", await cb((k) => fs.writeFile(file, "cb\n", k)));
  console.log("cb read", await cb((k) => fs.readFile(file, "utf8", k)));
  console.log("cb append", await cb((k) => fs.appendFile(file, "+", k)), await cb((k) => fs.readFile(file, "utf8", k)));
  console.log("cb missing", await cb((k) => fs.readFile(path.join(dir, "nope"), k)));
  console.log("cb dir", await cb((k) => fs.readFile(dir, k)));
  console.log("cb dir write", await cb((k) => fs.writeFile(dir, "z", k)));
  const p = fs.promises;
  await p.writeFile(file, "promise", { flush: true });
  console.log("p read", await p.readFile(file, "utf8"));
  for (const [label, run] of [["p missing", () => p.readFile(path.join(dir, "nope"))], ["p excl", () => p.writeFile(file, "q", { flag: "wx" })], ["p dir", () => p.readFile(dir)]]) {
    try { await run(); console.log(label, "ok"); } catch (e) { console.log(label, shown(e)); }
  }
  const ac = new AbortController();
  ac.abort();
  try { await p.readFile(file, { signal: ac.signal }); } catch (e) { console.log("aborted", e.name, e.code); }
  let total = 0;
  for (let i = 0; i < 200; i++) { fs.writeFileSync(file, String(i)); total += Number(fs.readFileSync(file, "utf8")); await p.writeFile(file, "1"); total += Number(await p.readFile(file, "utf8")); }
  console.log("total", total);
  fs.rmSync(dir, { recursive: true });
})();
