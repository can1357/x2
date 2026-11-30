//! Leaf declarations (`MethodDef::as_leaf`) and native special methods with typed entries in
//! traces (ADR 0223). `_x2.leaf_check` raises, `_x2.leaf_pair` allocates (also under
//! `--gc-stress`), the callee of a leaf call is replaced mid-loop, a leaf method's class
//! gains an override mid-loop, and `_x2.LeafBox`'s typed special methods run forward,
//! reflected, in place and as comparisons, `len()` and subscripts, with `NotImplemented` and
//! a subclass's reflected method taking the interpreter's protocol. Every tier prints what
//! the interpreter prints (`tests/data/jit_native_leaves.out`, CPython's output for the same
//! program over pure-Python stand-ins), and the traces call the bodies instead of stepping
//! `CALLG`.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// Runs x2 with `flags` (and the environment `env`) on `program`: its stdout and stderr.
fn run(flags: &[&str], env: &[(&str, &str)], program: &str) -> (String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(program)
        .envs(env.iter().copied())
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} {env:?} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// The tier combinations outputs are compared under.
const TIERS: [&[&str]; 7] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=always", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--deopt-stress"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--gc-stress"],
];

const PROGRAM: &str = data!("jit_native_leaves.py");

#[test]
fn leaves_and_typed_special_methods_print_the_interpreters_results() {
    let expected = include_str!("data/jit_native_leaves.out");
    for flags in TIERS {
        for env in [&[][..], &[("X2_JIT_NOTYPED", "1")][..]] {
            let (stdout, _) = run(flags, env, PROGRAM);
            assert_eq!(stdout, expected, "under {flags:?} {env:?}");
        }
    }
}

/// The `--jit-dump=ir` listing of the program's traces, one block per trace.
fn ir_blocks() -> Vec<String> {
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir"], &[], PROGRAM);
    listing.split("[jit] ir\n").skip(1).map(str::to_owned).collect()
}

/// The lines of `block` calling the call-table row named `name` (`call:N:name`).
fn calls<'a>(block: &'a str, name: &str) -> Vec<&'a str> {
    block
        .lines()
        .filter(|line| {
            line.rsplit(' ')
                .next()
                .and_then(|word| word.strip_prefix("call:"))
                .and_then(|word| word.split_once(':'))
                .is_some_and(|(id, native)| id.parse::<u16>().is_ok() && native == name)
        })
        .collect()
}

/// A trace that calls `name`, the first one.
fn trace_calling(blocks: &[String], name: &str) -> String {
    blocks
        .iter()
        .find(|block| !calls(block, name).is_empty())
        .cloned()
        .unwrap_or_else(|| panic!("no trace calls {name}:\n{}", blocks.concat()))
}

#[test]
fn leaves_are_calls_with_their_declared_effects() {
    let blocks = ir_blocks();
    for name in ["leaf_check", "leaf_pair", "get"] {
        let trace = trace_calling(&blocks, name);
        for line in calls(&trace, name) {
            // Allocating and raising: a collection point, its pc published, an `ERRCHK`.
            assert!(line.contains(" CALLA "), "{name} is an allocating call: {line}");
        }
        assert!(trace.contains("ERRCHK"), "{name} may raise:\n{trace}");
    }
    let pairs = trace_calling(&blocks, "leaf_pair");
    assert!(!pairs.contains("CALLG"), "the leaf_pair loop steps the interpreter:\n{pairs}");
}

#[test]
fn typed_special_methods_are_called_from_traces() {
    let blocks = ir_blocks();
    let operators = trace_calling(&blocks, "__add__");
    for name in ["__radd__", "__eq__", "__lt__", "__getitem__", "__len__"] {
        assert!(!calls(&operators, name).is_empty(), "no typed call of {name}:\n{operators}");
    }
    assert!(!operators.contains("CALLG"), "the operator loop steps the interpreter:\n{operators}");
    for line in calls(&operators, "__eq__").into_iter().chain(calls(&operators, "__lt__")) {
        assert!(line.contains(" CALLN "), "a pure comparison: {line}");
    }
    let (plain, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir"],
        &[("X2_JIT_NOTYPED", "1")],
        PROGRAM,
    );
    assert!(!plain.contains(":__add__"), "X2_JIT_NOTYPED makes no typed call");
}
