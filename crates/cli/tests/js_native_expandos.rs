//! Ordinary own properties and integrity levels on JS native receivers. Bun is the live
//! oracle when installed; without Bun the self-checking fixture must still run in every tier.

mod support;

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

#[test]
fn native_object_expandos() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_native_expandos.js");
    let success: &[u8] = b"native expandos ok\n";
    let bun = std::env::var_os("BUN");
    let reference = Command::new(bun.as_deref().unwrap_or(OsStr::new("bun")))
        .arg(&script)
        .output();
    let expected = match &reference {
        Ok(out) => {
            assert!(
                out.status.success() && out.stdout.as_slice() == success,
                "Bun {}\nstdout:\n{}\nstderr:\n{}",
                out.status,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            out.stdout.as_slice()
        }
        Err(e) if bun.is_none() && e.kind() == ErrorKind::NotFound => success,
        Err(e) => panic!("cannot launch Bun: {e}"),
    };
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=off", "--baseline=always"],
        &["--jit=on", "--jit-hotloop=4"],
        &["--jit=off", "--baseline=off", "--gc-verify"],
    ] {
        let out = Command::new(support::x2())
            .args(flags)
            .arg(&script)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        assert!(
            out.status.success() && out.stdout.as_slice() == expected,
            "x2 {flags:?} {}\nexpected:\n{}\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(expected),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}
