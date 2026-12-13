//! JavaScript's console and `process.stdout`/`process.stderr` write to their descriptors
//! before the call returns, as Node's do (`tests/data/js_stdio_direct.mjs`), on a pipe too,
//! and keep their order against Python's buffered `print`.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/js_stdio_direct.mjs");

#[test]
fn writes_interleave_with_python_print_in_call_order() {
    let output = Command::new(env!("CARGO_BIN_EXE_x2")).args([SCRIPT, "order"]).output().expect("run x2");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "py 1\njs 2\npy 3\njs 4\npy 5\njs 6\npy 7\njs 8\njs 9\nlone \u{fffd} surrogate\n"
    );
}

#[test]
fn each_write_reaches_the_pipe_before_the_program_blocks() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_x2"))
        .arg(SCRIPT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run x2");
    let (sender, lines) = mpsc::channel();
    forward("stdout", child.stdout.take().expect("piped stdout"), sender.clone());
    forward("stderr", child.stderr.take().expect("piped stderr"), sender);
    // The program now waits for stdin's end: the four lines must already be readable.
    let mut seen: Vec<String> = (0..4)
        .map(|_| lines.recv_timeout(Duration::from_secs(20)).expect("a line written before stdin closed"))
        .collect();
    seen.sort();
    assert_eq!(seen, ["stderr: err 1", "stderr: err 2", "stdout: out 1", "stdout: out 2"]);
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(b"").expect("write stdin");
    drop(stdin);
    assert!(child.wait().expect("wait for x2").success());
    assert_eq!(lines.recv_timeout(Duration::from_secs(20)).as_deref(), Ok("stdout: done"));
}

/// Sends each line of `pipe`, prefixed with `name`, as it arrives.
fn forward(name: &'static str, pipe: impl Read + Send + 'static, sender: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines() {
            let Ok(line) = line else { break };
            if sender.send(format!("{name}: {line}")).is_err() {
                break;
            }
        }
    });
}
