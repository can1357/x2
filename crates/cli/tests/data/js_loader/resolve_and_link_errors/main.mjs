// RUN: %s
// STDOUT: ./bad-named.mjs SyntaxError Export named 'missing' not found in module './dep.mjs'. -
// STDOUT: ./bad-default.mjs SyntaxError Missing 'default' export in module './dep.mjs'. -
// STDOUT: ./bad-reexport.mjs SyntaxError export 'missing' not found in './dep.mjs' -
// STDOUT: ./bad-path.mjs ResolveMessage Cannot find module './nowhere.mjs' imported from ./bad-path.mjs ERR_MODULE_NOT_FOUND
// STDOUT: node:nope ResolveMessage No such built-in module: node:nope ERR_UNKNOWN_BUILTIN_MODULE
// STDOUT: nope-package/sub ResolveMessage Cannot find package 'nope-package' imported from ./main.mjs ERR_MODULE_NOT_FOUND
// STDOUT: ResolveMessage Cannot find module './nowhere'
// STDOUT: Require stack:
// STDOUT: - ./main.mjs MODULE_NOT_FOUND ["./main.mjs"] 0
// STDOUT: true true true {"name":"ResolveMessage","position":null,"message":"Cannot find module './nowhere2' imported from ./main.mjs","level":"error","specifier":"./nowhere2","importKind":"import-statement","referrer":"./main.mjs"}
// STDOUT: TypeError Illegal constructor
// UNSET: NODE_ENV
const rel = (v) => String(v).replaceAll(import.meta.dir, ".");
for (const spec of ["./bad-named.mjs", "./bad-default.mjs", "./bad-reexport.mjs", "./bad-path.mjs", "node:nope", "nope-package/sub"]) {
  try { await import(spec); console.log("loaded", spec); } catch (e) { console.log(spec, e.name, rel(e.message), e.code ?? "-"); }
}
try { require("./nowhere"); } catch (e) { console.log(e.name, rel(e.message), e.code, JSON.stringify(e.requireStack?.map(rel)), Object.keys(e).length); }
let e; try { await import("./nowhere2"); } catch (x) { e = x; }
console.log(e instanceof Error, e instanceof ResolveMessage, String(e).startsWith("ResolveMessage: "), rel(JSON.stringify(e)));
try { new ResolveMessage(); } catch (x) { console.log(x.name, x.message); }
