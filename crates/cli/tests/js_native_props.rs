//! JavaScript own properties of native functions: `length` and `name` descriptors (Bun's
//! values), expandos stored, defined, deleted and frozen from JS, `bind`'s computed `name`
//! and `length`, and that Python's attribute protocol on builtins is unchanged. Each script
//! runs in the interpreter, the baseline tier and the tracing JIT (with loops hot enough to
//! compile the property accesses) and prints `ok`.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

const JS: &str = r#"
"use strict";
function assert(condition, label) {
    if (!condition) throw new Error("assertion failed: " + label);
}
function throws(body, label) {
    try {
        body();
    } catch (error) {
        assert(error instanceof TypeError, label + ": a TypeError, got " + error);
        return;
    }
    throw new Error(label + ": no TypeError");
}
const describe = (f, k) => JSON.stringify(Object.getOwnPropertyDescriptor(f, k));

// Defaults, before any store.
assert(describe(Math.max, "name") === '{"value":"max","writable":false,"enumerable":false,"configurable":true}', "name descriptor");
assert(describe(Math.max, "length") === '{"value":2,"writable":false,"enumerable":false,"configurable":true}', "length descriptor");
assert(Object.getOwnPropertyNames(Math.min).join() === "length,name", "own names");
assert(Object.keys(Math.min).length === 0, "no enumerable keys");
assert(Math.abs.hasOwnProperty("name") && Object.hasOwn(Math.abs, "length"), "hasOwn");
assert("name" in Math.abs && "call" in Math.abs && !("nope" in Math.abs), "in");

// Expandos, read back in hot loops.
const f = Math.hypot;
f.ptr = 5;
f[Symbol.for("tag")] = "t";
let total = 0;
for (let i = 0; i < 2000; i++) total += f.ptr + f.length + f.name.length;
assert(total === 2000 * (5 + 2 + 5), "hot expando reads " + total);
assert(f[Symbol.for("tag")] === "t", "symbol expando");
assert(Object.keys(f).join() === "ptr", "enumerable expando");
assert(Object.getOwnPropertyNames(f).join() === "length,name,ptr", "names with an expando");
assert(Object.getOwnPropertySymbols(f).length === 1, "symbol keys");
for (let i = 0; i < 2000; i++) f.ptr = i;
assert(f.ptr === 1999, "hot expando stores");
f.method = function () { return this === f; };
assert(f.method(), "own method called with the function as this");

// Read-only defaults and deletion.
throws(() => { f.length = 9; }, "assigning a read-only length");
assert(f.length === 2, "length unchanged");
assert(delete f.name, "delete name");
assert(f.name === "", "name inherited from Function.prototype after delete");
assert(Object.getOwnPropertyNames(f).join() === "length,ptr,method", "names after delete");
throws(() => { f.name = "x"; }, "inherited read-only name");
Object.defineProperty(f, "name", { value: "renamed", configurable: true });
assert(f.name === "renamed", "defined name");
assert(delete f.ptr && f.ptr === undefined, "delete an expando");
Object.defineProperty(f, "getter", { get() { return 42; }, configurable: true });
assert(f.getter === 42, "accessor on a native");

// Integrity levels.
const g = Math.trunc;
assert(Object.isExtensible(g), "extensible");
Object.freeze(g);
assert(Object.isFrozen(g) && !Object.isExtensible(g), "frozen");
throws(() => { g.extra = 1; }, "adding to a frozen native");
throws(() => { delete g.name; }, "deleting from a frozen native");

// bind computes name and length once, as own properties.
const b = Math.max.bind(null, 1);
assert(b.name === "bound max" && b.length === 1, "bound native");
assert(Object.getOwnPropertyNames(b).join() === "length,name", "bound names");
function three(a, b, c) {}
const bb = three.bind(null, 1, 2, 3, 4);
assert(bb.name === "bound three" && bb.length === 0, "bound JS function");
assert(bb.bind(null).name === "bound bound three", "bound twice");

// Anonymous built-in functions.
new Promise((resolve, reject) => {
    assert(resolve.name === "" && resolve.length === 1 && reject.name === "" && reject.length === 1, "resolving functions");
});
const { revoke } = Proxy.revocable({}, {});
assert(revoke.name === "" && revoke.length === 0, "revoke");
console.log("ok");
"#;

const PY: &str = r#"
import math
try:
    math.sqrt.foo = 1
except AttributeError as error:
    assert "no __dict__" in str(error) or "has no attribute" in str(error), error
else:
    raise AssertionError("setting an attribute of a builtin must raise")
assert math.sqrt.__name__ == "sqrt"
assert not hasattr(math.sqrt, "name")
assert not hasattr(len, "__dict__")
print("ok")
"#;

/// A fresh directory holding the scripts, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_in_every_tier(dir: &Path, script: &Path) {
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=off", "--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
        &["--jit=off", "--baseline=off", "--gc-verify"][..],
    ] {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(script)
            .current_dir(dir)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.lines().last() == Some("ok"),
            "x2 {flags:?} {} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            script.display(),
            output.status
        );
    }
}

#[test]
fn native_function_properties() {
    let dir = std::env::temp_dir().join(format!("x2_js_native_props_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    let js = scratch.0.join("natives.js");
    std::fs::write(&js, JS).expect("write the JS script");
    run_in_every_tier(&scratch.0, &js);
    let py = scratch.0.join("natives.py");
    std::fs::write(&py, PY).expect("write the Python script");
    run_in_every_tier(&scratch.0, &py);
}
