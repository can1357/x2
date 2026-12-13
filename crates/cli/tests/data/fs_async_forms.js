// RUN: %tiers %s
// STDOUT-FILE: fs_async_forms.out
// node:fs's callback and promise functions that run one native job: results, Node's errors,
// argument errors (thrown by the callback form, rejected by the promise form), and the
// order callbacks and promise reactions run in.
const fs = require("node:fs");
const fsp = require("node:fs/promises");
const path = require("node:path");
const os = require("node:os");
const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "x2-async-")));
const rel = (text) => typeof text === "string" ? text.replaceAll(dir, "<dir>") : text;
const shown = (value) => value === undefined ? "undefined" : Buffer.isBuffer(value) ? "Buffer " + rel(String(value)) : JSON.stringify(rel(value));
const error = (e) => ["throws", e.name, e.code, e.syscall, e.errno, rel(e.message), rel(e.path), rel(e.dest)].join(" ");
// `brief` leaves out messages that come from the shared argument validators.
const briefError = (e) => ["throws", e.name, e.code, e.syscall].join(" ");
const viaCallback = (label, call, brief = false) => new Promise((resolve) => {
  try {
    call((e, value) => { console.log("cb", label, e ? (brief ? briefError(e) : error(e)) : shown(value)); resolve(); });
  } catch (e) {
    console.log("cb", label, "sync", brief ? briefError(e) : error(e));
    resolve();
  }
});
const viaPromise = async (label, call, brief = false) => {
  let promise;
  try {
    promise = call();
  } catch (e) {
    console.log("p", label, "threw synchronously", e.name);
    return;
  }
  try {
    console.log("p", label, shown(await promise));
  } catch (e) {
    console.log("p", label, brief ? briefError(e) : error(e));
  }
};
const statShape = (st) => st && [st.isFile(), st.isDirectory(), typeof st.size, st instanceof fs.Stats];
(async () => {
  process.chdir(dir);
  fs.writeFileSync("a.txt", "hello");
  await viaCallback("stat", (k) => fs.stat("a.txt", (e, st) => k(e, statShape(st))));
  await viaCallback("stat bigint", (k) => fs.stat("a.txt", { bigint: true }, (e, st) => k(e, st && typeof st.size)));
  await viaCallback("stat missing", (k) => fs.stat("nope", k));
  await viaCallback("stat quiet", (k) => fs.stat("nope", { throwIfNoEntry: false }, k));
  await viaCallback("stat no callback", () => fs.stat("a.txt"), true);
  await viaCallback("lstat", (k) => fs.lstat("a.txt", (e, st) => k(e, statShape(st))));
  await viaPromise("stat", async () => statShape(await fsp.stat("a.txt")));
  await viaPromise("stat missing", () => fsp.stat("nope"));
  await viaPromise("stat bad path", () => fsp.stat(42), true);
  await viaPromise("lstat", async () => statShape(await fsp.lstat("a.txt")));
  const fd = fs.openSync("a.txt", "r");
  await viaCallback("fstat", (k) => fs.fstat(fd, (e, st) => k(e, statShape(st))));
  await viaCallback("fstat bad", (k) => fs.fstat(-1, k), true);
  fs.closeSync(fd);
  await viaCallback("access", (k) => fs.access("a.txt", k));
  await viaCallback("access missing", (k) => fs.access("nope", fs.constants.R_OK, k));
  await viaPromise("access", () => fsp.access("a.txt", fs.constants.W_OK));
  await viaPromise("access bad mode", () => fsp.access("a.txt", 9), true);
  await viaCallback("open/close", (k) => fs.open("a.txt", "r", (e, f) => e ? k(e) : fs.close(f, (e2) => k(e2, typeof f))));
  await viaCallback("open missing", (k) => fs.open("nope", k));
  await viaCallback("open flags", (k) => fs.open("a.txt", "zz", k), true);
  await viaCallback("close bad", (k) => fs.close(123456, k));
  await viaCallback("mkdir", (k) => fs.mkdir("m", k));
  await viaCallback("mkdir again", (k) => fs.mkdir("m", k));
  await viaCallback("mkdir recursive", (k) => fs.mkdir("r/s/t", { recursive: true }, k));
  await viaCallback("mkdir recursive exists", (k) => fs.mkdir("r/s", { recursive: true }, k));
  await viaPromise("mkdir recursive", () => fsp.mkdir("p/q", { recursive: true }));
  await viaPromise("mkdir over file", () => fsp.mkdir("a.txt/x", { recursive: true }));
  await viaCallback("mkdtemp", (k) => fs.mkdtemp(path.join(dir, "t-"), (e, d) => k(e, /^<dir>\/t-.{6}$/.test(rel(d)))));
  await viaPromise("mkdtemp missing", () => fsp.mkdtemp(path.join(dir, "no/t-")), true);
  fs.mkdirSync("r/real");
  fs.symlinkSync(path.join(dir, "r/real"), "r/link");
  await viaCallback("realpath", (k) => fs.realpath("r/link/../s", k));
  await viaCallback("realpath native", (k) => fs.realpath.native("r/link", k));
  await viaPromise("realpath", () => fsp.realpath("r/link"));
  await viaCallback("realpath missing", (k) => fs.realpath(path.join(dir, "nope"), k));
  await viaCallback("readlink", (k) => fs.readlink("r/link", k));
  await viaPromise("readlink buffer", () => fsp.readlink("r/link", "buffer"));
  await viaPromise("readlink not link", () => fsp.readlink("a.txt"));
  await viaCallback("symlink exists", (k) => fs.symlink("x", "r/link", k));
  await viaCallback("symlink bad type", (k) => fs.symlink("x", "r/l2", "weird", k), true);
  await viaCallback("link", (k) => fs.link("a.txt", "hard.txt", k));
  await viaPromise("link exists", () => fsp.link("a.txt", "hard.txt"));
  await viaCallback("rename", (k) => fs.rename("hard.txt", "moved.txt", k));
  await viaPromise("rename missing", () => fsp.rename("nope", "other"));
  await viaCallback("copyFile", (k) => fs.copyFile("a.txt", "copy.txt", k));
  await viaPromise("copyFile excl", () => fsp.copyFile("a.txt", "copy.txt", fs.constants.COPYFILE_EXCL));
  await viaCallback("chmod", (k) => fs.chmod("copy.txt", 0o640, (e) => k(e, (fs.statSync("copy.txt").mode & 0o777).toString(8))));
  await viaPromise("chmod bad", () => fsp.chmod("copy.txt", "abc"), true);
  const st = fs.statSync("copy.txt");
  await viaCallback("chown", (k) => fs.chown("copy.txt", st.uid, st.gid, k));
  await viaPromise("lchown", () => fsp.lchown("r/link", st.uid, st.gid));
  await viaCallback("truncate", (k) => fs.truncate("copy.txt", 2, (e) => k(e, fs.readFileSync("copy.txt", "utf8"))));
  await viaPromise("truncate missing", () => fsp.truncate("nope", 1));
  await viaCallback("utimes", (k) => fs.utimes("copy.txt", 1000, 2000, (e) => k(e, fs.statSync("copy.txt").mtimeMs)));
  await viaPromise("lutimes", async () => { await fsp.lutimes("r/link", 3000, 4000); return fs.lstatSync("r/link").mtimeMs; });
  await viaPromise("utimes bad", () => fsp.utimes("copy.txt", "x", 1), true);
  await viaCallback("unlink", (k) => fs.unlink("moved.txt", k));
  await viaPromise("unlink missing", () => fsp.unlink("moved.txt"));
  // Callbacks run after the current synchronous code and its microtasks are done.
  const order = [];
  fs.stat("a.txt", () => order.push("callback"));
  fsp.stat("a.txt").then(() => order.push("promise"));
  Promise.resolve().then(() => order.push("microtask"));
  order.push("sync");
  await new Promise((resolve) => setTimeout(resolve, 50));
  console.log("order", order.includes("sync") && order[0] === "sync", order.indexOf("microtask") < order.indexOf("callback"));
  let total = 0;
  for (let i = 0; i < 200; i++) {
    total += (await fsp.stat("a.txt")).size;
    await new Promise((resolve) => fs.access("a.txt", resolve));
  }
  console.log("total", total);
  process.chdir(os.tmpdir());
  fs.rmSync(dir, { recursive: true });
})();
