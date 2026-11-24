//! The tracing JIT's string compares against the oracles (outputs from CPython 3.15, and from
//! node, which bun matches): ordering of one-character, equal, prefix, empty, Latin-1, BMP and
//! astral strings (astral against U+E000..U+FFFF orders differently in the two languages),
//! case-insensitive equality (`lower`/`upper`/`casefold`, `toLowerCase`/`toUpperCase`) over
//! mixed-case ASCII, Latin-1 (`É`/`é`, `ß`, `ÿ`, `µ`), Greek final sigma (Python), U+0130 and
//! different lengths, a converted result kept in a local, a str subclass receiver and second
//! receivers that change type in the hot loop (the trace exits between the conversions and the
//! comparison), and slices compared or measured over every clamp case, empty slices, longer and
//! shorter targets, wide strings and bytes (not fused).
//! `jit_str_compare_shape.*` check the IR: the fused helpers, not the conversions, slices or
//! interpreter steps.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// Runs x2 with `flags` on `program`: its stdout and stderr.
fn run(flags: &[&str], program: &str) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(program)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// The tier combinations a program's output is checked under (as `jit_trace_shapes.rs`).
const TIERS: [&[&str]; 4] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--baseline=off"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=on", "--jit-hotloop=3"],
];

/// `program` prints `expected` under every tier combination.
fn same_everywhere(program: &str, expected: &str) {
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
}

/// The IR listing of `program` and the trace events.
fn ir_listing(program: &str) -> (String, String) {
    run(&["--jit=on", "--baseline=off", "--jit-dump=ir,trace"], program)
}

#[test]
fn python_string_compares_match_cpython() {
    same_everywhere(
        data!("jit_str_compare.py"),
        include_str!("data/jit_str_compare.py.out"),
    );
}

#[test]
fn javascript_string_compares_match_node() {
    same_everywhere(
        data!("jit_str_compare.js"),
        include_str!("data/jit_str_compare.js.out"),
    );
}

/// `a < b` is one `str_compare` (a char-table str against `"n"` compares units inline),
/// `x.lower() == y.lower()` and `x.upper() != "WORLD"` one `str_eq_fold` each, `s[a:b] == t`
/// one `str_eq_slice` and `len(s[a:])` arithmetic: no native method call, no slice and no
/// generic step remain.
#[test]
fn python_fused_compares_replace_their_temporaries() {
    let program = data!("jit_str_compare_shape.py");
    same_everywhere(program, "4580 4500 27434\n");
    let (listing, log) = ir_listing(program);
    for helper in ["str_compare", "str_eq_fold", "str_eq_slice"] {
        assert!(listing.contains(helper), "missing {helper}:\n{listing}\n{log}");
    }
    for call in ["native_method", "item_slice", "new_slice", "CALLG"] {
        assert!(!listing.contains(call), "{call} remains:\n{listing}");
    }
}

/// `x < y` is one `js_str_compare`, the `toLowerCase`/`toUpperCase` equalities one
/// `str_eq_fold` each, `slice`/`substring` equalities `str_eq_slice` and their `.length`
/// arithmetic: no leaf call and no generic step (`substring`'s) remain.
#[test]
fn javascript_fused_compares_replace_their_temporaries() {
    let program = data!("jit_str_compare_shape.js");
    same_everywhere(program, "36004\n");
    let (listing, log) = ir_listing(program);
    for helper in ["js_str_compare", "str_eq_fold", "str_eq_slice"] {
        assert!(listing.contains(helper), "missing {helper}:\n{listing}\n{log}");
    }
    for call in ["js_leaf", "CALLG"] {
        assert!(!listing.contains(call), "{call} remains:\n{listing}");
    }
}
