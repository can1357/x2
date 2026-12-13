// RUN: %tiers %s
// CWD: %t
// STDOUT-FILE: fs_sync_natives.out
// node:fs's native metadata functions and classes: existsSync, statSync, lstatSync,
// fstatSync, Stats and Dirent, with Node's errors, in a loop the tiers compile.
const fs = require("node:fs");
const path = require("node:path");
const dir = fs.mkdtempSync(path.join(require("node:os").tmpdir(), "x2-fs-"));
const file = path.join(dir, "file.txt");
fs.writeFileSync(file, "hello\n");
fs.mkdirSync(path.join(dir, "sub"));
fs.symlinkSync(file, path.join(dir, "link"));
const show = (label, f, full = true) => {
  try { console.log(label, f()); } catch (e) { console.log(label, "throws", e.name, e.code, e.syscall, e.errno, full ? e.message.replace(dir, "<dir>") : ""); }
};
for (const p of [file, dir, path.join(dir, "missing"), Buffer.from(file), new URL("file://" + file), file + "\0x", 42, undefined, ""]) {
  show("exists", () => fs.existsSync(p));
}
const st = fs.statSync(file);
console.log(Object.keys(st).join(","));
console.log(st instanceof fs.Stats, typeof st.size, st.size, st.isFile(), st.isDirectory(), st.isSymbolicLink(), st.isFIFO(), st.isSocket(), st.isCharacterDevice(), st.isBlockDevice());
console.log(st.mtime instanceof Date, st.mtime.getTime() === Math.trunc(st.mtimeMs), Object.keys(Object.getPrototypeOf(st)).length >= 0);
console.log(fs.statSync(dir).isDirectory(), fs.lstatSync(path.join(dir, "link")).isSymbolicLink(), fs.statSync(path.join(dir, "link")).isFile());
const big = fs.statSync(file, { bigint: true });
console.log(Object.keys(big).join(","));
console.log(typeof big.size, big.size, typeof big.mtimeNs, big.mtimeMs === big.mtimeNs / 1000000n, big.isFile(), big instanceof fs.Stats);
show("missing", () => fs.statSync(path.join(dir, "missing")));
show("quiet", () => fs.statSync(path.join(dir, "missing"), { throwIfNoEntry: false }));
show("lquiet", () => fs.lstatSync(path.join(dir, "missing"), { throwIfNoEntry: false }));
show("notdir", () => fs.statSync(path.join(file, "x")));
show("badpath", () => fs.statSync(42), false);
show("nul", () => fs.statSync("a\0b"), false);
const fd = fs.openSync(file, "r");
console.log(fs.fstatSync(fd).size, typeof fs.fstatSync(fd, { bigint: true }).size);
fs.closeSync(fd);
show("fstat closed", () => fs.fstatSync(fd));
show("fstat bad", () => fs.fstatSync(-1), false);
show("fstat str", () => fs.fstatSync("1"), false);
const made = new fs.Stats(1, 0o100644, 1, 2, 3, 0, 4096, 5, 6, 8, 1000, 2000, 3000, 4000);
console.log(Object.keys(made).join(","), made.isFile(), made.mtime.getTime(), made.size);
made.mode = 0o040755;
console.log(made.isDirectory(), made.isFile());
for (const entry of fs.readdirSync(dir, { withFileTypes: true }).sort((a, b) => a.name < b.name ? -1 : 1)) {
  console.log(entry.name, entry.isFile(), entry.isDirectory(), entry.isSymbolicLink(), entry instanceof fs.Dirent, entry.parentPath === dir);
}
const d = new fs.Dirent("n", fs.constants.UV_DIRENT_DIR, "/p");
console.log(d.name, d.parentPath, d.isDirectory(), d.isFile());
let sum = 0;
for (let i = 0; i < 300; i++) {
  if (fs.existsSync(file)) sum += fs.statSync(file).size;
  if (!fs.existsSync(path.join(dir, "missing"))) sum += 1;
}
console.log(sum);
fs.rmSync(dir, { recursive: true });
