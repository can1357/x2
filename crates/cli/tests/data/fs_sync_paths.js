// RUN: %tiers %s
// STDOUT-FILE: fs_sync_paths.out
// node:fs's synchronous path and descriptor functions, now natives: results, Node's errors
// (code, syscall, path, dest, message), option forms and encodings.
const fs = require("node:fs");
const path = require("node:path");
const os = require("node:os");
const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "x2-sync-")));
const rel = (text) => typeof text === "string" ? text.replaceAll(dir, "<dir>") : text;
// `brief` leaves out messages that come from the shared argument validators.
const show = (label, f, brief = false) => {
  try {
    const value = f();
    console.log(label, value === undefined ? "undefined" : Buffer.isBuffer(value) ? "Buffer " + rel(String(value)) : JSON.stringify(rel(value)));
  } catch (e) {
    console.log(label, "throws", e.name, e.code, e.syscall, e.errno, brief ? "-" : rel(e.message), rel(e.path), rel(e.dest));
  }
};
process.chdir(dir);
const a = path.join(dir, "a.txt");
fs.writeFileSync(a, "hello");
show("access", () => fs.accessSync(a));
show("access R", () => fs.accessSync(a, fs.constants.R_OK));
show("access missing", () => fs.accessSync("nope"));
show("access bad mode", () => fs.accessSync(a, 8), true);
const fd = fs.openSync(a, "r+");
show("open fd", () => typeof fd);
show("close", () => fs.closeSync(fd));
show("close again", () => fs.closeSync(fd));
show("close bad", () => fs.closeSync(-1), true);
show("open missing", () => fs.openSync("nope"));
show("open flags", () => fs.openSync("nope", "zz"), true);
show("open wx", () => fs.openSync(a, "wx"));
show("open numeric", () => { const f = fs.openSync("n.txt", fs.constants.O_CREAT | fs.constants.O_WRONLY, 0o600); fs.closeSync(f); return (fs.statSync("n.txt").mode & 0o777).toString(8); });
show("mkdir", () => fs.mkdirSync("m"));
show("mkdir again", () => fs.mkdirSync("m"));
show("mkdir mode", () => { fs.mkdirSync("m2", 0o700); return (fs.statSync("m2").mode & 0o777).toString(8); });
show("mkdir mode string", () => { fs.mkdirSync("m3", "750"); return (fs.statSync("m3").mode & 0o777).toString(8); });
show("mkdir recursive", () => fs.mkdirSync("r/s/t", { recursive: true }));
show("mkdir recursive abs", () => fs.mkdirSync(path.join(dir, "r2/s"), { recursive: true }));
show("mkdir recursive exists", () => fs.mkdirSync("r/s", { recursive: true }));
show("mkdir recursive file", () => fs.mkdirSync("a.txt/x", { recursive: true }));
show("mkdir recursive over file", () => fs.mkdirSync("a.txt", { recursive: true }));
show("mkdir bad recursive", () => fs.mkdirSync("q", { recursive: 1 }), true);
show("mkdir bad options", () => fs.mkdirSync("q", true));
show("mkdtemp", () => /^<dir>\/t-[A-Za-z0-9]{6}$/.test(rel(fs.mkdtempSync(path.join(dir, "t-")))));
show("mkdtemp buffer", () => Buffer.isBuffer(fs.mkdtempSync(path.join(dir, "u-"), "buffer")));
show("mkdtemp missing", () => fs.mkdtempSync(path.join(dir, "no/t-")));
show("mkdtemp bad encoding", () => fs.mkdtempSync(path.join(dir, "v-"), { encoding: "nope" }), true);
fs.mkdirSync("r/real");
fs.symlinkSync(path.join(dir, "r/real"), "r/link");
show("realpath", () => fs.realpathSync("r/link/../s"));
show("realpath native", () => fs.realpathSync.native("r/link"));
show("realpath buffer", () => fs.realpathSync("r", "buffer"));
show("realpath missing", () => fs.realpathSync(path.join(dir, "nope")));
show("realpath native missing", () => fs.realpathSync.native("nope"));
show("readlink", () => fs.readlinkSync("r/link"));
show("readlink buffer", () => fs.readlinkSync("r/link", { encoding: "buffer" }));
show("readlink not link", () => fs.readlinkSync("a.txt"));
show("symlink exists", () => fs.symlinkSync("x", "r/link"));
show("symlink bad type", () => fs.symlinkSync("x", "r/l2", "weird"), true);
show("link", () => { fs.linkSync("a.txt", "hard.txt"); return fs.statSync("hard.txt").nlink; });
show("link exists", () => fs.linkSync("a.txt", "hard.txt"));
show("rename", () => { fs.renameSync("hard.txt", "moved.txt"); return fs.existsSync("moved.txt"); });
show("rename missing", () => fs.renameSync("nope", "other"));
show("copyFile", () => { fs.copyFileSync("a.txt", "copy.txt"); return fs.readFileSync("copy.txt", "utf8"); });
show("copyFile excl", () => fs.copyFileSync("a.txt", "copy.txt", fs.constants.COPYFILE_EXCL));
show("copyFile bad mode", () => fs.copyFileSync("a.txt", "copy2.txt", 9), true);
show("chmod", () => { fs.chmodSync("copy.txt", 0o640); return (fs.statSync("copy.txt").mode & 0o777).toString(8); });
show("chmod string", () => { fs.chmodSync("copy.txt", "600"); return (fs.statSync("copy.txt").mode & 0o777).toString(8); });
show("chmod missing", () => fs.chmodSync("nope", 0o600));
show("chmod bad", () => fs.chmodSync("copy.txt", "abc"), true);
const st = fs.statSync("copy.txt");
show("chown", () => fs.chownSync("copy.txt", st.uid, st.gid));
show("lchown", () => fs.lchownSync("r/link", st.uid, st.gid));
show("chown bad", () => fs.chownSync("copy.txt", "x", 1), true);
show("truncate", () => { fs.truncateSync("copy.txt", 2); return fs.readFileSync("copy.txt", "utf8"); });
show("truncate default", () => { fs.truncateSync("copy.txt"); return fs.statSync("copy.txt").size; });
show("truncate missing", () => fs.truncateSync("nope", 1));
show("utimes", () => { fs.utimesSync("copy.txt", 1000, new Date(2000000)); const s = fs.statSync("copy.txt"); return [s.atimeMs, s.mtimeMs]; });
show("utimes string", () => { fs.utimesSync("copy.txt", "3000", 4000); return fs.statSync("copy.txt").mtimeMs; });
show("utimes bad", () => fs.utimesSync("copy.txt", "x", 1), true);
show("lutimes", () => { fs.lutimesSync("r/link", 5000, 6000); return fs.lstatSync("r/link").mtimeMs; });
show("futimes", () => { const f = fs.openSync("copy.txt", "r"); fs.futimesSync(f, 7000, 8000); fs.closeSync(f); return fs.statSync("copy.txt").mtimeMs; });
show("utimes missing", () => fs.utimesSync("nope", 1, 1));
show("readdir", () => fs.readdirSync("r"));
show("readdir buffer", () => fs.readdirSync("r", "buffer").map(String));
show("readdir types", () => fs.readdirSync("r", { withFileTypes: true }).map((d) => [d.name, d.isDirectory(), d.isSymbolicLink(), rel(d.parentPath)]));
show("readdir recursive", () => fs.readdirSync("r", { recursive: true }));
show("readdir recursive types", () => fs.readdirSync("r", { recursive: true, withFileTypes: true }).map((d) => [d.name, rel(d.parentPath)]));
show("readdir missing", () => fs.readdirSync("nope"));
show("readdir file", () => fs.readdirSync("a.txt"));
show("readdir bad options", () => fs.readdirSync("r", 5), true);
show("unlink", () => fs.unlinkSync("moved.txt"));
show("unlink missing", () => fs.unlinkSync("moved.txt"));
show("unlink dir", () => fs.unlinkSync("m"));
show("rmdir", () => fs.rmdirSync("m"));
show("rmdir missing", () => fs.rmdirSync("m"));
show("rmdir not empty", () => fs.rmdirSync("r"));
show("rm file", () => fs.rmSync("copy.txt"));
show("rm missing", () => fs.rmSync("copy.txt"));
show("rm missing force", () => fs.rmSync("copy.txt", { force: true }));
show("rm dir", () => fs.rmSync("r"));
show("rm bad option", () => fs.rmSync("r", { recursive: "yes" }), true);
show("rm recursive", () => { fs.rmSync("r", { recursive: true }); return fs.existsSync("r"); });
show("rm link", () => { fs.symlinkSync("missing-target", "dangling"); fs.rmSync("dangling"); return fs.existsSync("dangling"); });
show("rm buffer path", () => fs.rmSync(Buffer.from("nope2"), { force: true }));
show("bad path", () => fs.unlinkSync(42), true);
show("nul path", () => fs.mkdirSync("a\0b"), true);
let total = 0;
for (let i = 0; i < 200; i++) {
  fs.mkdirSync("loop/a", { recursive: true });
  total += fs.readdirSync("loop").length;
  fs.rmSync("loop", { recursive: true });
}
console.log("loop", total);
process.chdir(os.tmpdir());
fs.rmSync(dir, { recursive: true });
