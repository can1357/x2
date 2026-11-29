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
