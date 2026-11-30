//! Float reductions over integer-computed terms (spectral-norm's inner loop): counted loops
//! drop the overflow and sign checks their bounds prove (docs/contracts/jit-ir.md §11.6) and
//! pair independent divisions across the copies of a strip-unrolled body (§5.12), and every
//! tier still prints the interpreter's bits, NaN, -0, infinities and integer overflow included.

use std::process::Command;

/// The path of `tests/data/NAME`.
macro_rules! data {
    ($name:literal) => {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/", $name)
    };
}

/// Runs x2 with `flags` on `program`: its stdout.
fn run(flags: &[&str], program: &str) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(program)
        .env("PYTHONHASHSEED", "0")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 {flags:?} {program} failed: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The tier combinations outputs are compared under; the first is the interpreter alone.
const TIERS: [&[&str]; 5] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--deopt-stress"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-stress"],
];

#[test]
fn reductions_print_the_interpreters_bits_in_every_tier() {
    for program in [data!("jit_float_reductions.js"), data!("jit_float_reductions.py")] {
        let expected = run(TIERS[0], program);
        assert!(expected.ends_with("reductions ok\n"), "{program}: {expected}");
        for flags in &TIERS[1..] {
            assert_eq!(run(flags, program), expected, "{program} under {flags:?}");
        }
    }
}

#[test]
fn counted_kernels_compute_their_products_unchecked() {
    for program in [data!("jit_float_reductions_kernel.js"), data!("jit_float_reductions_kernel.py")] {
        let listing = run(&["--jit=on", "--baseline=off", "--jit-dump=ir"], program);
        // The loop trace: the one whose body divides.
        let body = listing
            .split("[jit] ir\n")
            .filter_map(|block| block.split_once(" LOOP").map(|(_, body)| body))
            .find(|body| body.contains(" DIV ") || body.contains(" FDIV2 "))
            .unwrap_or_else(|| panic!("no loop trace dividing in {program}:\n{listing}"));
        assert!(body.contains(" MUL "), "{program}: {body}");
        assert!(!body.contains(" MULOV "), "{program}: {body}");
    }
}
