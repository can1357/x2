// RUN: %tiers %s
// STDOUT-FILE: node_warning_options.out
// Node's warning options against Node's output: `--disable-warning` (by code and by
// name, on the command line and in NODE_OPTIONS), `--redirect-warnings` (the file gets the
// text stderr would), and the node_modules check: `url.parse` from a package under
// `node_modules` leaves out DEP0169, from the program it prints it. Child processes;
// pids, executable names and stack frames are normalized away.
const { spawnSync } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");

const dir = fs.mkdtempSync(path.join(os.tmpdir(), "x2-warnings-"));
const script = `
process.emitWarning("plain");
process.emitWarning("dep", "DeprecationWarning", "DEP0001");
process.emitWarning("typed", { type: "CustomWarning", code: "C1" });
process.on("exit", () => console.log("exit listeners", process.listenerCount("exit")));
`;

const normalize = (text) =>
  text
    .split("\n")
    .filter((line) => !/^\s+at /.test(line) && line !== "")
    .map((line) => line.replace(/\((node|x2|bun):\d+\)/, "(PID)").replace(/`[^`\s]+ --trace/, "`EXE --trace"))
    .join("\n");

const run = (label, args, env = {}) => {
  const child = spawnSync(process.execPath, args, { env: { ...process.env, ...env }, encoding: "utf8", cwd: dir });
  console.log(`== ${label} status ${child.status}`);
  console.log("-- stdout\n" + normalize(child.stdout));
  console.log("-- stderr\n" + normalize(child.stderr));
};

run("disable code", ["--disable-warning=DEP0001", "-e", script]);
run("disable name", ["--disable-warning=CustomWarning", "--disable-warning=Warning", "-e", script]);
run("disable in NODE_OPTIONS", ["-e", script], { NODE_OPTIONS: "--disable-warning DEP0001 --disable-warning=C1" });

// The appends are asynchronous, as in Node, so the file's lines are shown sorted.
const sortedFile = (file) => normalize(fs.readFileSync(file, "utf8")).split("\n").sort().join("\n");
const redirected = path.join(dir, "warnings.txt");
run("redirect", [`--redirect-warnings=${redirected}`, "-e", script]);
console.log("-- file\n" + sortedFile(redirected));
const appended = path.join(dir, "more-warnings.txt");
fs.writeFileSync(appended, "kept\n");
run("redirect in NODE_OPTIONS", ["-e", script], { NODE_OPTIONS: `--redirect-warnings ${appended}` });
console.log("-- file\n" + sortedFile(appended));

const pkg = path.join(dir, "node_modules", "pkg");
fs.mkdirSync(pkg, { recursive: true });
fs.writeFileSync(
  path.join(pkg, "index.js"),
  'const url = require("node:url");\nexports.parse = (u) => url.parse(u).host;\nexports.resolve = (a, b) => url.resolve(a, b);\n',
);
fs.writeFileSync(path.join(dir, "from-package.js"), 'const pkg = require("pkg");\nconsole.log(pkg.parse("http://a.com/x"), pkg.resolve("http://a.com/x", "y"));\n');
fs.writeFileSync(path.join(dir, "from-program.js"), 'const url = require("node:url");\nconsole.log(url.parse("http://a.com/x").host);\n');
fs.writeFileSync(
  path.join(dir, "both.js"),
  'const pkg = require("pkg");\nconsole.log(pkg.parse("http://a.com/x"));\nconsole.log(require("node:url").parse("http://b.com/").host);\n',
);
run("url.parse from node_modules", [path.join(dir, "from-package.js")]);
run("url.parse from the program", [path.join(dir, "from-program.js")]);
run("node_modules first, then the program", [path.join(dir, "both.js")]);

fs.rmSync(dir, { recursive: true, force: true });
