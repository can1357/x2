//! Host-dependent async checks: Node is a live oracle when installed, and an
//! uncaught rejection includes a platform-dependent diagnostic.

mod support;

use std::path::Path;
use std::process::Command;

#[test]
fn generator_results_match_node() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_async");
    for (script, golden) in [("generator_resume/main.js", "generator_resume/main.js.out"), ("native_methods/main.js", "native_methods/main.out")] {
        match Command::new("node").arg(root.join(script)).output() {
            Ok(node) => {
                assert!(node.status.success(), "{}", String::from_utf8_lossy(&node.stderr));
                assert_eq!(node.stdout, std::fs::read(root.join(golden)).unwrap());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("run node: {error}"),
        }
    }
}

#[test]
fn unhandled_rejection_exits_with_code_one() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/js_async/unhandled");
    let out = Command::new(support::x2()).arg(dir.join("failing.ts")).current_dir(dir)
        .env("PYTHONHASHSEED", "0").env("PYTHONDONTWRITEBYTECODE", "1").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"sync end\n");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Uncaught (in promise) Error: boom"), "{err}");
}
