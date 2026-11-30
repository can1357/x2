//! `with` through Python context managers in traces: a Python `__enter__` is inlined in the
//! interpreter's `CONT_WITH_ENTER` frame and a bound Python `__exit__` (positional arity 4, or
//! positional parameters and a `*args` that packs the rest) on the normal edge, and every
//! tier prints CPython 3.15's output (`tests/data/jit_with.py.out`): side exits and frame reads
//! inside both methods, methods replaced in the middle of the loop, exceptions raised through
//! and out of them, contextlib managers, a wrapper whose methods call the lock's natives, and
//! the lock family's trace bodies (a non-blocking take of a held lock, a release of a free one,
//! an `RLock`'s recursion and its saved state). `jit_bound_natives.py` checks the bound builtin
//! methods those wrappers use: kept in instance attributes, bound by an attribute load, called
//! with a `*` pack.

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
    assert!(output.status.success(), "x2 {flags:?} {program} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// The tier combinations outputs are compared under; the first is the interpreter alone.
const TIERS: [&[&str]; 5] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--deopt-stress"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-stress"],
];

/// CPython 3.15's output of `jit_with.py`.
const EXPECTED: &str = include_str!("data/jit_with.py.out");

#[test]
fn python_context_managers_print_cpythons_output_in_every_tier() {
    let program = data!("jit_with.py");
    for flags in TIERS {
        assert_eq!(run(flags, program).0, EXPECTED, "under {flags:?}");
    }
}

#[test]
fn bound_builtin_methods_print_cpythons_output_in_every_tier() {
    let program = data!("jit_bound_natives.py");
    let expected = include_str!("data/jit_bound_natives.py.out");
    for flags in TIERS {
        assert_eq!(run(flags, program).0, expected, "under {flags:?}");
    }
}

/// A loop over a Python manager is one trace with both methods inlined: no generic step, and
/// the bound `__exit__` and its packed arguments sunk (`NEWMETHOD` and `NEWTUPLE` in the sink
/// register, `@129`: never allocated on the trace's path).
#[test]
fn python_context_manager_loops_inline_enter_and_exit() {
    let program = data!("jit_with_shape.py");
    let (listing, log) = run(&["--jit=on", "--baseline=off", "--jit-dump=ir,trace"], program);
    assert!(log.contains("install trace"), "no trace:\n{log}");
    assert!(!listing.contains("CALLG"), "a generic step remains:\n{listing}");
    let allocations: Vec<&str> = listing
        .lines()
        .filter(|line| line.contains(" NEWMETHOD ") || line.contains(" NEWTUPLE "))
        .collect();
    assert!(!allocations.is_empty(), "no bound exit:\n{listing}");
    for line in allocations {
        assert!(line.contains(" @129/"), "allocated: {line}\n{listing}");
    }
}
