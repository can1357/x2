//! `x2 -m dis` runs the stdlib's `dis.main()`, which shows x2 code in CPython's instruction
//! vocabulary (ADR 0094): a file, standard input, the `-O`/`-P` flags and `--help`.

mod support;

use std::io::Write;
use std::process::{Command, Output, Stdio};

/// Runs `x2 -m dis ARGS…` with `input` on standard input.
fn dis(args: &[&str], input: &str) -> Output {
    let mut child = Command::new(support::x2())
        .args(["-m", "dis"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run x2");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for x2")
}

/// The standard output of a successful run.
fn stdout_of(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn dash_m_dis_prints_cpython_opnames() {
    let path = std::env::temp_dir().join(format!("x2_dis_main_{}.py", std::process::id()));
    std::fs::write(&path, "def f(a):\n    return a + 1\n").expect("write the program");
    let file = path.to_str().expect("UTF-8 temporary path");
    let listing = stdout_of(&dis(&[file], ""));
    let offsets = stdout_of(&dis(&["-O", file], ""));
    let positions = stdout_of(&dis(&["-P", file], ""));
    let _ = std::fs::remove_file(&path);
    assert!(!listing.contains("code <module>"), "{listing}");
    assert!(listing.contains("RESUME                   0"), "{listing}");
    assert!(listing.contains("MAKE_FUNCTION"), "{listing}");
    assert!(
        listing.contains("STORE_NAME               0 (f)"),
        "{listing}"
    );
    assert!(
        listing.contains("Disassembly of <code object f at "),
        "{listing}"
    );
    assert!(
        listing.contains("BINARY_OP                0 (+)"),
        "{listing}"
    );
    assert!(listing.contains("RETURN_VALUE"), "{listing}");
    // `-O` adds the offset column, `-P` the `line:col-line:col` positions.
    assert!(offsets.contains("       RESUME"), "{offsets}");
    assert!(offsets.contains(" 2       MAKE_FUNCTION"), "{offsets}");
    assert!(
        positions.contains("1:0-2:16            MAKE_FUNCTION"),
        "{positions}"
    );

    let stdin = stdout_of(&dis(&[], "x = 1\n"));
    assert!(stdin.contains("STORE_NAME               0 (x)"), "{stdin}");

    let usage = stdout_of(&dis(&["--help"], ""));
    assert!(
        usage.starts_with("usage: x2 -m dis [-h] [-C] [-O] [-P] [-S] [infile]"),
        "{usage}"
    );
}
