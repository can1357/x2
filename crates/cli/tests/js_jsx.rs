//! Parser failures have host diagnostics (the exit status is not fixed).

mod support;

use std::path::Path;
use std::process::Command;

#[test]
fn syntax_errors() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_jsx/errors");
    for (name, diagnostic) in [
        ("bad.ts", None),
        ("bad.mjs", None),
        ("mismatch.jsx", Some("Expected closing JSX tag to match opening tag \"<p>\"")),
        ("entity.tsx", Some("Invalid JSX entity escape: #X41")),
    ] {
        let out = Command::new(support::x2()).arg(dir.join(name)).current_dir(&dir)
            .env("PYTHONHASHSEED", "0").env("PYTHONDONTWRITEBYTECODE", "1")
            .env("X2_CODE_CACHE", "0").env_remove("NODE_ENV").output().unwrap();
        assert!(!out.status.success(), "{name} should fail");
        if let Some(message) = diagnostic {
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(err.contains(message), "{name}: expected {message:?} in stderr:\n{err}");
        }
    }
}
