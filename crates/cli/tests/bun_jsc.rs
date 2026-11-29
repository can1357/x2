//! The sampling report is written at process exit, so inspect it from the host.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn bun_jsc_sampling_report_at_exit() {
    let scratch = Scratch(std::env::temp_dir().join(format!("x2_bun_jsc_report_{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&scratch.0);
    std::fs::create_dir_all(&scratch.0).expect("create the scratch directory");
    let output = Command::new(support::x2())
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bun_jsc/report.ts"))
        .current_dir(&scratch.0)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("TZ", "UTC")
        .output()
        .expect("run x2");
    assert!(output.status.success() && output.stdout == b"done\n", "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    let reports: Vec<_> = std::fs::read_dir(scratch.0.join("missing/profiles"))
        .expect("the report directory exists")
        .map(|entry| std::fs::read_to_string(entry.expect("an entry").path()).expect("read the report"))
        .collect();
    assert!(reports.len() == 1 && reports[0].contains("Top functions as"), "{reports:?}");
}
