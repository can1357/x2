// RUN: %tiers %s
// STDOUT-FILE: fs_dir_forms.out
// readdir (withFileTypes, recursive through links to directories, encodings), rm, rmdir,
// futimes and statfs in their sync, callback and promise forms, with Node's errors.
const fs = require("node:fs");
const path = require("node:path");
const root = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "x2-dir-"));
const shown = (e) => [e.name, e.code, e.syscall, e.message.replaceAll(root, "<root>")].join(" | ");
const rel = (p) => (typeof p === "string" ? p.replaceAll(root, "<root>") : p);
const dirent = (d) => [d.name, rel(d.parentPath), d.isFile(), d.isDirectory(), d.isSymbolicLink()].join(":");
const show = (list) => list.map((item) => (item instanceof fs.Dirent ? dirent(item) : Buffer.isBuffer(item) ? `<${item.toString("hex")}>` : item)).join(" ");

fs.mkdirSync(path.join(root, "d/sub/deep"), { recursive: true });
fs.mkdirSync(path.join(root, "e"));
for (const name of ["d/b", "d/a", "d/sub/x", "d/sub/deep/y", "e/z"]) fs.writeFileSync(path.join(root, name), name);
fs.symlinkSync("../e", path.join(root, "d/link"));
const d = path.join(root, "d");

const forms = async (label, ...args) => {
  const out = [];
  try { out.push(show(fs.readdirSync(...args))); } catch (e) { out.push("throws " + shown(e)); }
  out.push(await new Promise((resolve) => {
    try {
      fs.readdir(...args, (e, list) => resolve(e ? "error " + shown(e) : show(list)));
    } catch (e) { resolve("throws " + shown(e)); }
  }));
  try { out.push(show(await fs.promises.readdir(...args))); } catch (e) { out.push("rejects " + shown(e)); }
  console.log(label, out[0]);
  if (out[1] !== out[0]) console.log("  callback", out[1]);
  if (out[2] !== out[0]) console.log("  promise", out[2]);
};

(async () => {
  await forms("names", d);
  await forms("typed", d, { withFileTypes: true });
  await forms("recursive", d, { recursive: true });
  await forms("recursive typed", d + "/", { recursive: true, withFileTypes: true });
  await forms("buffer", d, "buffer");
  await forms("buffer recursive", d, { encoding: "buffer", recursive: true });
  await forms("hex", path.join(d, "sub"), { encoding: "hex" });
  await forms("missing", path.join(root, "nope"));
  await forms("not dir", path.join(d, "a"));
  await forms("bad recursive", d, { recursive: 1 });
  await forms("bad encoding", d, { encoding: "nope" });
  await forms("bad options", d, 5);
  await forms("buffer path", Buffer.from(d));
  const empty = path.join(root, "empty");
  fs.mkdirSync(empty);
  await forms("empty", empty, { recursive: true });

  // rmdir: no recursive in Node v26.
  const tryAll = async (label, sync, callback, promise) => {
    const out = [];
    try { sync(); out.push("ok"); } catch (e) { out.push("throws " + shown(e)); }
    out.push(await new Promise((resolve) => {
      try { callback((e) => resolve(e ? "error " + shown(e) : "ok")); } catch (e) { resolve("throws " + shown(e)); }
    }));
    try { await promise(); out.push("ok"); } catch (e) { out.push("rejects " + shown(e)); }
    console.log(label, out.join(" / "));
  };
  await tryAll("rmdir recursive", () => fs.rmdirSync(d, { recursive: true }), (k) => fs.rmdir(d, { recursive: false }, k), () => fs.promises.rmdir(d, { recursive: true }));
  await tryAll("rmdir not empty", () => fs.rmdirSync(d), (k) => fs.rmdir(d, k), () => fs.promises.rmdir(d));
  await tryAll("rmdir missing", () => fs.rmdirSync(empty + "x"), (k) => fs.rmdir(empty + "x", k), () => fs.promises.rmdir(empty + "x"));
  await tryAll("rmdir bad options", () => fs.rmdirSync(empty, 5), (k) => fs.rmdir(empty, 5, k), () => fs.promises.rmdir(empty, 5));
  fs.rmdirSync(empty);
  console.log("rmdir", fs.existsSync(empty));

  // rm.
  await tryAll("rm dir", () => fs.rmSync(d), (k) => fs.rm(d, k), () => fs.promises.rm(d));
  await tryAll("rm missing", () => fs.rmSync(path.join(root, "nope")), (k) => fs.rm(path.join(root, "nope"), k), () => fs.promises.rm(path.join(root, "nope")));
  await tryAll("rm force", () => fs.rmSync(path.join(root, "nope"), { force: true }), (k) => fs.rm(path.join(root, "nope"), { force: true }, k), () => fs.promises.rm(path.join(root, "nope"), { force: true }));
  await tryAll("rm bad options", () => fs.rmSync(d, 5), (k) => fs.rm(d, 5, k), () => fs.promises.rm(d, 5));
  await tryAll("rm bad recursive", () => fs.rmSync(d, { recursive: 1 }), (k) => fs.rm(d, { recursive: 1 }, k), () => fs.promises.rm(d, { recursive: 1 }));
  await tryAll("rm bad delay", () => fs.rmSync(d, { retryDelay: -1 }), (k) => fs.rm(d, { retryDelay: -1 }, k), () => fs.promises.rm(d, { retryDelay: -1 }));
  await tryAll("rm bad retries", () => fs.rmSync(d, { maxRetries: 1.5 }), (k) => fs.rm(d, { maxRetries: 1.5 }, k), () => fs.promises.rm(d, { maxRetries: 1.5 }));
  await tryAll("rm bad path", () => fs.rmSync(42), (k) => fs.rm(42, k), () => fs.promises.rm(42));
  const files = ["f1", "f2", "f3"].map((name) => path.join(root, name));
  for (const file of files) fs.writeFileSync(file, "x");
  await tryAll("rm file", () => fs.rmSync(files[0]), (k) => fs.rm(files[1], k), () => fs.promises.rm(files[2]));
  console.log("files left", files.filter((file) => fs.existsSync(file)).length);
  const trees = ["t1", "t2", "t3"].map((name) => path.join(root, name));
  for (const tree of trees) {
    fs.mkdirSync(path.join(tree, "a/b"), { recursive: true });
    fs.writeFileSync(path.join(tree, "a/b/f"), "x");
    fs.symlinkSync(d, path.join(tree, "a/link"));
  }
  await tryAll("rm tree", () => fs.rmSync(trees[0], { recursive: true }), (k) => fs.rm(trees[1], { recursive: true }, k), () => fs.promises.rm(trees[2], { recursive: true, maxRetries: 2 }));
  console.log("trees left", trees.filter((tree) => fs.existsSync(tree)).length, "link target kept", fs.existsSync(path.join(d, "a")));

  // futimes.
  const file = path.join(root, "times");
  fs.writeFileSync(file, "t");
  const fd = fs.openSync(file, "r+");
  fs.futimesSync(fd, 100, 200);
  console.log("futimesSync", fs.statSync(file).atimeMs, fs.statSync(file).mtimeMs);
  await new Promise((resolve) => fs.futimes(fd, new Date(300000), "400", (e) => { console.log("futimes", e, fs.statSync(file).atimeMs, fs.statSync(file).mtimeMs); resolve(); }));
  await tryAll("futimes bad fd", () => fs.futimesSync(-1, 1, 1), (k) => fs.futimes(-1, 1, 1, k), () => Promise.resolve());
  await tryAll("futimes bad time", () => fs.futimesSync(fd, "x", 1), (k) => fs.futimes(fd, "x", 1, k), () => Promise.resolve());
  fs.closeSync(fd);
  await tryAll("futimes closed", () => fs.futimesSync(fd, 1, 1), (k) => fs.futimes(fd, 1, 1, k), () => Promise.resolve());

  // statfs.
  const describe = (s) => [s.constructor.name, Object.keys(s).join(","), typeof s.bsize, s.bsize > 0].join(" ");
  console.log("statfsSync", describe(fs.statfsSync(root)));
  console.log("statfsSync bigint", describe(fs.statfsSync(root, { bigint: true })));
  console.log("statfs", await new Promise((resolve) => fs.statfs(root, (e, s) => resolve(e ? shown(e) : describe(s)))));
  console.log("statfs bigint", await new Promise((resolve) => fs.statfs(root, { bigint: true }, (e, s) => resolve(e ? shown(e) : describe(s)))));
  console.log("promises statfs", describe(await fs.promises.statfs(root)), describe(await fs.promises.statfs(root, { bigint: true })));
  await tryAll("statfs missing", () => fs.statfsSync(path.join(root, "nope")), (k) => fs.statfs(path.join(root, "nope"), k), () => fs.promises.statfs(path.join(root, "nope")));

  fs.rmSync(root, { recursive: true });
  console.log("cleaned", fs.existsSync(root));
})();
