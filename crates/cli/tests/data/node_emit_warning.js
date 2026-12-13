// RUN: %tiers %s
// STDOUT-FILE: node_emit_warning.out
// process.emitWarning against Node's output: argument forms and validation, the default
// `warning` listener's text on stderr (with the one-time `--trace-warnings` hint), and the
// deprecation switches as properties (`process.noDeprecation`, `throwDeprecation`,
// `traceDeprecation`) and as command-line flags (`--no-deprecation`,
// `--throw-deprecation`, `--trace-deprecation`, `--no-warnings`, `--trace-warnings`, and
// the same in NODE_OPTIONS), run in child processes whose stderr is shown with the pid
// and executable name normalized and stack frames dropped.
const { spawnSync } = require("node:child_process");

const script = `
process.on("warning", (w) => console.log("event", w.name, w.code, w.message, w.detail));
process.emitWarning("plain");
process.emitWarning("dep", "DeprecationWarning", "DEP0001");
process.emitWarning("dep", "DeprecationWarning", "DEP0001");
process.emitWarning("typed", { type: "CustomWarning", code: "C1", detail: "more" });
process.emitWarning(new Error("error object"));
process.emitWarning("with ctor", function Ctor() {});
for (const args of [[5], ["x", 5], ["x", "T", 5], ["x", { type: 5 }]]) {
  try { process.emitWarning(...args); } catch (e) { console.log("throws", e.code); }
}
console.log("flags", process.noDeprecation, process.throwDeprecation, process.traceDeprecation, process.noProcessWarnings, process.traceProcessWarnings, process.listenerCount("warning"));
process.on("uncaughtException", (e) => console.log("uncaught", e.name, e.code, e.message));
process.emitWarning("last dep", "DeprecationWarning", "DEP0002");
process.emitWarning("last", "Warning");
`;

const normalize = (text) =>
  text
    .split("\n")
    .filter((line) => !/^\s+at /.test(line) && line !== "")
    .map((line) => line.replace(/\((node|x2|bun):\d+\)/, "(PID)").replace(/`[^`\s]+ --trace/, "`EXE --trace"))
    .join("\n");

const runs = [
  [[], {}],
  [["--no-deprecation"], {}],
  [["--throw-deprecation"], {}],
  [["--trace-deprecation"], {}],
  [["--no-warnings"], {}],
  [["--trace-warnings"], {}],
  [[], { NODE_OPTIONS: "--no-deprecation" }],
  [[], { NODE_OPTIONS: "--throw-deprecation --trace-warnings" }],
];
for (const [flags, env] of runs) {
  const child = spawnSync(process.execPath, [...flags, "-e", script], { env: { ...process.env, ...env }, encoding: "utf8" });
  console.log(`== ${flags.join(" ")} ${JSON.stringify(env)} status ${child.status}`);
  console.log("-- stdout\n" + normalize(child.stdout));
  console.log("-- stderr\n" + normalize(child.stderr));
}

// The properties, set at run time in this process.
process.on("warning", (w) => console.log("event", w.name, w.code, w.message));
process.noDeprecation = true;
process.emitWarning("suppressed", "DeprecationWarning", "DEP0003");
process.noDeprecation = false;
process.throwDeprecation = true;
process.once("uncaughtException", (e) => console.log("uncaught", e.name, e.code, e.message));
process.emitWarning("thrown", "DeprecationWarning", "DEP0004");
process.emitWarning("plain after", "Warning");
