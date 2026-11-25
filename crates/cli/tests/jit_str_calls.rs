//! The tracing JIT's string call fusions against the oracles (outputs from CPython 3.15, and
//! from node, which bun matches): JS `charAt`/`at` as recorded leaves (in range, out of range,
//! negative, fractional, missing, Latin-1/BMP/astral receivers), split-then-join as one
//! literal replace (no occurrence, adjacent and overlapping occurrences, separators at both
//! ends, an empty separator, `$&` replacements, lone-surrogate separators in astral text, a
//! patched `Array.prototype.join`), and `len(s.encode())` (ASCII to astral, a lone surrogate's
//! `UnicodeEncodeError`, other codecs and `errors`, which are not fused). The inputs change in
//! the middle of the hot loops, so the fused groups exit to the interpreter.
//! `jit_str_calls_shape.*` check the IR: the fused helpers or inline loads, not the calls.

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
fn python_split_join_and_encode_length_match_cpython() {
    same_everywhere(
        data!("jit_str_calls.py"),
        include_str!("data/jit_str_calls.py.out"),
    );
}

#[test]
fn javascript_char_at_and_split_join_match_node() {
    same_everywhere(
        data!("jit_str_calls.js"),
        include_str!("data/jit_str_calls.js.out"),
    );
}

#[test]
fn javascript_regexp_replace_traces_with_last_index_and_protocol_guards() {
    let program = data!("jit_regexp_replace.js");
    same_everywhere(program, "regexp replace ok\n");
    let (listing, log) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir,trace"], program);
    assert!(listing.contains("call:js_regexp_replace"), "missing RegExp replace leaf:\n{listing}\n{log}");
    assert!(listing.contains("call:js_literal_match"), "fresh RegExp unnecessarily materialized:\n{listing}\n{log}");
    assert!(listing.contains("call:js_literal_delete"), "fresh class-run deletion not lowered:\n{listing}\n{log}");
}

#[test]
fn javascript_regexp_range_tests_guard_exec_program_and_last_index() {
    let program = data!("jit_regexp_range.js");
    same_everywhere(program, "regexp range ok\n");
    let (ir, log) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir,trace"], program);
    for helper in ["js_regexp_range_search", "js_regexp_range_whole"] {
        assert!(ir.contains(helper), "missing {helper}:\n{ir}\n{log}");
    }
}

#[test]
fn javascript_dying_slice_appends_directly() {
    let program = data!("jit_slice_append.js");
    same_everywhere(program, "slice append ok\n");
    let (listing, log) = ir_listing(program);
    let fused = listing.split("[jit] ir").any(|trace| {
        trace.contains("call:js_append_slice")
            && !trace.contains("call:js_str_slice")
            && !trace.contains("call:js_concat2")
    });
    assert!(fused, "missing standalone fused append trace:\n{listing}\n{log}");
}

/// `sep.join(s.split(old))` becomes one `str_split_join` and `len(s.encode(...))` one
/// `str_utf8_len`: no native method call (split, join or encode) and no generic step.
#[test]
fn python_fused_groups_replace_their_calls() {
    let program = data!("jit_str_calls_shape.py");
    same_everywhere(program, "84000 50000\n");
    let (listing, log) = ir_listing(program);
    for helper in ["str_split_join", "str_utf8_len"] {
        assert!(listing.contains(helper), "missing {helper}:\n{listing}\n{log}");
    }
    for call in ["native_method", "trace_native", "str_join", "CALLG"] {
        assert!(!listing.contains(call), "{call} remains:\n{listing}");
    }
}

/// `s.split(a).join(b)` becomes one `str_split_join`; `charAt`/`at` in and out of range load
/// the cached character or yield the miss constant, so no `js_leaf` call remains.
#[test]
fn javascript_fused_groups_replace_their_calls() {
    let program = data!("jit_str_calls_shape.js");
    same_everywhere(program, "60000 1350\n");
    let (listing, log) = ir_listing(program);
    assert!(listing.contains("str_split_join"), "no fused split-join:\n{listing}\n{log}");
    for call in ["js_leaf", "CALLG"] {
        assert!(!listing.contains(call), "{call} remains:\n{listing}");
    }
}
