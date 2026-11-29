//! Check the native expando fixture against Bun as well, when installed.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

#[test]
fn native_object_expandos_match_bun() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_native_expandos.js");
    let bun = std::env::var_os("BUN");
    match Command::new(bun.as_deref().unwrap_or(OsStr::new("bun"))).arg(script).output() {
        Ok(out) => {
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(out.stdout, include_bytes!("data/js_native_expandos.out").as_slice());
        }
        Err(e) if bun.is_none() && e.kind() == ErrorKind::NotFound => {}
        Err(e) => panic!("cannot launch Bun: {e}"),
    }
}
