const m = require("module");
console.log(require("sys") === require("util"), require("node:sys") === require("util"), require.resolve("sys"), require.resolve("node:sys"));
console.log(m.isBuiltin("bun:fs"), m.isBuiltin("node:test"), m.isBuiltin("node:bun:ffi"), m.isBuiltin("ws"), m.isBuiltin("test"), m.builtinModules.length, m.builtinModules.includes("bun:sqlite"));
for (const id of ["bun:fs", "node:nope"]) { try { require(id); } catch (e) { console.log(id, e.name, e.code); } }
import("./data.json").then((ns) => {
  const json = require("./data.json");
  console.log(json === ns, JSON.stringify(Object.keys(json)));
  return import("./data.toml");
}).then((ns) => {
  console.log(require("./data.toml") === ns);
  return import("./typeonly.ts");
});
