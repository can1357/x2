//! Assignment to a name no scope declares (ECMAScript `PutValue` on an unresolvable
//! reference): each probe under `tests/data/js_globals/` runs under x2 in every tier (the
//! interpreter alone, the baseline compiler for every function, the tracing JIT with a low
//! hot-loop threshold) and must print exactly what Node 26.2 printed for it, recorded beside
//! it as `<probe stem>.node.out`.
//!
//! `assign.js` is sloppy CommonJS: the assignment writes the global object, so setters run,
//! a refused store is silent, `globalThis` sees the value, and compound, update,
//! destructuring and `for … of`/`for … in` targets go through the same path (its hot loop
//! keeps the compiled tiers on the store). `strict.mjs` is an ES module and
//! `strict_function.js` a sloppy file with `"use strict"` functions, class members and
//! object methods: an unresolvable assignment there throws `ReferenceError` unless the
//! global object already holds the name.
//!
//! To record a new expectation:
//! `node --no-warnings tests/data/js_globals/<probe> > <stem>.node.out`.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

/// The flags of each tier.
const TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--jit-hotloop=4"],
];

/// The directory holding the probes and their recorded Node outputs.
fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_globals")
}

/// Runs `<probe>` in every tier and compares stdout with `<probe stem>.node.out`.
fn check(probe: &str) {
    let dir = data_dir();
    let stem = probe.rsplit_once('.').map_or(probe, |(stem, _)| stem);
    let expected = std::fs::read_to_string(dir.join(format!("{stem}.node.out")))
        .expect("read the recorded Node output");
    for flags in TIERS {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(dir.join(probe))
            .current_dir(&dir)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout == expected,
            "{probe} under x2 {flags:?} ({:?}) differs from Node\n--- expected\n{expected}\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
            output.status
        );
    }
}

#[test]
fn sloppy_assignments_write_the_global_object() {
    check("assign.js");
}

#[test]
fn strict_module_assignments_throw_reference_error() {
    check("strict.mjs");
}

#[test]
fn strict_functions_and_class_members_throw_reference_error() {
    check("strict_function.js");
}
