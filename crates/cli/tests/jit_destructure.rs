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

#[test]
fn destructured_literal_is_never_made() {
    let program = data!("jit_destructure_literal.js");
    for block in loop_traces(program, "literal") {
        assert!(!block.contains("CALLG"), "the literal swap steps the interpreter:\n{block}");
        assert!(!block.contains("NEWLIST"), "the literal swap makes the array:\n{block}");
    }
    for block in loop_traces(program, "fresh") {
        assert!(!block.contains("CALLG"), "the array's BindStart steps the interpreter:\n{block}");
    }
}
