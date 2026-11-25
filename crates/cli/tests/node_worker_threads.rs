//! `node:worker_threads` (ADR 0194): each probe in `data/node_worker_threads/` runs under `x2`
//! with the interpreter alone, the baseline tier and the tracing JIT, and must print exactly
//! what Node 26 printed for it (the `.out` file next to it, recorded with `node <probe>.js`):
//! messages and transfers between a parent and its workers, `SharedArrayBuffer` memory shared
//! with them under `Atomics` (including `wait`/`notify` across threads), and errors, exit codes
//! and `terminate()` inside workers. `web_worker.js` exercises Bun's web `Worker` global, so
//! its expectation (`web_worker.bun.out`) was recorded with `bun web_worker.js`.

#![cfg(any(target_os = "macos", target_os = "linux"))]

mod support;

use std::path::Path;
use std::process::Command;

const TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=off", "--baseline=always"],
    &["--jit=on", "--jit-hotloop=4"],
];

/// Runs `<probe>.js` in every tier and compares its stdout with `<probe>.out`.
fn check(probe: &str) {
    check_against(probe, &format!("{probe}.out"));
}

/// Runs `<probe>.js` in every tier and compares its stdout with the recorded `expected` file.
fn check_against(probe: &str, expected: &str) {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/node_worker_threads");
    let expected = std::fs::read_to_string(data.join(expected)).expect("read the recorded output");
    for flags in TIERS {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(data.join(format!("{probe}.js")))
            .current_dir(&data)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout == expected,
            "x2 {flags:?} {probe}.js ({:?})\n--- expected (node)\n{expected}\n--- got\n{stdout}\n--- stderr\n{stderr}",
            output.status
        );
    }
}

#[test]
fn messages_transfers_and_worker_globals() {
    check("messages");
}

#[test]
fn message_ports_move_with_their_queues_and_can_be_polled_synchronously() {
    check("ports");
}

#[test]
fn shared_array_buffers_and_atomics_across_workers() {
    check("shared_atomics");
}

#[test]
fn errors_exit_codes_and_terminate_in_workers() {
    check("errors_exit");
}

#[test]
fn web_worker_global_and_worker_scope_events() {
    check_against("web_worker", "web_worker.bun.out");
}

/// x2-only: every worker imports Python's native time module in its own VM.
#[test]
fn python_time_initializes_concurrently_in_workers() {
    check_threaded_timezone("timezone_import.js");
}

#[test]
fn python_threads_can_refresh_and_format_timezones() {
    check_threaded_timezone("timezone_threads.py");
}

fn check_threaded_timezone(probe: &str) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let data = repo.join("crates/cli/tests/data/node_worker_threads");
    let output = Command::new(repo.join("tools/timeout.py"))
        .arg("30")
        .arg(support::x2())
        .arg(data.join(probe))
        .env("TZ", "America/New_York")
        .output()
        .expect("run threaded timezone probe");
    assert!(
        output.status.success() && output.stdout == b"ok\n",
        "{probe} ({:?})\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
