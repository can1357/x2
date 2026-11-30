//! A JS main's `site` runs at its first Python import (ADR 0215): the program then sees the
//! `sys.path` and the `sitecustomize` effects a Python script in the same directory sees, and
//! a program that never reaches Python never runs `site`.

mod support;

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Distinguishes scratch directories of tests running in parallel in one process.
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A scratch directory holding a `site/sitecustomize.py` that sets `builtins.SITE_MARK` and
/// creates the file `$MARK` names; removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("x2_deferred_site_{name}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("site")).expect("create the scratch directory");
        let dir = dir.canonicalize().expect("canonical scratch directory");
        let scratch = Self { dir };
        scratch.write(
            "site/sitecustomize.py",
            "import builtins, os\nbuiltins.SITE_MARK = 42\nopen(os.environ['MARK'], 'w').close()\n",
        );
        scratch
    }

    fn write(&self, name: &str, contents: &str) {
        std::fs::write(self.dir.join(name), contents).expect("write a scratch file");
    }

    fn mark(&self) -> PathBuf {
        self.dir.join("site-ran")
    }

    /// Runs `x2 <name>` in the directory with the site directory on `PYTHONPATH` and returns
    /// its standard output.
    fn run(&self, name: &str) -> String {
        let output: Output = Command::new(support::x2())
            .arg(self.dir.join(name))
            .current_dir(&self.dir)
            .env("PYTHONPATH", self.dir.join("site"))
            .env("MARK", self.mark())
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        assert!(
            output.status.success(),
            "{name} failed ({:?})\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("UTF-8 output")
    }

    /// What a Python script in the directory prints: `repr(sys.path)` and the mark.
    fn python_view(&self) -> String {
        self.write("probe.py", "import builtins, sys\nprint(repr(sys.path))\nprint(builtins.SITE_MARK)\n");
        let printed = self.run("probe.py");
        std::fs::remove_file(self.mark()).expect("sitecustomize ran for the Python script");
        printed
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_js_program_without_python_runs_no_site() {
    let scratch = Scratch::new("plain");
    scratch.write("plain.js", "console.log(typeof process.hrtime(), process.argv.length);\n");
    assert_eq!(scratch.run("plain.js"), "object 2\n");
    assert!(!scratch.mark().exists(), "sitecustomize ran for a program without Python");
}

/// The library's own code needs no Python package: `node:os`'s system queries, `Bun`, a plain
/// HTTP `fetch` and the common Node modules leave `site` unrun.
#[test]
fn common_node_apis_run_no_site() {
    let scratch = Scratch::new("apis");
    scratch.write(
        "apis.mjs",
        "import os from \"node:os\";\n\
         import http from \"node:http\";\n\
         for (const name of [\"fs\", \"path\", \"util\", \"crypto\", \"events\", \"stream\", \"net\", \"child_process\",\n\
             \"url\", \"buffer\", \"assert\", \"timers\", \"readline\", \"zlib\", \"worker_threads\", \"string_decoder\",\n\
             \"querystring\", \"dns\", \"perf_hooks\", \"async_hooks\", \"vm\", \"module\"]) await import(`node:${name}`);\n\
         const cpus = os.cpus();\n\
         const nets = Object.values(os.networkInterfaces()).flat();\n\
         console.log(cpus.length > 0 && cpus.every((cpu) => typeof cpu.model === \"string\" && cpu.times.idle >= 0),\n\
             nets.some((net) => net.internal && (net.family === \"IPv4\" || net.family === \"IPv6\")),\n\
             os.uptime() > 0, os.freemem() > 0, typeof Bun.version, Bun.isMainThread);\n\
         const server = http.createServer((request, response) => response.end(\"ok\"));\n\
         server.listen(0, \"127.0.0.1\", async () => {\n\
             const response = await fetch(`http://127.0.0.1:${server.address().port}/`);\n\
             console.log(await response.text());\n\
             server.close();\n\
         });\n",
    );
    assert_eq!(scratch.run("apis.mjs"), "true true true true string true\nok\n");
    assert!(!scratch.mark().exists(), "a library path imported a Python package");
}

#[test]
fn a_dynamic_python_import_sees_site_as_python_does() {
    let scratch = Scratch::new("dynamic");
    let expected = scratch.python_view();
    scratch.write(
        "main.mjs",
        "console.log(\"before\");\n\
         const sys = await import(\"py:sys\");\n\
         const builtins = await import(\"py:builtins\");\n\
         console.log(builtins.repr(sys.path));\n\
         console.log(builtins.SITE_MARK);\n",
    );
    assert_eq!(scratch.run("main.mjs"), format!("before\n{expected}"));
}

#[test]
fn a_static_import_of_a_builtin_module_runs_site_first() {
    let scratch = Scratch::new("static");
    let expected = scratch.python_view();
    scratch.write(
        "main.ts",
        "import sys from \"py:sys\";\n\
         import builtins from \"py:builtins\";\n\
         console.log(builtins.repr(sys.path));\n\
         console.log(builtins.SITE_MARK);\n",
    );
    assert_eq!(scratch.run("main.ts"), expected);
}

#[test]
fn a_worker_runs_site_at_its_first_python_import_only() {
    let scratch = Scratch::new("worker");
    scratch.write(
        "plain_worker.mjs",
        "import { parentPort } from \"node:worker_threads\";\nparentPort.postMessage(\"plain\");\n",
    );
    scratch.write(
        "python_worker.mjs",
        "import { parentPort } from \"node:worker_threads\";\n\
         const builtins = await import(\"py:builtins\");\n\
         parentPort.postMessage(String(builtins.SITE_MARK));\n",
    );
    let main = |name: &str| {
        format!(
            "import {{ Worker }} from \"node:worker_threads\";\n\
             new Worker(\"./{name}\").on(\"message\", (message) => console.log(message));\n"
        )
    };
    scratch.write("plain.mjs", &main("plain_worker.mjs"));
    assert_eq!(scratch.run("plain.mjs"), "plain\n");
    assert!(!scratch.mark().exists(), "sitecustomize ran for a worker without Python");
    scratch.write("python.mjs", &main("python_worker.mjs"));
    assert_eq!(scratch.run("python.mjs"), "42\n");
    assert!(scratch.mark().exists());
}

#[test]
fn a_commonjs_require_of_python_runs_site_first() {
    let scratch = Scratch::new("require");
    let expected = scratch.python_view();
    scratch.write(
        "main.cjs",
        "const sys = require(\"py:sys\");\n\
         const builtins = require(\"py:builtins\");\n\
         console.log(builtins.repr(sys.path));\n\
         console.log(builtins.SITE_MARK);\n",
    );
    assert_eq!(scratch.run("main.cjs"), expected);
}
