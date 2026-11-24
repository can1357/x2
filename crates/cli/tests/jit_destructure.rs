//! JavaScript array destructuring of array literals (`Cx::bind_literal`, `JsControl`
//! `ArrayIntact`): array patterns, `for … of`, spreads and `for … in` print what node prints in
//! every tier, also after `Array.prototype[Symbol.iterator]` is replaced and restored; a
//! destructured array literal's hot loop runs without interpreter steps (`CALLG`) and never
//! makes the array (`NEWLIST`).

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

/// The tier combinations a program's output is checked under.
const TIERS: [&[&str]; 6] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=always", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--deopt-stress"],
];

/// `program` prints `expected` under every tier combination.
fn same_everywhere(program: &str, expected: &str) {
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
}

/// The IR blocks (`--jit-dump=ir`) of the loop traces recorded in the function `function`
/// of `program`, found by their listing titles (`=== trace N loop at FUNCTION (`).
fn loop_traces(program: &str, function: &str) -> Vec<String> {
    let (listing, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir,asm"],
        program,
    );
    let title = format!(" loop at {function} (");
    let ids: Vec<&str> = listing
        .lines()
        .filter(|line| line.starts_with("=== trace ") && line.contains(&title))
        .filter_map(|line| line.split(' ').nth(2))
        .collect();
    let blocks: Vec<String> = listing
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
        .collect();
    assert!(!blocks.is_empty(), "no loop trace in {function}:\n{listing}");
    blocks
}

/// The first spread returns its target to the same temporary. A collection inside the
/// spread can clear the old result slot; the second `Math.round` steps the interpreter
/// and must write back the live target before the second spread reloads it.
#[test]
fn redefined_spread_result_survives_collection() {
    let (stdout, _) = run(
        &["--jit=on", "--jit-hotloop=3", "--gc-stress"],
        data!("jit_spread_result.js"),
    );
    assert_eq!(stdout, "4000\n");
}

#[test]
fn javascript_destructuring_and_iteration_match_node_in_every_tier() {
    same_everywhere(data!("jit_destructure.js"), include_str!("data/jit_destructure_js.out"));
}


#[test]
fn destructured_literal_is_never_made() {
    let program = data!("jit_destructure_literal.js");
    same_everywhere(program, "986196\n658002\n");
    for block in loop_traces(program, "literal") {
        assert!(!block.contains("CALLG"), "the literal swap steps the interpreter:\n{block}");
        assert!(!block.contains("NEWLIST"), "the literal swap makes the array:\n{block}");
    }
    for block in loop_traces(program, "fresh") {
        assert!(!block.contains("CALLG"), "the array's BindStart steps the interpreter:\n{block}");
    }
}


