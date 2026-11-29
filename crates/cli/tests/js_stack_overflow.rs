//! JavaScript stack exhaustion is a catchable Bun-style RangeError in every tier.

mod support;

use std::path::Path;
use std::process::{Command, Output};

const TIERS: &[&[&str]] = &[
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--baseline=off"],
    &[],
];

fn run(flags: &[&str], fixture: &Path) -> Output {
    Command::new(support::x2())
        .args(flags)
        .arg(fixture)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2")
}

#[test]
fn uncaught_stack_overflow_prints_bun_diagnostic() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data/stack_overflow_uncaught.js")
        .canonicalize()
        .expect("resolve fixture");
    let file = fixture.display();
    let expected = format!(
        "1 | Error.stackTraceLimit = 2;\n2 | function f() {{ return f() + 1; }}\n{}^\n\
         RangeError: Maximum call stack size exceeded.\n{}at f ({file}:2:23)\n{}at f ({file}:2:23)\n\n",
        " ".repeat(26), " ".repeat(6), " ".repeat(6),
    );
    for flags in TIERS {
        let result = run(flags, &fixture);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{flags:?}: {stderr}");
        assert!(result.stdout.is_empty(), "{flags:?}");
        assert!(
            stderr.strip_prefix(&expected).is_some_and(|rest| rest.starts_with("Bun v1.4.4 (")),
            "{flags:?}: {stderr}"
        );
    }
}
