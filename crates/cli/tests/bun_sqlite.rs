//! Exercise the SQLite operations a composer/settings store needs on a real WAL file.

mod support;

#[test]
fn composer_storage() {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bun_sqlite/composer.ts");
    let output = std::process::Command::new(support::x2())
        .arg(script)
        .output()
        .expect("run the SQLite store scenario");
    assert!(
        output.status.success() && output.stdout == b"ok\n",
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr)
    );
}
