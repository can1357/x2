//! Bun's module semantics through the `x2` binary: `import.meta`, module namespace objects
//! and live bindings, CommonJS/ES module interop, resolution (`node_modules`, `package.json`
//! `exports`/`imports` conditions, workspaces), import attributes and loaders. Each expected
//! output is what Bun 1.4.4 prints for the same files (paths are written relative to the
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
