// RUN: %tiers %s
// STDOUT-FILE: node_path.out
// node:path against Node's output: the POSIX natives (join, resolve, normalize,
// relative, dirname, basename, extname, parse, format, isAbsolute) on Latin-1 and
// wider strings, their argument errors and function shape, process.cwd() through
// chdir, and path.win32 (TypeScript) on the same inputs.
const path = require("node:path");
const os = require("node:os");
const fs = require("node:fs");
// Resolution against the working directory prints it: start at the root, wherever the
// test runs from.
process.chdir("/");

const inputs = [
  "", ".", "..", "/", "//", "///", "a", "a/", "/a", "/a/", "a/b/c", "/a/b/c/", "a//b", "./a", "../a", "a/..",
  "a/../..", "/..", "/../a", "a/./b/./c/.", ".a", "a.", "a.b", "a.b.c", ".a.b", "..a", "a..", "/a/b.c/", "/a/.b",
  "/a/..", "file.tar.gz", "dir.d/", "dir.d/x", "/foo/bar/baz/asdf/quux.html", "C:\\dir\\file.txt", "\\\\server\\share\\x",
  "C:", "C:file", "c:/x/../y", "é/ü.txt", "\u{1F600}/\u{1F600}.\u{1F600}", "a\uD83D/b.\uDE00", "x/\u00e9.\u00e8",
];

const show = (label, f) => {
  try {
    console.log(label, JSON.stringify(f()));
  } catch (e) {
    console.log(label, "throws", e.name, e.code, e.message);
  }
};

for (const flavor of ["posix", "win32"]) {
  const p = path[flavor];
  console.log("==", flavor, p.sep, p.delimiter, Object.keys(p).join(","));
  for (const input of inputs) {
    const shown = JSON.stringify(input);
    show(`normalize ${shown}`, () => p.normalize(input));
    show(`dirname ${shown}`, () => p.dirname(input));
    show(`basename ${shown}`, () => p.basename(input));
    show(`basename-ext ${shown}`, () => p.basename(input, ".c"));
    show(`basename-self ${shown}`, () => p.basename(input, input));
    show(`extname ${shown}`, () => p.extname(input));
    show(`isAbsolute ${shown}`, () => p.isAbsolute(input));
    show(`parse ${shown}`, () => p.parse(input));
    show(`format ${shown}`, () => p.format(p.parse(input)));
    show(`join ${shown}`, () => p.join("x", input, "y"));
    show(`toNamespacedPath ${shown}`, () => p.toNamespacedPath(input));
  }
  for (const [from, to] of [
    ["/a/b/c", "/a/d"], ["/a/b", "/a/b/c/d"], ["/a/b/c", "/a"], ["/", "/a"], ["/a", "/"], ["/a/b", "/a/b"],
    ["/foo/bar", "/foo/barbaz"], ["/a/é", "/a/ü/x"], ["", "/x"], ["C:\\a\\b", "C:\\a\\c"], ["C:\\a", "D:\\b"],
  ]) {
    show(`relative ${JSON.stringify(from)} ${JSON.stringify(to)}`, () => p.relative(from, to));
  }
  for (const args of [[], ["/a", "b", "../c"], ["a", "/b", "c/"], ["/x", "", "y"], ["/", ".."], ["/é", "\u{1F600}"], ["C:\\a", "b"]]) {
    show(`resolve-abs ${JSON.stringify(args)}`, () => {
      const r = p.resolve(...args);
      return flavor === "posix" && !args.some((a) => a.startsWith("/")) ? r === path.posix.join(process.cwd(), ...args) || r : r;
    });
  }
  show("format", () => p.format({ root: "/", dir: "/x", base: "f.txt", name: "n", ext: "e" }));
  show("format-name-ext", () => p.format({ name: "n", ext: "e" }));
  show("format-root", () => p.format({ root: "/r/", name: "n", ext: ".e" }));
  for (const [name, f] of [
    ["join", () => p.join("a", 1)], ["resolve", () => p.resolve(1, "/a")], ["resolve-last", () => p.resolve("a", 2)],
    ["normalize", () => p.normalize(null)], ["basename", () => p.basename("a", 1)], ["basename-path", () => p.basename(1)],
    ["dirname", () => p.dirname()], ["extname", () => p.extname({})], ["relative", () => p.relative("a", 2)],
    ["parse", () => p.parse(5)], ["format", () => p.format(null)], ["isAbsolute", () => p.isAbsolute(1)],
  ]) {
    show(`error ${name}`, f);
  }
}

console.log(path.join.name, path.join.length, path.resolve.length, path.basename.length, path.relative.length, path.parse.length, path.format.name, path === path.posix, path.posix.win32 === path.win32);
console.log(Object.keys(path.parse("/a/b.c")).join(","));

// process.cwd() is cached until x2 changes the working directory.
const start = process.cwd();
const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "x2-path-")));
process.chdir(dir);
console.log(process.cwd() === dir, path.resolve("a") === `${dir}/a`, path.resolve() === dir, path.relative(dir, "b"));
process.chdir("..");
console.log(process.cwd() === path.dirname(dir), path.resolve("x") === path.join(path.dirname(dir), "x"));
process.chdir(start);
fs.rmdirSync(dir);
console.log(process.cwd() === start);
const original = process.cwd;
process.cwd = () => "/mocked";
console.log(path.resolve("q"), path.resolve(), path.relative("/mocked/a", "b"));
process.cwd = original;
console.log(process.cwd() === start);
