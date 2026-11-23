//! The web streams, `Blob`/`File`, `Headers`, `FormData`, `Request` and `Response` globals against Bun:
//! each script in `data/web_streams/` runs on the interpreter, the tracing JIT and the baseline
//! tier, and must print exactly what Bun 1.4.4 printed for it (the `.out` file beside it,
//! recorded with `bun <script>`).

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

/// The interpreter, the tracing JIT and the baseline tier.
const JS_TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--jit-hotloop=4"],
    &["--jit=off", "--baseline=always"],
];

fn data_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/web_streams")
}

fn check(script: &str) {
    let path = data_dir().join(format!("{script}.js"));
    let expected = std::fs::read_to_string(path.with_extension("out")).expect("read the recorded Bun output");
    for flags in JS_TIERS {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&path)
            .current_dir(data_dir())
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{script} {flags:?} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}", output.status);
        assert_eq!(stdout, expected, "{script} {flags:?}: output differs from Bun's\nstderr:\n{stderr}");
    }
}

#[test]
fn readable_streams_queue_pull_and_consume_like_bun() {
    check("streams_basic");
}

#[test]
fn byte_streams_and_byob_readers_like_bun() {
    check("byte_streams");
}

#[test]
fn writable_and_transform_streams_like_bun() {
    check("writable_transform");
}

#[test]
fn tee_pipe_from_and_async_iteration_like_bun() {
    check("tee_pipe_from_iteration");
}

#[test]
fn direct_sources_text_coding_and_compression_like_bun() {
    check("direct_encoding_compression");
}

#[test]
fn blob_and_file_like_bun() {
    check("blob_file");
}

#[test]
fn disk_backed_blobs_and_file_sinks_like_bun() {
    check("bun_files");
}

#[test]
fn headers_and_form_data_like_bun() {
    check("headers_formdata");
}

#[test]
fn response_like_bun() {
    check("response");
}

#[test]
fn request_like_bun() {
    check("request");
}
