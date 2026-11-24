//! The `Bun` global's process members (`Bun.spawn`, `Bun.spawnSync`, `Subprocess`, `FileSink`,
//! `Bun.Terminal`, the IPC channel) and utilities (`which`, `gc`, `sleepSync`, `unsafe`, …):
//! each probe in `data/bun_spawn/` runs under `x2` with the interpreter alone, the baseline
//! tier and the tracing JIT, and must print exactly what Bun 1.4.4 printed for it (the
//! `.out` file next to it, recorded with `bun <probe>.ts` on macOS, where signal numbers,
//! terminal flags and `posix_spawn` errors are the ones below).

#![cfg(target_os = "macos")]

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

const TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--jit-hotloop=4"],
];

/// A fresh copy of the probe directory, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("x2_bun_spawn_{name}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the scratch directory");
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/bun_spawn");
        for entry in std::fs::read_dir(&data).expect("read the probe directory") {
            let path = entry.expect("probe entry").path();
            if path.extension().is_some_and(|ext| ext == "ts") {
                std::fs::copy(&path, dir.join(path.file_name().expect("file name"))).expect("copy a probe");
            }
        }
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `<probe>.ts` in every tier and compares its stdout with `<probe>.out`.
fn check(probe: &str) {
    let expected_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/data/bun_spawn/{probe}.out"));
    let expected = std::fs::read_to_string(&expected_path).expect("read the recorded output");
    for flags in TIERS {
        let scratch = Scratch::new(probe);
        let script = scratch.0.join(format!("{probe}.ts"));
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&script)
            .current_dir(&scratch.0)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout == expected,
            "x2 {flags:?} {probe}.ts ({:?})\n--- expected (bun)\n{expected}\n--- got\n{stdout}\n--- stderr\n{stderr}",
            output.status
        );
    }
}

#[test]
fn bun_object_members_and_utilities() {
    check("bun_object");
}

#[test]
fn semver_order_and_ranges() {
    check("semver");
}

#[test]
fn bun_color_formats_and_palette() {
    check("color");
}

#[test]
fn deep_equals_graphs_views_and_accessors() {
    check("deep_equals");
}

#[test]
fn terminal_display_columns_and_ansi() {
    check("display");
}

#[test]
fn glob_match_and_document_discovery() {
    check("glob");
}

#[test]
fn harness_imports_resolve() {
    check("harness_imports");
}

#[test]
fn spawn_argument_errors() {
    check("spawn_errors");
}

#[test]
fn processes_exit_signals_stdin_and_sync_results() {
    check("processes");
}

#[test]
fn ipc_json_and_advanced() {
    check("ipc");
}

#[test]
fn terminals() {
    check("terminal");
}

#[test]
fn output_streams_and_web_bodies() {
    check("streams");
}

#[test]
fn shell_commands_and_interpolations() {
    check("shell");
}
