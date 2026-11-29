// RUN: %s
// STDOUT: main.out
// UNSET: NODE_ENV
const rel = (v) => String(v).replaceAll(import.meta.dir, ".");
for (const spec of ["./bad-named.mjs", "./bad-default.mjs", "./bad-reexport.mjs", "./bad-path.mjs", "node:nope", "nope-package/sub"]) {
  try { await import(spec); console.log("loaded", spec); } catch (e) { console.log(spec, e.name, rel(e.message), e.code ?? "-"); }
}
try { require("./nowhere"); } catch (e) { console.log(e.name, rel(e.message), e.code, JSON.stringify(e.requireStack?.map(rel)), Object.keys(e).length); }
let e; try { await import("./nowhere2"); } catch (x) { e = x; }
console.log(e instanceof Error, e instanceof ResolveMessage, String(e).startsWith("ResolveMessage: "), rel(JSON.stringify(e)));
try { new ResolveMessage(); } catch (x) { console.log(x.name, x.message); }
