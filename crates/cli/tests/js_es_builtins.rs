//! ECMAScript built-ins against Bun 1.4.4: each `tests/data/es_builtins/<name>.js` runs under
//! x2 in every tier (the interpreter alone, the baseline compiler for every function, the
//! tracing JIT with a low hot-loop threshold) and must print exactly what Bun printed for it,
//! recorded beside it as `<name>.bun.out`. The scripts cover UTF-16 string concatenation and
//! indexing, the `Array` and `String` methods (generic receivers, species, length limits), the well-known
//! symbols, `WeakRef`/`FinalizationRegistry`, subclassing built-ins and functions, the
//! `Error` stack API, the engine's `ReferenceError`/`TypeError` texts, the `DOMException`
//! prototype and its subclasses, `JSON.rawJSON`/`JSON.isRawJSON`, the `CreateDataProperty`
//! semantics of object-literal keys (a computed `__proto__` defines an own property), and a
//! `RegExp`'s own `lastIndex` with the `String` methods' `Symbol.*` lookups defined late. Each
//! ends with a hot loop so the compiled tiers run the natives too.
//!
//! To record a new expectation: `bun tests/data/es_builtins/<name>.js > <name>.bun.out`.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

/// The flags of each tier.
const TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--jit-hotloop=4"],
];

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/es_builtins")
}

/// Runs `<name>.js` in every tier and compares stdout with `<name>.bun.out`.
fn check(name: &str) {
    let dir = data_dir();
    let script = dir.join(format!("{name}.js"));
    let expected = std::fs::read_to_string(dir.join(format!("{name}.bun.out"))).expect("read the recorded Bun output");
    for flags in TIERS {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&script)
            .current_dir(&dir)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout == expected,
            "{name}.js under x2 {flags:?} ({:?}) differs from Bun\n--- expected\n{expected}\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
            output.status
        );
    }
}

#[test]
fn utf16_strings() {
    check("utf16");
}

#[test]
fn utf16_indexing() {
    check("utf16_index");
}

#[test]
fn array_methods() {
    check("arrays");
}

#[test]
fn string_methods() {
    check("strings");
}

#[test]
fn string_results_equal_to_their_input() {
    check("string_noop");
}

#[test]
fn well_known_symbols() {
    check("symbols");
}

#[test]
fn weak_refs_and_finalization() {
    check("weak");
}

#[test]
fn subclassing_builtins_and_functions() {
    check("subclass");
}

#[test]
fn error_stack_api() {
    check("errors");
}

#[test]
fn reference_and_call_errors() {
    check("calls");
}

#[test]
fn dom_exception_prototype_and_subclasses() {
    check("dom_exception");
}

#[test]
fn raw_json_values() {
    check("json_raw");
}

#[test]
fn object_literal_keys_create_data_properties() {
    check("proto_literal");
}

#[test]
fn regexp_last_index_and_string_method_protocol() {
    check("regexp");
}

#[test]
fn regexp_literal_identity_and_constructor_static_invalidation() {
    check("literal_statics");
}
