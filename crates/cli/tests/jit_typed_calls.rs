//! Typed native calls (ADR 0184, docs/contracts/jit-ir.md §6.3): natives with a `NativeSig`
//! called from hot loops give the same output in every tier (the `Math` and `Atomics.load`
//! pilots also Bun's, `tests/data/jit_typed_math.out` from Bun 1.4.4), and traces call them as
//! one typed call instead of `CALLG`.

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

/// The tier combinations outputs are compared under; the first is the interpreter alone.
const TIERS: [&[&str]; 6] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=always", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--deopt-stress"],
];

/// `program`'s output in every tier, with typed calls and without (`X2_JIT_NOTYPED`): all
/// equal; the interpreter's.
fn same_everywhere(program: &str) -> String {
    let (expected, _) = run(TIERS[0], &[], program);
    for flags in TIERS {
        for env in [&[][..], &[("X2_JIT_NOTYPED", "1")][..]] {
            let (stdout, _) = run(flags, env, program);
            assert_eq!(stdout, expected, "under {flags:?} {env:?}");
        }
    }
    expected
}

/// The `--jit-dump=ir` listing of `program`'s traces, one block per trace.
fn ir_blocks(program: &str) -> Vec<String> {
    let (listing, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir"],
        &[],
        program,
    );
    listing
        .split("[jit] ir\n")
        .skip(1)
        .map(str::to_owned)
        .collect()
}

/// Whether an IR block has a typed call of the native `name` (`call:N:name`).
fn calls(block: &str, name: &str) -> bool {
    block.lines().any(|line| {
        line.rsplit(' ')
            .next()
            .and_then(|word| word.strip_prefix("call:"))
            .and_then(|word| word.split_once(':'))
            .is_some_and(|(id, native)| id.parse::<u16>().is_ok() && native == name)
    })
}

#[test]
fn checked_literal_calls_preserve_observable_properties_and_brands() {
    let program = data!("jit_checked_literals.js");
    // Bun 1.4.4's output: frozen and described sources, symbols after strings,
    // non-enumerable keys skipped, deletes, weak probes, Math.round's -0 and closes.
    let expected = "850 5625 51 7 skip,b\n\
        q,r|first,q,r,last|a,c|-;z,x,Symbol(tag)|first,z,y,x,last,Symbol(tag)|a,c|3; 750 150 300";
    for flags in TIERS {
        let (out, _) = run(flags, &[], program);
        assert_eq!(out.trim(), expected, "under {flags:?}");
    }
}

#[test]
fn math_and_atomics_pilots_match_bun_in_every_tier() {
    let output = same_everywhere(data!("jit_typed_math.js"));
    assert_eq!(output, include_str!("data/jit_typed_math.out"));
}

#[test]
fn math_and_atomics_pilots_are_typed_calls() {
    let blocks = ir_blocks(data!("jit_typed_math.js"));
    let sum = blocks
        .iter()
        .find(|block| calls(block, "atan2") && calls(block, "log"))
        .unwrap_or_else(|| panic!("no trace calls atan2 and log:\n{}", blocks.concat()));
    assert!(!sum.contains("CALLG"), "the sum loop steps the interpreter:\n{sum}");
    for line in sum.lines().filter(|line| line.contains(":atan2") || line.ends_with(":log")) {
        assert!(line.contains(" CALLN "), "a pure call: {line}");
    }
    let loads = blocks
        .iter()
        .find(|block| calls(block, "load"))
        .unwrap_or_else(|| panic!("no typed call of Atomics.load:\n{}", blocks.concat()));
    // Read-only, but raising and allocating (an error, a BigInt element).
    for line in loads.lines().filter(|line| line.ends_with(":load")) {
        assert!(line.contains(" CALLA "), "an allocating call: {line}");
    }
    let (asm, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=asm"],
        &[],
        data!("jit_typed_math.js"),
    );
    assert!(asm.contains("call:atan2"), "the asm listing names the call");
    let (plain, _) = run(
        &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir"],
        &[("X2_JIT_NOTYPED", "1")],
        data!("jit_typed_math.js"),
    );
    assert!(!plain.contains(":atan2"), "X2_JIT_NOTYPED makes no typed call");
}

#[test]
fn shared_intrinsics_handle_boundaries_and_guard_exits() {
    for (program, kernels) in [
        (data!("jit_shared_intrinsics.py"), &[" CTZ ", " CLZ ", ":latin1_find_byte"][..]),
        (data!("jit_shared_intrinsics.js"), &[":js_substr", ":latin1_find_byte", ":js_str_index_of", ":js_str_slice", ":js_str_includes", ":js_atob", ":js_btoa", ":js_repeat"][..]),
    ] {
        let blocks = ir_blocks(program);
        for kernel in kernels {
            assert!(blocks.iter().any(|b| b.contains(kernel)), "no {kernel} in {program}");
        }
    }
}

#[test]
fn collection_loops_and_computed_affixes_step_in_ir() {
    let output = same_everywhere(data!("jit_collection_loops.js"));
    assert_eq!(output, "collection loops ok\n");
    let blocks = ir_blocks(data!("jit_collection_loops.js"));
    for kernel in [":js_table_iter_entry", ":js_str_affix", ":js_empty_collection"] {
        assert!(blocks.iter().any(|b| b.contains(kernel)), "no {kernel}");
    }
}

#[test]
fn number_predicate_traces_preserve_coercion_and_rebinding() {
    for (program, names) in [
        (data!("jit_number_predicates.py"), ["isfinite", "isnan"]),
        (data!("jit_number_predicates.js"), ["isFinite", "isNaN"]),
    ] {
        let blocks = ir_blocks(program);
        assert!(blocks.iter().any(|b| b.contains(" ABS ")), "no finite check in {program}");
        for name in names {
            assert!(!blocks.iter().any(|b| calls(b, name)), "typed call of {name} in {program}");
        }
        assert!(blocks.concat().contains("predicates ok"), "unfinished {program}");
    }
}

#[test]
fn every_sig_kind_agrees_across_tiers_in_python() {
    let output = same_everywhere(data!("jit_typed_calls.py"));
    assert!(output.ends_with("asserts ok\n"), "{output}");
    let blocks = ir_blocks(data!("jit_typed_calls.py"));
    for (name, op) in [
        ("sig_mix", " CALLN "),
        ("sig_count", " CALLL "),
        ("sig_bump", " CALLS "),
        ("sig_checked", " CALLA "),
    ] {
        let line = blocks
            .iter()
            .flat_map(|block| block.lines())
            .find(|line| line.ends_with(&format!(":{name}")))
            .unwrap_or_else(|| panic!("no typed call of {name}:\n{}", blocks.concat()));
        assert!(line.contains(op), "{name} is a{op}call: {line}");
    }
}

#[test]
fn every_sig_kind_agrees_across_tiers_in_javascript() {
    let output = same_everywhere(data!("jit_typed_calls.js"));
    assert!(
        output.ends_with("check -2147483648 4294967295 0.10000000149011612 18446744073709552000\n"),
        "{output}"
    );
    let blocks = ir_blocks(data!("jit_typed_calls.js"));
    for name in ["sig_mix", "sig_i8", "sig_f32_in", "sig_not", "sig_bump", "sig_count"] {
        assert!(
            blocks.iter().any(|block| calls(block, name)),
            "no typed call of {name}:\n{}",
            blocks.concat()
        );
    }
}
