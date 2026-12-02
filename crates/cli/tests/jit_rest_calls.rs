//! Calls with rest parameters, spread arguments, `apply`, `Reflect.apply` and `arguments` in
//! traces: `jit_rest_calls.js` prints node's output in every tier (rest arrays that escape,
//! are mutated or captured, callees left in the middle by a type change or an exception,
//! `apply` over arrays of every shape), and the hot loops of `jit_shape_rest_calls.js` inline
//! their callees with no binder step, no `list_extend` helper and their arrays sunk.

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
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} {program} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// The tier combinations outputs are compared under; the first is the interpreter alone.
const TIERS: [&[&str]; 6] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--deopt-stress"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-stress"],
];

#[test]
fn rest_spread_and_apply_calls_print_nodes_output_in_every_tier() {
    let program = data!("jit_rest_calls.js");
    let expected = include_str!("data/jit_rest_calls.js.out");
    for flags in TIERS {
        assert_eq!(run(flags, program).0, expected, "under {flags:?}");
    }
}

/// The IR blocks (`--jit-dump=ir`) of the loop traces recorded in `function`, found by their
/// listing titles (`=== trace N loop at FUNCTION (`), and the recording's trace events.
fn loop_traces(listing: &str, function: &str) -> Vec<String> {
    let title = format!(" loop at {function} (");
    let ids: Vec<&str> = listing
        .lines()
        .filter(|line| line.starts_with("=== trace ") && line.contains(&title))
        .filter_map(|line| line.split(' ').nth(2))
        .collect();
    listing
        .split("[jit] ir\n")
        .skip(1)
        .filter(|block| {
            block
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("trace "))
                .and_then(|rest| rest.split(' ').next())
                .is_some_and(|id| ids.contains(&id))
        })
        .map(|block| block.split("\n=== ").next().unwrap_or(block).to_owned())
        .collect()
}

#[test]
fn rest_and_spread_calls_inline_with_their_arrays_sunk() {
    let program = data!("jit_shape_rest_calls.js");
    let expected = "6000 4504500 4504500 4501500 4507500 18000 4507500 18000 4507500 4507500 4504500\n";
    for flags in TIERS {
        assert_eq!(run(flags, program).0, expected, "under {flags:?}");
    }
    let (listing, log) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=ir,asm,trace"],
        program,
    );
    assert!(!log.contains("binding refused"), "a rest or arguments callee is not inlined:\n{log}");
    // The callee inlined: no interpreter step, no binder or `list_extend` helper; every array
    // the call makes (the rest array, the spread's argument list, the literal) never allocated
    // on the trace's path (`@129`, the sink register). (`apply`, `Reflect.apply` and a method
    // call's spread run their target in a nested call of the native, so a trace calls the
    // native: their loops only check the output.)
    for function in [
        "restLength",
        "restLeading",
        "restItems",
        "restForwarded",
        "spreadLiteral",
        "spreadArray",
    ] {
        let blocks = loop_traces(&listing, function);
        assert!(!blocks.is_empty(), "no loop trace in {function}:\n{log}");
        for block in blocks {
            assert!(!block.contains("CALLG"), "{function} steps the interpreter:\n{block}");
            assert!(!block.contains("call:list_extend"), "{function} extends a list:\n{block}");
            for line in block.lines().filter(|line| line.contains(" NEWLIST ")) {
                assert!(line.contains(" @129/"), "{function} allocates an array: {line}\n{block}");
            }
        }
    }
    // A recording follows a callee only where the interpreter enters it as a frame.
    assert!(!log.contains("loop frame left"), "a recording left the loop frame:\n{log}");
}

/// A sloppy function's `arguments` is made by its helper in the caller's trace, and its
/// `length` and in-bounds items are read in the trace while it has no own-property table.
#[test]
fn arguments_objects_are_made_and_read_in_the_trace() {
    let program = data!("jit_shape_rest_calls.js");
    let (listing, log) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=7", "--jit-dump=ir,asm,trace"],
        program,
    );
    let blocks = loop_traces(&listing, "argumentsLength");
    assert!(!blocks.is_empty(), "no loop trace in argumentsLength:\n{log}");
    for block in blocks {
        assert!(!block.contains("CALLG"), "argumentsLength steps the interpreter:\n{block}");
        assert!(block.contains("call:js_arguments"), "no arguments object:\n{block}");
    }
}
