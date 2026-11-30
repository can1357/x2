//! A program built from the text paths the tiers specialise, end to end in every tier: a
//! generator stepped through its bound `__next__`, float `bisect` over lists and tuples,
//! `str.join` of fresh lists (bound and method forms, long and short, str subclasses, a
//! non-str item), and `print` to `sys.stdout` (plain, a non-str argument, `file=`, non-ASCII
//! text, `sep`/`end`, several int, float, bool and None arguments, an instance `write` that
//! shadows the method, another instance attribute) and to a `StringIO`. The output is
//! CPython 3.15.2's.

use std::process::Command;

/// The program (`tests/data/text_paths.py`).
const SOURCE: &str = include_str!("data/text_paths.py");

/// CPython 3.15.2's standard output for [`SOURCE`]: its length and 64-bit FNV-1a hash.
const EXPECTED: (usize, u64) = (213_894, 0x2260_8611_ab06_b128);

fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Runs the program with `flags`: its standard output and standard error.
fn run(flags: &[&str]) -> (Vec<u8>, String) {
    let name = format!(
        "x2_text_paths_{}_{}.py",
        std::process::id(),
        flags.concat().replace(['-', '='], "")
    );
    let path = std::env::temp_dir().join(name);
    std::fs::write(&path, SOURCE).expect("write the program");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
        .arg(&path)
        .env("PYTHONHASHSEED", "0")
        .env_remove("PYTHONUNBUFFERED")
        .output()
        .expect("run x2");
    let _ = std::fs::remove_file(&path);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
    (output.stdout, stderr)
}

#[test]
fn every_tier_prints_cpythons_output() {
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=off", "--baseline=off", "--deopt-stress"],
        &["--jit=on", "--baseline=off"],
        &["--jit=on", "--baseline=on"],
        &["--jit=on", "--baseline=off", "--jit-hotloop=7"],
        &["--jit=on", "--baseline=off", "--jit-stress"],
        &["--jit=off", "--baseline=always"],
    ] {
        let (stdout, stderr) = run(flags);
        assert_eq!(
            (stdout.len(), fnv1a(&stdout)),
            EXPECTED,
            "{flags:?}: {} ... stderr: {stderr}",
            String::from_utf8_lossy(&stdout[..stdout.len().min(400)])
        );
    }
}

/// With the JIT on, the stepped generator, the searches and the joins stay in the traces: no
/// recording ends at a call it had to refuse.
#[test]
fn the_text_paths_record_without_refused_calls() {
    let (stdout, events) = run(&["--jit=on", "--baseline=off", "--jit-dump=trace"]);
    assert_eq!((stdout.len(), fnv1a(&stdout)), EXPECTED);
    let refused: Vec<&str> = events
        .lines()
        .filter(|line| line.contains("call into Python: callable object"))
        .collect();
    assert!(refused.is_empty(), "{refused:?}");
}
