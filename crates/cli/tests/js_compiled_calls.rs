//! Calls compiled code answers without the native helper's published call: private member
//! reads, stores, declarations and brand checks on an instance's own fields, and `new` of a
//! builtin class through its direct construction. Every tier prints what Bun prints, with the
//! baseline tier compiling the call sites after the interpreter planned them, and under
//! collection and deoptimization stress.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// The tier combinations outputs are compared under: the baseline tier compiles each function
/// after a few calls, once its call sites hold their plans.
const TIERS: [&[&str]; 5] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=on", "--baseline-hotfunc=8"],
    &["--jit=off", "--baseline=on", "--baseline-hotfunc=8", "--gc-stress"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=on", "--deopt-stress"],
];

/// `program` prints `expected` in every tier.
fn prints(program: &str, expected: &str) {
    for flags in TIERS {
        let output = Command::new(env!("CARGO_BIN_EXE_x2")).args(flags).arg(program).output().expect("run x2");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "x2 {flags:?}: {stderr}");
    }
}

#[test]
fn private_members_of_own_fields_keep_their_semantics() {
    prints(data!("js_compiled_private_members.js"), "9039000 6000 3000 30 30 210\n");
}

#[test]
fn builtin_classes_construct_directly_with_their_semantics() {
    prints(data!("js_compiled_builtin_new.js"), "2420876 trueobject\n");
}
