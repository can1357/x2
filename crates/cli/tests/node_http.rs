//! `node:http`, `node:net`, `node:stream`, `node:dns` and `node:string_decoder` on the host
//! reactor (ADR 0190): each probe in `data/node_http/` runs under `x2` with the interpreter
//! alone, the baseline tier and the tracing JIT, and must print exactly what Node 26 printed
//! for it (the `.out` file next to it, recorded with `node <probe>.js` on macOS). The probes
//! listen on loopback ports chosen by the kernel and print no addresses or ports.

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
    check_env(probe, &[]);
}

fn check_env(probe: &str, env: &[(&str, &str)]) {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/node_http");
    let expected = std::fs::read_to_string(data.join(format!("{probe}.out"))).expect("read the recorded output");
    let script = data.join(format!("{probe}.js"));
    for flags in TIERS {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&script)
            .current_dir(&data)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .envs(env.iter().copied())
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
fn server_and_client_round_trips() {
    check("http_roundtrip");
}

#[test]
fn https_roundtrip_and_certificate_verification() {
    check("https_roundtrip");
}

// Unlike the Node compatibility probes, this one asserts Bun/fetch semantics (notably
// fetch's custom TLS trust roots). All traffic, including redirects, stays on loopback.
#[test]
fn fetch_streams_redirects_aborts_and_verifies_tls() {
    check("fetch_transport");
}

#[test]
fn agents_keep_connections_alive() {
    check("http_keepalive");
}

#[test]
fn chunked_and_large_bodies_with_backpressure() {
    check("http_chunked");
}

#[test]
fn http_error_paths() {
    check("http_errors");
}

#[test]
fn upgrade_and_connect_heads_carry_trailing_bytes() {
    check("upgrade_head");
}

#[test]
fn tls_verifies_peers_and_wraps_existing_sockets() {
    check("tls_roundtrip");
}

#[test]
fn dns_lookup_callbacks_cache_and_context() {
    check_env("dns_lookup", &[("UV_THREADPOOL_SIZE", "1")]);
}

#[test]
fn net_sockets_servers_and_unix_paths() {
    check("net_sockets");
}

#[test]
fn stream_order_backpressure_and_pipelines() {
    check("streams_backpressure");
}
