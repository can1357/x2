//! The standard library's leaf declarations, by family (ADR 0223, roadmap P4 item 2): each
//! fixture calls a family's natives in hot loops, with arguments inside and outside the
//! declared kinds and with raising calls inside traces. Every tier prints what CPython prints
//! (`tests/data/jit_leaves_*.out`), and the loops' traces call the natives' bodies with no
//! generic step (`CALLG`).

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
        .env("PYTHONWARNINGS", "ignore")
        .output()
        .expect("run x2");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "x2 {flags:?} failed: {stderr}");
    (String::from_utf8_lossy(&output.stdout).into_owned(), stderr)
}

/// The tier combinations outputs are compared under.
const TIERS: [&[&str]; 6] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3"],
    &["--jit=on", "--baseline=on"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--deopt-stress"],
    &["--jit=on", "--baseline=off", "--jit-hotloop=3", "--gc-stress"],
];

/// The traces of `program` (`--jit-dump=ir`), one block per trace.
fn ir_blocks(program: &str) -> Vec<String> {
    let (listing, _) = run(&["--jit=on", "--baseline=off", "--jit-hotloop=3", "--jit-dump=ir"], program);
    listing.split("[jit] ir\n").skip(1).map(str::to_owned).collect()
}

/// Whether `block` calls the call-table row named `name` (`call:N:name`).
fn calls(block: &str, name: &str) -> bool {
    block.lines().any(|line| {
        line.rsplit(' ')
            .next()
            .and_then(|word| word.strip_prefix("call:"))
            .and_then(|word| word.split_once(':'))
            .is_some_and(|(id, native)| id.parse::<u16>().is_ok() && native == name)
    })
}

/// `program` prints `expected` in every tier, and some trace calls each of `natives` without
/// a generic step.
fn family(program: &str, expected: &str, natives: &[&str]) {
    for flags in TIERS {
        let (stdout, _) = run(flags, program);
        assert_eq!(stdout, expected, "under {flags:?}");
    }
    let blocks = ir_blocks(program);
    for native in natives {
        let trace = blocks
            .iter()
            .find(|block| calls(block, native))
            .unwrap_or_else(|| panic!("no trace calls {native}:\n{}", blocks.concat()));
        assert!(!trace.contains("CALLG"), "the loop calling {native} steps the interpreter:\n{trace}");
    }
}

#[test]
fn hashlib() {
    family(
        data!("jit_leaves_hashlib.py"),
        include_str!("data/jit_leaves_hashlib.out"),
        &["openssl_md5", "openssl_sha256", "hexdigest", "digest", "update"],
    );
}

#[test]
fn math() {
    family(
        data!("jit_leaves_math.py"),
        include_str!("data/jit_leaves_math.out"),
        &[
            "exp", "log", "atan2", "hypot", "log10", "pow", "copysign", "fmod", "frexp", "ldexp", "erf",
            "radians", "isclose", "gcd", "lcm", "isqrt", "comb", "perm", "factorial",
        ],
    );
}

#[test]
fn operator() {
    family(
        data!("jit_leaves_operator.py"),
        include_str!("data/jit_leaves_operator.out"),
        &[
            "add", "mul", "sub", "floordiv", "mod", "and_", "lshift", "truediv", "lt", "eq", "truth", "is_not",
            "iadd", "_compare_digest",
        ],
    );
}

#[test]
fn os_path() {
    family(
        data!("jit_leaves_os_path.py"),
        include_str!("data/jit_leaves_os_path.out"),
        &["_path_normpath", "_path_splitroot_ex", "fspath"],
    );
}

/// Methods of ported classes may run Python: traces call their bodies directly at depth 0.
#[test]
fn port_methods() {
    family(
        data!("jit_leaves_port_methods.py"),
        include_str!("data/jit_leaves_port_methods.out"),
        &["_validate_method", "_validate_path", "_encode_request", "_output"],
    );
}

/// A profile function set after the leaf call sites compiled still sees every native call,
/// in every tier.
#[test]
fn profiled_leaves() {
    family(
        data!("jit_leaves_profiled.py"),
        include_str!("data/jit_leaves_profiled.out"),
        &["crc32", "upper", "log"],
    );
}

#[test]
fn str_and_bytes_methods() {
    family(
        data!("jit_leaves_str_bytes.py"),
        include_str!("data/jit_leaves_str_bytes.out"),
        // The `str` methods with an inline rule (`NATIVE_METHODS`: `lower`, `isdigit`,
        // `rjust`, `zfill`, ...) keep it and its fusions; their `bytes` twins are leaves.
        &[
            "upper", "isalpha", "rfind", "count", "strip", "split", "replace", "partition", "removeprefix",
            "ljust", "hex",
        ],
    );
}

#[test]
fn struct_() {
    family(
        data!("jit_leaves_struct.py"),
        include_str!("data/jit_leaves_struct.out"),
        &["pack", "unpack", "unpack_from", "calcsize"],
    );
}

#[test]
fn zlib_and_binascii() {
    family(
        data!("jit_leaves_zlib_binascii.py"),
        include_str!("data/jit_leaves_zlib_binascii.out"),
        &["crc32", "adler32", "crc_hqx", "hexlify", "unhexlify", "b2a_base64", "a2b_base64", "b2a_hex", "a2b_hex"],
    );
}
