//! Float reductions over integer-computed terms (spectral-norm's inner loop): counted loops
//! drop the overflow and sign checks their bounds prove (docs/contracts/jit-ir.md §11.6) and
//! pair independent divisions across the copies of a strip-unrolled body (§5.12), and every
//! tier still prints the interpreter's bits, NaN, -0, infinities and integer overflow included.
//! The running sum needs no register-to-register copies in the loop. Packing the divisors
//! for x86-64 `divpd` uses a separate scratch register, never a loop-carried value.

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

/// `math.sqrt`'s domain guard lets NaN and -0.0 through and raises below zero in every tier,
/// also where folding drops it on a sum of squares (jit-ir.md §5.2).
#[test]
fn sqrt_domain_guard_matches_the_interpreter_in_every_tier() {
    let program = data!("jit_sqrt_domain.py");
    let expected = run(TIERS[0], program);
    assert!(expected.ends_with("sqrt ok\n"), "{expected}");
    assert!(expected.contains("nan"), "NaN passes the guard: {expected}");
    assert!(expected.contains("late:"), "a negative operand raises: {expected}");
    for flags in &TIERS[1..] {
        assert_eq!(run(flags, program), expected, "under {flags:?}");
    }
}

/// Whether a listing line is a register-to-register float move (`fmov d1, d2`,
/// `movaps xmm1, xmm2`, `movsd xmm1, xmm2`, ...).
fn float_move(line: &str) -> bool {
    let mut words = line.split(';').next().unwrap_or("").split_whitespace().skip(1);
    let Some(mnemonic) = words.next() else { return false };
    let register = |word: &str| {
        let word = word.trim_end_matches(',');
        word.strip_prefix("xmm")
            .or_else(|| word.strip_prefix('d'))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let operands: Vec<&str> = words.collect();
    ["fmov", "movaps", "movapd", "movsd", "vmovaps", "vmovapd", "vmovsd"].contains(&mnemonic)
        && operands.len() == 2
        && operands.iter().all(|word| register(word))
}

#[test]
fn a_float_sum_keeps_its_register_around_the_loop() {
    for program in [data!("jit_float_reductions_kernel.js"), data!("jit_float_reductions_kernel.py")] {
        let listing = run(&["--jit=on", "--baseline=off", "--jit-dump=asm"], program);
        let mut bodies = 0;
        for trace in listing.split("\n=== ").filter(|trace| trace.contains(" loop at ")) {
            let Some((_, body)) = trace.split_once(" nil LOOP") else { continue };
            let Some((body, _)) = body.split_once("; -> loop") else { continue };
            bodies += 1;
            // SSE2 `unpcklpd` is destructive. FDIV2 copies the low divisor into the
            // reserved scratch xmm15 before packing it, not to shuffle a carried sum.
            let mut packing = false;
            let moves: Vec<&str> = body.lines().filter(|line| {
                if line.starts_with(";; ") {
                    packing = line.contains(" flt FDIV2 ");
                }
                float_move(line) && !(packing && line.contains(" movaps xmm15, "))
            }).collect();
            assert!(moves.is_empty(), "{program}: float moves in the loop body {moves:?}\n{body}");
        }
        assert!(bodies > 0, "{program}: no loop trace\n{listing}");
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
