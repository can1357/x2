//! Bun's module semantics through the `x2` binary: `import.meta`, module namespace objects
//! and live bindings, CommonJS/ES module interop, resolution (`node_modules`, `package.json`
//! `exports`/`imports` conditions, workspaces), import attributes and loaders. Compatibility
//! cases use Bun 1.4.4's output for the same files (paths are written relative to the
//! scratch directory, `<dir>`).

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Distinguishes scratch directories of tests running in parallel in one process.
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory for one test's files, removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("x2_js_loader_{name}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the scratch directory");
        let dir = dir.canonicalize().expect("canonical scratch directory");
        Self { dir }
    }

    /// Writes `contents` to the relative path `name` (creating directories) and returns it.
    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directories");
        std::fs::write(&path, contents).expect("write a scratch file");
        path
    }

    /// A symbolic link at `name` pointing to `target` (both relative to the directory).
    #[cfg(unix)]
    fn symlink(&self, target: &str, name: &str) {
        let link = self.dir.join(name);
        std::fs::create_dir_all(link.parent().expect("parent")).expect("create directories");
        std::os::unix::fs::symlink(self.dir.join(target), link).expect("create a symlink");
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs `x2 <script>` inside the scratch directory.
fn run(scratch: &Scratch, script: &Path) -> Output {
    Command::new(support::x2())
        .arg(script)
        .current_dir(&scratch.dir)
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env_remove("NODE_ENV")
        .output()
        .expect("run x2")
}

/// Runs `script` and checks that it exits with 0 and prints `stdout` (`<dir>` stands for the
/// scratch directory).
fn expect(scratch: &Scratch, script: &str, stdout: &str) {
    let output = run(scratch, &scratch.dir.join(script));
    let out = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    let expected = stdout.replace("<dir>", &scratch.dir.to_string_lossy());
    assert!(output.status.success(), "{script} failed ({:?})\nstdout:\n{out}\nstderr:\n{err}", output.status);
    assert_eq!(out, expected, "{script} stdout\nstderr:\n{err}");
}

/// A real Bun 1.4.4 registry manifest for the public `kitty-vt-wasm` package. Its
/// latest is 0.2.0; an importer declaring `^0.1` gets 0.1.1 instead.
#[test]
fn offline_package_cache() {
    let scratch = Scratch::new("offline_package_cache");
    let cache = scratch.dir.join("cache");
    std::fs::create_dir(&cache).unwrap();
    std::fs::write(cache.join("8306bca1d6d10d8f.npm"), include_bytes!("data/bun-cache/kitty-vt-wasm.npm")).unwrap();
    let package = r#"{"exports":{".":{"bun":"./src/main.ts"},"./feature":"./src/feature.ts"}}"#;
    for version in ["0.1.0", "0.1.1", "0.2.0"] {
        let folder = format!("cache/kitty-vt-wasm@{version}@@@1");
        scratch.write(&format!("{folder}/package.json"), package);
        scratch.write(&format!("{folder}/src/main.ts"), "");
        scratch.write(&format!("{folder}/src/feature.ts"), "");
    }
    scratch.write("app/node_modules/kitty-vt-wasm/package.json", package);
    scratch.write("app/node_modules/kitty-vt-wasm/src/main.ts", "");
    scratch.write("app/node_modules/kitty-vt-wasm/src/feature.ts", "");
    scratch.write("extension/package.json", r#"{"dependencies":{"kitty-vt-wasm":"^0.1"}}"#);
    scratch.write("unconstrained/index.ts", "");
    scratch.write("locked/package.json", r#"{"name":"locked","dependencies":{"kitty-vt-wasm":"^0.1"}}"#);
    scratch.write("locked/bun.lock", r#"{"lockfileVersion":1,"workspaces":{"":{"name":"locked","dependencies":{"kitty-vt-wasm":"^0.1"}}},"packages":{"kitty-vt-wasm":["kitty-vt-wasm@0.1.0","",{},""]}}"#);
    scratch.write("app/bunfig.toml", "[install]\nminimumReleaseAge = 0\n");
    let script = scratch.write("app/test.js", r#"
const root = process.cwd().slice(0, -4);
for (const [dir, specifier] of [
    ["unconstrained","kitty-vt-wasm"], ["extension","kitty-vt-wasm/feature"],
    ["extension","kitty-vt-wasm@0.1.0"], ["locked","kitty-vt-wasm"], ["app","kitty-vt-wasm/feature"],
]) console.log(Bun.resolveSync(specifier, `${root}/${dir}`).slice(root.length + 1));
try { Bun.resolveSync("kitty-vt-wasm/src/main.ts", `${root}/extension`); }
catch { console.log("not exported"); }"#);
    let output = Command::new(support::x2())
        .arg(script)
        .current_dir(scratch.dir.join("app"))
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("HOME", scratch.dir.join("home"))
        .env("XDG_CONFIG_HOME", scratch.dir.join("config"))
        .env("BUN_INSTALL_CACHE_DIR", &cache)
        .env_remove("NODE_PATH")
        .env_remove("BUN_CONFIG_REGISTRY")
        .env_remove("npm_config_registry")
        .output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(String::from_utf8_lossy(&output.stdout), concat!(
        "cache/kitty-vt-wasm@0.2.0@@@1/src/main.ts\n",
        "cache/kitty-vt-wasm@0.1.1@@@1/src/feature.ts\n",
        "cache/kitty-vt-wasm@0.1.0@@@1/src/main.ts\n",
        "cache/kitty-vt-wasm@0.1.0@@@1/src/main.ts\n",
        "app/node_modules/kitty-vt-wasm/src/feature.ts\nnot exported\n",
    ));
}

/// A captured name of a destructured parameter gets its cell before the parameter is
/// destructured into it (`typescript.js`'s `createSystemWatchFunctions({ sysLog: sysLog2 })`
/// crashed storing into a missing cell).
#[test]
fn captured_destructured_parameter() {
    let scratch = Scratch::new("destructured");
    scratch.write(
        "main.js",
        "function c({ sysLog: s }, [t, ...u]) {\n  function a() { return [s, t, u]; }\n  return a;\n}\n\
         console.log(JSON.stringify(c({ sysLog: 1 }, [2, 3, 4])()));\n\
         const d = ({ x = 5 }) => () => x;\nconsole.log(d({})());\n",
    );
    expect(&scratch, "main.js", "[1,2,[3,4]]\n5\n");
}

/// A `types.ts` beside the script neither shadows the standard library's `types` for the
/// bundled library's `py:types` imports nor for the program's.
#[test]
fn source_files_never_shadow_the_standard_library() {
    let scratch = Scratch::new("stdlib_shadow");
    scratch.write("types.ts", "throw new Error('types.ts must not run');\nexport {};\n");
    scratch.write(
        "main.mjs",
        "import * as types from 'py:types';\nimport { inspect } from 'node:util';\n\
         console.log(typeof types.SimpleNamespace, typeof inspect);\n",
    );
    expect(&scratch, "main.mjs", "function function\n");
}

/// Module namespace objects: only the exports, sorted, `[object Module]`, read-only and not extensible, live through `export *`, `export { x as y } from`, re-exported imports and `export * as ns`.
#[test]
fn namespace_objects() {
    let scratch = Scratch::new("namespace_objects");
    scratch.write("a.mjs", r##"export let x = 1;
export function inc() { x++; }
export default 42;
const hidden = 3;
"##);
    scratch.write("b.mjs", r##"export * from "./a.mjs";
export { x as y, default as aDefault } from "./a.mjs";
import { x as z } from "./a.mjs";
export { z };
export * as nsA from "./a.mjs";
"##);
    scratch.write("ns.mjs", r##"import * as ns from "./a.mjs";
import * as nb from "./b.mjs";
import { x, inc } from "./a.mjs";
import d from "./a.mjs";
const j = (v) => JSON.stringify(v);
console.log(j(Object.keys(ns)), j(Object.keys(nb)));
console.log(Object.prototype.toString.call(ns), ns[Symbol.toStringTag], Object.getPrototypeOf(ns) === null);
inc();
console.log(x, ns.x, nb.x, nb.y, nb.z, nb.nsA.x, nb.nsA === ns, d);
console.log(Reflect.ownKeys(ns).length, Object.isExtensible(ns), Object.isSealed(ns), Object.isFrozen(ns));
console.log(j(ns), j({ ...nb }));
console.log(j(Object.getOwnPropertyDescriptor(ns, "x")));
try { ns.x = 5; } catch (e) { console.log(e.name); }
try { ns.nope = 5; } catch (e) { console.log(e.name); }
try { delete ns.x; } catch (e) { console.log(e.name); }
console.log(Reflect.set(ns, "x", 1), Reflect.deleteProperty(ns, "nope"), "x" in ns, "hidden" in ns, ns.hidden);
console.log(require("util").types.isModuleNamespaceObject(ns), require("util").types.isModuleNamespaceObject({}));
for (const k in nb) console.log("key", k);
"##);
    expect(&scratch, "ns.mjs", r##"["default","inc","x"] ["aDefault","inc","nsA","x","y","z"]
[object Module] Module false
2 2 2 2 2 2 true 42
4 false true false
{"default":42,"x":2} {"aDefault":42,"nsA":{"default":42,"x":2},"x":2,"y":2,"z":2}
{"value":2,"writable":true,"enumerable":true,"configurable":false}
TypeError
TypeError
TypeError
false true true false undefined
true false
key aDefault
key inc
key nsA
key x
key y
key z
"##);
}

/// Cyclic imports see hoisted functions and Bun's `ReferenceError` for a binding not yet initialized; a module's imports (and their top-level awaits) finish before its body.
#[test]
fn cycles_tdz_and_top_level_await() {
    let scratch = Scratch::new("cycles_tdz_and_top_level_await");
    scratch.write("c1.mjs", r##"import { b, callA } from "./c2.mjs";
export function a() { return "a"; }
export let late = "late";
console.log("c1 body", b, callA());
"##);
    scratch.write("c2.mjs", r##"import * as c1 from "./c1.mjs";
import { a } from "./c1.mjs";
export const b = "b";
export function callA() { return a(); }
console.log("c2 body", a(), JSON.stringify(Reflect.ownKeys(c1).map(String)));
try { c1.late; } catch (e) { console.log(e.name, e.message); }
"##);
    scratch.write("cyc.mjs", r##"import "./c1.mjs";
const order = [];
globalThis.order = order;
await import("./t1.mjs");
console.log(globalThis.log.join(","));
"##);
    scratch.write("t1.mjs", r##"globalThis.log = (globalThis.log || []); globalThis.log.push("t1 start");
import "./t2.mjs";
globalThis.log.push("t1 end");
"##);
    scratch.write("t2.mjs", r##"(globalThis.log ||= []).push("t2 start");
await new Promise((r) => setTimeout(r, 5));
globalThis.log.push("t2 end");
"##);
    expect(&scratch, "cyc.mjs", r##"c2 body a ["a","late","Symbol(Symbol.toStringTag)"]
ReferenceError Cannot access 'late' before initialization.
c1 body b a
t2 start,t2 end,t1 start,t1 end
"##);
}

/// A named import read in a cycle before the export initializes throws Bun's `ReferenceError`
/// and stays live; two `export *` sources with different bindings of a name make it
/// ambiguous (a link error to import or re-export, absent from the namespace); an
/// `export default undefined` imports as `undefined`; `export {} from` still loads its
/// module; an escaped `require` is Bun's module `require`.
#[test]
fn cycles_ambiguity_and_empty_exports() {
    let scratch = Scratch::new("cycles_ambiguity_and_empty_exports");
    scratch.write("n1.mjs", r##"import { readLate } from "./n2.mjs";
export let late = "late";
console.log("n1 body", readLate());
"##);
    scratch.write("n2.mjs", r##"import { late } from "./n1.mjs";
export const readLate = () => late;
try { console.log(late); } catch (e) { console.log("n2 body", e.name, e.message); }
"##);
    scratch.write("a.mjs", "export const x = 1;\n");
    scratch.write("b.mjs", "export const x = 2;\n");
    scratch.write("c.mjs", "export * from \"./a.mjs\";\nexport * from \"./b.mjs\";\nexport const y = 3;\n");
    scratch.write("amb-import.mjs", "import { x } from \"./c.mjs\"; console.log(x);\n");
    scratch.write("amb-reexport.mjs", "export { x } from \"./c.mjs\";\n");
    scratch.write("du.mjs", "export default undefined;\n");
    scratch.write("side.mjs", "console.log(\"side ran\");\n");
    scratch.write("empty-from.mjs", "export {} from \"./side.mjs\";\n");
    scratch.write("main.mjs", r##"const rel = (v) => String(v).replaceAll(import.meta.dir, ".");
import "./n1.mjs";
for (const spec of ["./amb-import.mjs", "./amb-reexport.mjs"]) {
  try { await import(spec); console.log("loaded", spec); } catch (e) { console.log(spec, e.name, rel(e.message)); }
}
const c = await import("./c.mjs");
console.log(JSON.stringify(Object.keys(c)), c.x);
const { default: d } = await import("./du.mjs");
import du from "./du.mjs";
console.log(d, du);
await import("./empty-from.mjs");
console.log(typeof requ\u0069re);
"##);
    expect(&scratch, "main.mjs", r##"n2 body ReferenceError Cannot access 'late' before initialization.
n1 body late
./amb-import.mjs SyntaxError Export named 'x' cannot be resolved due to ambiguous multiple bindings in module './c.mjs'.
./amb-reexport.mjs SyntaxError Cannot export 'x' multiple times in './c.mjs'
["y"] undefined
undefined undefined
side ran
function
"##);
}

/// A module in an import cycle runs after its importer has called its hoisted exports, so
/// a `const` those functions read is still in its temporal dead zone then, however the
/// function is exported: the compiler must not fold the constant into them (node's output).
#[test]
fn cycle_reads_a_const_before_its_module_body() {
    let scratch = Scratch::new("cycle_reads_a_const_before_its_module_body");
    let exports = [
        ("declared", "export function read() { return N; }"),
        ("listed", "function read() { return N; }\nexport { read };"),
        ("default", "export default function read() { return N; }"),
    ];
    for (name, export) in exports {
        scratch.write(&format!("{name}1.mjs"), &format!(
            "import {{ early }} from \"./{name}2.mjs\";\nconst N = 7;\n{export}\nconsole.log(\"{name}\", early, read());\n"
        ));
        scratch.write(&format!("{name}2.mjs"), &format!(
            "import * as first from \"./{name}1.mjs\";\nexport let early;\n\
             try {{ early = (first.read ?? first.default)(); }} catch (e) {{ early = e.name; }}\n"
        ));
        expect(&scratch, &format!("{name}1.mjs"), &format!("{name} ReferenceError 7\n"));
    }
}

/// `require` of builtins as Bun has them (aliases such as `sys`, no `bun:<node module>`
/// names, Bun's `builtinModules` and `isBuiltin`), and of data files an import already
/// loaded (their namespace: Bun keeps one registry); a type-only export makes a `.ts` file
/// an ES module.
#[test]
fn require_builtins_and_imported_files() {
    let scratch = Scratch::new("require_builtins_and_imported_files");
    scratch.write("data.json", "{\"name\":\"data\"}\n");
    scratch.write("data.toml", "title = \"t\"\n");
    scratch.write("types.ts", "throw new Error('type-only dependency ran'); export type T = number;\n");
    scratch.write("effect.ts", "console.log('empty re-export');\n");
    scratch.write("mixed.ts", "console.log('mixed re-export'); export type T = number; export const n = 1;\n");
    scratch.write("typeonly.ts", r##"import type { T } from "./types.ts";
export { type T as Renamed } from "./types.ts";
export {} from "./effect.ts";
export { type T as Mixed, n as value } from "./mixed.ts";
const n: T = 1;
console.log("typeonly.ts", typeof module, n);
export type { T };
"##);
    scratch.write("req.cjs", r##"const m = require("module");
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
"##);
    expect(&scratch, "req.cjs", r##"true true sys node:sys
false true true true false 76 true
bun:fs ResolveMessage MODULE_NOT_FOUND
node:nope ResolveMessage ERR_UNKNOWN_BUILTIN_MODULE
true ["default","name"]
true
empty re-export
mixed re-export
typeonly.ts undefined 1
"##);
}

/// `import.meta`: `url`, `path`, `dir`, `dirname`, `filename`, `file`, `main`, `resolve`, `resolveSync`, `require`, `env`, as Bun has them (no own keys until assigned), and `require`, `__filename`, `__dirname` in an ES module.
#[test]
fn import_meta() {
    let scratch = Scratch::new("import_meta");
    scratch.write("meta-main.mjs", r##"import "./sub/meta.mjs";
"##);
    scratch.write("sub/meta.mjs", r##"const m = import.meta;
const dir = m.dir;
const rel = (v) => String(v).replaceAll(dir.slice(0, dir.lastIndexOf("/")), "{root}");
console.log(rel(m.url), rel(m.path), rel(m.dir), rel(m.dirname), rel(m.filename), m.file, m.main);
console.log(JSON.stringify(Reflect.ownKeys(m)), Object.getPrototypeOf(m) === null, "url" in m, "nope" in m);
console.log(rel(m.resolve("./x.js")), rel(m.resolve("./meta.mjs")), m.resolve("fs"), m.resolve("node:path"), m.resolve("bun"));
console.log(rel(m.resolveSync("./meta.mjs")), m.resolveSync("fs"));
console.log(m.env === process.env, typeof m.require, m.require === require, typeof __filename, rel(__dirname), typeof module, typeof exports);
m.custom = 1; m.url = "changed";
console.log(JSON.stringify(Reflect.ownKeys(m)), m.custom, m.url);
try { m.resolveSync("./missing.js"); } catch (e) { console.log(e.name, e.code, rel(e.message), e instanceof Error, e.importKind, e.specifier); }
try { m.resolve("no-such-pkg"); } catch (e) { console.log(e.name, e.code, rel(e.message)); }
"##);
    expect(&scratch, "sub/meta.mjs", r##"file://{root}/sub/meta.mjs {root}/sub/meta.mjs {root}/sub {root}/sub {root}/sub/meta.mjs meta.mjs true
[] true true false
file://{root}/sub/x.js file://{root}/sub/meta.mjs node:fs node:path bun
{root}/sub/meta.mjs node:fs
true function false string {root}/sub object object
["custom","url"] 1 changed
ResolveMessage ERR_MODULE_NOT_FOUND Cannot find module './missing.js' imported from {root}/sub/meta.mjs true import-statement ./missing.js
ResolveMessage ERR_MODULE_NOT_FOUND Cannot find package 'no-such-pkg' imported from {root}/sub/meta.mjs
"##);
    expect(&scratch, "meta-main.mjs", r##"file://{root}/sub/meta.mjs {root}/sub/meta.mjs {root}/sub {root}/sub {root}/sub/meta.mjs meta.mjs false
[] true true false
file://{root}/sub/x.js file://{root}/sub/meta.mjs node:fs node:path bun
{root}/sub/meta.mjs node:fs
true function false string {root}/sub object object
["custom","url"] 1 changed
ResolveMessage ERR_MODULE_NOT_FOUND Cannot find module './missing.js' imported from {root}/sub/meta.mjs true import-statement ./missing.js
ResolveMessage ERR_MODULE_NOT_FOUND Cannot find package 'no-such-pkg' imported from {root}/sub/meta.mjs
"##);
}

/// CommonJS ↔ ES module interop: `default` is `module.exports` (or `exports.default` under `__esModule`), named exports are its own properties, and `require` of an ES module is its namespace.
#[test]
fn commonjs_interop() {
    let scratch = Scratch::new("commonjs_interop");
    scratch.write("cjs-esm.cjs", r##"Object.defineProperty(exports, "__esModule", { value: true });
exports.default = "dflt";
exports.named = "n";
"##);
    scratch.write("cjs-fn.cjs", r##"function f() { return "called"; }
f.extra = 3;
module.exports = f;
"##);
    scratch.write("cjs-plain.cjs", r##"module.exports = { a: 1, b: function b() { return 2; } };
module.exports.default = "ignored";
"##);
    scratch.write("esm-dep.mjs", r##"export default "esm default";
export const value = 7;
"##);
    scratch.write("interop.mjs", r##"import plain, * as plainNs from "./cjs-plain.cjs";
import esm, * as esmNs from "./cjs-esm.cjs";
import fn, { extra } from "./cjs-fn.cjs";
const j = (v) => JSON.stringify(v);
console.log(j(plain), j(Object.keys(plainNs)), plainNs.a, plainNs.default === plain);
console.log(esm, j(Object.keys(esmNs)), esmNs.named);
console.log(fn(), extra, typeof fn);
const required = require("./esm-dep.mjs");
console.log(j(Object.keys(required)), required.default, required.value, required.__esModule, required === await import("./esm-dep.mjs"));
console.log(require("./cjs-plain.cjs") === plain);
const dyn = await import("./cjs-esm.cjs");
console.log(dyn.default, dyn === esmNs);
"##);
    expect(&scratch, "interop.mjs", r##"{"a":1,"default":"ignored"} ["a","b","default"] 1 true
dflt ["default","named"] n
called 3 function
["default","value"] esm default 7 true true
true
dflt true
"##);
}

/// Bun's resolution: `exports` conditions (`bun` before `import`/`require`), subpath patterns and `null` targets, main fields (`main` over `module` at run time), `imports`, self-reference, a workspace package linked into `node_modules` (one module), `.js` → `.ts` and directory index.
#[test]
#[cfg(unix)]
fn resolution() {
    let scratch = Scratch::new("resolution");
    scratch.write("node_modules/@scope/pkg/dist/index.js", r##"module.exports='scoped';
"##);
    scratch.write("node_modules/@scope/pkg/package.json", r##"{"name":"@scope/pkg","main":"dist/index"}
"##);
    scratch.write("node_modules/cond/lib/bun.js", r##"module.exports = 'bun.js';
"##);
    scratch.write("node_modules/cond/lib/feature.cjs", r##"module.exports='feature.cjs';
"##);
    scratch.write("node_modules/cond/lib/feature.mjs", r##"export default 'feature.mjs';
"##);
    scratch.write("node_modules/cond/lib/import.mjs", r##"export default 'import.mjs';
"##);
    scratch.write("node_modules/cond/lib/module.js", r##"module.exports = 'module.js';
"##);
    scratch.write("node_modules/cond/lib/private.js", r##"module.exports='private';
"##);
    scratch.write("node_modules/cond/lib/require.cjs", r##"module.exports='require.cjs';
"##);
    scratch.write("node_modules/cond/lib/sub/deep/y.js", r##"module.exports='sub/deep/y';
"##);
    scratch.write("node_modules/cond/lib/sub/x.js", r##"module.exports='sub/x';
"##);
    scratch.write("node_modules/cond/package.json", r##"{"name":"cond","exports":{".":{"types":"./types.d.ts","module":"./lib/module.js","bun":"./lib/bun.js","import":"./lib/import.mjs","require":"./lib/require.cjs","default":"./lib/default.js"},"./feature":{"import":"./lib/feature.mjs","default":"./lib/feature.cjs"},"./sub/*":"./lib/sub/*.js","./private/*":null,"./package.json":"./package.json"}}
"##);
    scratch.write("node_modules/mainmod/main.js", r##"module.exports='main.js';
"##);
    scratch.write("node_modules/mainmod/mod.mjs", r##"export default 'mod.mjs';
"##);
    scratch.write("node_modules/mainmod/package.json", r##"{"name":"mainmod","main":"./main.js","module":"./mod.mjs"}
"##);
    scratch.write("node_modules/onlymodule/mod.mjs", r##"export default 'onlymodule mod';
"##);
    scratch.write("node_modules/onlymodule/package.json", r##"{"name":"onlymodule","module":"./mod.mjs"}
"##);
    scratch.write("package.json", r##"{"name":"selfref","exports":{".":"./src/self.ts"},"imports":{"#util":"./src/util.ts","#dep/*":"./src/deps/*.ts","#cond":{"bun":"./src/bun-util.ts","default":"./src/util.ts"}},"workspaces":["packages/*"]}
"##);
    scratch.write("packages/ws-a/index.ts", r##"export const id = Symbol('ws-a'); export const who = 'workspace';
"##);
    scratch.write("packages/ws-a/package.json", r##"{"name":"ws-a","version":"1.0.0","exports":"./index.ts"}
"##);
    scratch.write("resolve.mjs", r##"import { createRequire } from "node:module";
const require2 = createRequire(import.meta.url);
const dir = import.meta.dir;
const rel = (v) => String(v).replaceAll(dir, ".");
const show = async (spec) => {
  let viaImport, viaRequire;
  const text = (v) => (typeof v === "object" ? "object " + v.name : String(v));
  try { const m = await import(spec); viaImport = text(m.default ?? m.who); } catch (e) { viaImport = e.name + ": " + e.code; }
  try { const m = require2(spec); viaRequire = text(typeof m === "string" ? m : m.default ?? m.who); } catch (e) { viaRequire = e.name + ": " + e.code; }
  let resolved; try { resolved = rel(import.meta.resolveSync(spec)); } catch (e) { resolved = e.name; }
  console.log(spec, "|", viaImport, "|", viaRequire, "|", resolved);
};
for (const spec of ["cond", "cond/feature", "cond/sub/x", "cond/sub/deep/y", "cond/private/x", "cond/package.json", "cond/missing", "mainmod", "onlymodule", "@scope/pkg", "#util", "#dep/a", "#cond", "selfref", "ws-a", "./src/rewrite.js", "./src/dir", "./src/util", "nope-pkg", "./nope"]) await show(spec);
const a = await import("ws-a"), b = await import("./packages/ws-a/index.ts");
console.log(a === b, rel(require2.resolve("ws-a")));
console.log(require2.resolve("fs"), require2.resolve("node:fs"));
"##);
    scratch.write("src/bun-util.ts", r##"export const who = 'bun-util';
"##);
    scratch.write("src/deps/a.ts", r##"export const who = 'dep-a';
"##);
    scratch.write("src/dir/index.ts", r##"export const who = 'dir index';
"##);
    scratch.write("src/rewrite.ts", r##"export const who = 'rewritten ts';
"##);
    scratch.write("src/self.ts", r##"export const who = 'self';
"##);
    scratch.write("src/util.ts", r##"export const who = 'util';
"##);
    scratch.symlink("packages/ws-a", "node_modules/ws-a");
    expect(&scratch, "resolve.mjs", r##"cond | bun.js | bun.js | ./node_modules/cond/lib/bun.js
cond/feature | feature.mjs | feature.cjs | ./node_modules/cond/lib/feature.mjs
cond/sub/x | sub/x | sub/x | ./node_modules/cond/lib/sub/x.js
cond/sub/deep/y | sub/deep/y | sub/deep/y | ./node_modules/cond/lib/sub/deep/y.js
cond/private/x | ResolveMessage: ERR_MODULE_NOT_FOUND | ResolveMessage: MODULE_NOT_FOUND | ResolveMessage
cond/package.json | object cond | object cond | ./node_modules/cond/package.json
cond/missing | ResolveMessage: ERR_MODULE_NOT_FOUND | ResolveMessage: MODULE_NOT_FOUND | ResolveMessage
mainmod | main.js | main.js | ./node_modules/mainmod/main.js
onlymodule | onlymodule mod | onlymodule mod | ./node_modules/onlymodule/mod.mjs
@scope/pkg | scoped | scoped | ./node_modules/@scope/pkg/dist/index.js
#util | util | util | ./src/util.ts
#dep/a | dep-a | dep-a | ./src/deps/a.ts
#cond | bun-util | bun-util | ./src/bun-util.ts
selfref | self | self | ./src/self.ts
ws-a | workspace | workspace | ./packages/ws-a/index.ts
./src/rewrite.js | rewritten ts | rewritten ts | ./src/rewrite.ts
./src/dir | dir index | dir index | ./src/dir/index.ts
./src/util | util | util | ./src/util.ts
nope-pkg | ResolveMessage: ERR_MODULE_NOT_FOUND | ResolveMessage: MODULE_NOT_FOUND | ResolveMessage
./nope | ResolveMessage: ERR_MODULE_NOT_FOUND | ResolveMessage: MODULE_NOT_FOUND | ResolveMessage
true ./packages/ws-a/index.ts
fs node:fs
"##);
}

/// Successful picks stick like Node's path cache. Bun-style directory busting on a miss
/// still discovers new files, directories and packages in an already-running process.
#[test]
fn resolution_snapshots_retry_misses() {
    let scratch = Scratch::new("resolution_requests");
    scratch.write("bunfig.toml", "[install]\nauto = \"disable\"\n");
    scratch.write("lib/pick.js", "");
    scratch.write("main.mjs", r#"
import { mkdirSync, writeFileSync } from "node:fs";
const show = (spec) => console.log(Bun.resolveSync(spec, import.meta.dir).slice(import.meta.dir.length + 1));
show("./lib/pick");
writeFileSync("lib/pick.tsx", "");
show("./lib/pick");
for (const spec of ["./lib/new", "new-package", "mapped"]) {
  try { show(spec); } catch { console.log("missing", spec); }
}
writeFileSync("lib/new.ts", "export default 42");
console.log((await import("./lib/new")).default);
mkdirSync("node_modules/new-package", { recursive: true });
writeFileSync("node_modules/new-package/package.json", '{"main":"answer.js"}');
writeFileSync("node_modules/new-package/answer.js", "");
show("new-package");
writeFileSync("tsconfig.json", '{"compilerOptions":{"paths":{"mapped":["./lib/new"]}}}');
show("mapped");
"#);
    expect(&scratch, "main.mjs", "lib/pick.js\nlib/pick.js\nmissing ./lib/new\nmissing new-package\nmissing mapped\n42\nnode_modules/new-package/answer.js\nlib/new.ts\n");
}

/// Import attributes and loaders: JSON, JSONC, TOML, text and file modules, `bunfig.toml` `[loader]` mappings, `import()` with `{ with: { type } }`, and `require` of data files.
#[test]
fn import_attributes_and_loaders() {
    let scratch = Scratch::new("import_attributes_and_loaders");
    scratch.write("blob.bin", r##"x"##);
    scratch.write("bunfig.toml", r##"[loader]
".md" = "text"
".py" = "text"
"##);
    scratch.write("data.json", r##"{"a":1,"nested":{"b":[1,2]},"default":9}
"##);
    scratch.write("data.jsonc", r##"// comment
{"c": 1, /* x */ "d": [1, 2,],}
"##);
    scratch.write("data.toml", r##"title = "t"
[owner]
name = "n"
nums = [1, 2]
"##);
    scratch.write("doc.md", r##"# Heading
"##);
    scratch.write("list.json", r##"[1,2,3]
"##);
    scratch.write("main.mjs", r##"import * as json from "./data.json";
import list from "./list.json";
import * as listNs from "./list.json";
import * as jsonc from "./data.jsonc";
import * as toml from "./data.toml";
import text from "./note.txt";
import * as textNs from "./note.txt";
import asText from "./data.json" with { type: "text" };
import asFile from "./note.txt" with { type: "file" };
import * as fileNs from "./blob.bin";
import md from "./doc.md";
import py from "./script.py";
const j = (v) => JSON.stringify(v);
const rel = (v) => String(v).replaceAll(import.meta.dir, ".");
console.log(j(Object.keys(json)), json.a, j(json.default), j(json.nested));
console.log(j(list), j(Object.keys(listNs)), listNs.__esModule);
console.log(j(Object.keys(jsonc)), j(jsonc.default));
console.log(j(Object.keys(toml)), toml.title, j(toml.owner));
console.log(j(text), j(Object.keys(textNs)));
console.log(j(asText));
console.log(rel(asFile), j(Object.keys(fileNs)), rel(fileNs.default));
console.log(j(md), j(py));
const dynText = await import("./data.json", { with: { type: "text" } });
console.log(j(Object.keys(dynText)), dynText.default === asText);
const dynJson = await import("./data.json");
console.log(dynJson === json);
"##);
    scratch.write("note.txt", r##"hello
world
"##);
    scratch.write("req.cjs", r##"const j = (v) => JSON.stringify(v);
console.log(j(require("./data.json")), j(require("./data.toml")), j(require("./data.jsonc")), j(require("./list.json")));
const req = require("./note.txt");
console.log(j(Object.keys(req)), j(req.default), j(require("./doc.md").default));
"##);
    scratch.write("script.py", r##"print("hi")
"##);
    expect(&scratch, "main.mjs", r##"["a","default","nested"] 1 {"a":1,"nested":{"b":[1,2]},"default":9} {"b":[1,2]}
[1,2,3] ["__esModule","default"] true
["c","d","default"] {"c":1,"d":[1,2]}
["default","owner","title"] t {"name":"n","nums":[1,2]}
"hello\nworld\n" ["default"]
"{\"a\":1,\"nested\":{\"b\":[1,2]},\"default\":9}\n"
./note.txt ["__esModule","default"] ./blob.bin
"# Heading\n" "print(\"hi\")\n"
["default"] true
true
"##);
    expect(&scratch, "req.cjs", r##"{"a":1,"nested":{"b":[1,2]},"default":9} {"title":"t","owner":{"name":"n","nums":[1,2]}} {"c":1,"d":[1,2]} [1,2,3]
["default"] "hello\nworld\n" "# Heading\n"
"##);
}

/// Bun's link errors (`SyntaxError`) and `ResolveMessage`s for `import()`, static imports and `require`.
#[test]
fn resolve_and_link_errors() {
    let scratch = Scratch::new("resolve_and_link_errors");
    scratch.write("bad-default.mjs", r##"import d from "./dep.mjs"; console.log(d);
"##);
    scratch.write("bad-named.mjs", r##"import { missing } from "./dep.mjs"; console.log(missing);
"##);
    scratch.write("bad-path.mjs", r##"import "./nowhere.mjs";
"##);
    scratch.write("bad-reexport.mjs", r##"export { missing } from "./dep.mjs";
"##);
    scratch.write("dep.mjs", r##"export const v = 1;
"##);
    scratch.write("main.mjs", r##"const rel = (v) => String(v).replaceAll(import.meta.dir, ".");
for (const spec of ["./bad-named.mjs", "./bad-default.mjs", "./bad-reexport.mjs", "./bad-path.mjs", "node:nope", "nope-package/sub"]) {
  try { await import(spec); console.log("loaded", spec); } catch (e) { console.log(spec, e.name, rel(e.message), e.code ?? "-"); }
}
try { require("./nowhere"); } catch (e) { console.log(e.name, rel(e.message), e.code, JSON.stringify(e.requireStack?.map(rel)), Object.keys(e).length); }
let e; try { await import("./nowhere2"); } catch (x) { e = x; }
console.log(e instanceof Error, e instanceof ResolveMessage, String(e).startsWith("ResolveMessage: "), rel(JSON.stringify(e)));
try { new ResolveMessage(); } catch (x) { console.log(x.name, x.message); }
"##);
    expect(&scratch, "main.mjs", r##"./bad-named.mjs SyntaxError Export named 'missing' not found in module './dep.mjs'. -
./bad-default.mjs SyntaxError Missing 'default' export in module './dep.mjs'. -
./bad-reexport.mjs SyntaxError export 'missing' not found in './dep.mjs' -
./bad-path.mjs ResolveMessage Cannot find module './nowhere.mjs' imported from ./bad-path.mjs ERR_MODULE_NOT_FOUND
node:nope ResolveMessage No such built-in module: node:nope ERR_UNKNOWN_BUILTIN_MODULE
nope-package/sub ResolveMessage Cannot find package 'nope-package' imported from ./main.mjs ERR_MODULE_NOT_FOUND
ResolveMessage Cannot find module './nowhere'
Require stack:
- ./main.mjs MODULE_NOT_FOUND ["./main.mjs"] 0
true true true {"name":"ResolveMessage","position":null,"message":"Cannot find module './nowhere2' imported from ./main.mjs","level":"error","specifier":"./nowhere2","importKind":"import-statement","referrer":"./main.mjs"}
TypeError Illegal constructor
"##);
}

/// Bun's module type: only `import`/`export` or a top-level `await` make an ES module, whatever the extension; `import.meta` works in CommonJS.
#[test]
fn module_type_detection() {
    let scratch = Scratch::new("module_type_detection");
    scratch.write("esm.mjs", r##"console.log("esm.mjs", typeof module, typeof exports, typeof require, import.meta.require === require);
export {};
"##);
    scratch.write("main.cjs", r##"require("./no-esm.mjs");
console.log("main.cjs", typeof module);
import("./esm.mjs").then(() => import("./tla.js"));
"##);
    scratch.write("no-esm.mjs", r##"console.log("no-esm.mjs", typeof module, typeof exports, typeof require, import.meta.file);
"##);
    scratch.write("tla.js", r##"await 0;
console.log("tla.js", typeof module);
"##);
    expect(&scratch, "main.cjs", r##"no-esm.mjs object object function no-esm.mjs
main.cjs object
esm.mjs undefined undefined function true
tla.js undefined
"##);
}
