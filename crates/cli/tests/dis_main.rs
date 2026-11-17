//! `x2 -m dis FILE` prints x2 listings through the stdlib's `dis.main()` (ADR 0081).

use std::process::Command;

#[test]
fn dash_m_dis_prints_x2_listings() {
    let path = std::env::temp_dir().join(format!("x2_dis_main_{}.py", std::process::id()));
    std::fs::write(&path, "def f(a):\n    return a + 1\n").expect("write the program");
    let output = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["-m", "dis"])
        .arg(&path)
        .output()
        .expect("run x2");
    let _ = std::fs::remove_file(&path);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "x2 failed: {stderr}");
    assert!(stdout.starts_with("code <module> name=<module>"), "{stdout}");
    assert!(stdout.contains("Disassembly of <code object f at "), "{stdout}");
    assert!(stdout.contains("MAKE_FUNCTION"), "{stdout}");

    let help = Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(["-m", "dis", "--help"])
        .output()
        .expect("run x2");
    let usage = String::from_utf8_lossy(&help.stdout);
    assert!(usage.starts_with("usage: x2 -m dis [-h]"), "{usage}");
}
