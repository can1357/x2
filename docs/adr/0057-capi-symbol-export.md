# 0057 — Exporting the C API from the `x2` executable

## Context

Extensions are bundles (`-undefined dynamic_lookup`) or shared objects without `-lpython`;
they resolve `Py*` symbols in the executable that `dlopen`s them. The runtime is linked with
fat LTO, `codegen-units = 1` and dead stripping: `#[no_mangle]` items of an rlib that no Rust
code calls are internalized or removed, and executables export nothing by default.

## Decision

- Every C API symbol is a `#[unsafe(no_mangle)] pub` item of `crates/capi`.
  `capi/tools/exports.py` (run by `cargo x capi-sync`) scans the crate and generates
  `capi/exports.txt`, the linker lists `capi/exports.darwin` / `capi/exports.dynlist`, and
  `crates/capi/src/exports.rs`, whose `#[used] static KEEP` holds every symbol's address; `x2`
  references `KEEP`, so the crate is linked and nothing is dropped.
- `-Zexport-executable-symbols` (`.cargo/config.toml` and the gate's `RUSTFLAGS`) keeps the
  items external through LTO; `crates/cli/build.rs` passes `-Wl,-exported_symbols_list`
  (macOS) or `-Wl,--dynamic-list` (Linux) so the dynamic symbol table is exactly the C API.
- `cargo x capi-test` first runs `exports.py --verify target/release/x2` (every listed symbol
  is a defined export).
- `capi/tests/export_spike/` reproduces the setup in a standalone workspace (10 symbols: plain,
  variadic, data) with variants; if the `-Z` route fails on a platform, the fallback is the
  runtime as a cdylib `libx2` that a thin `x2` launcher links (cdylibs export `#[no_mangle]`
  items by design).

## Consequences

Nightly-only flag (the toolchain is pinned nightly). Adding a C API function requires
regenerating the lists; a stale list fails `cargo x capi-sync --check`.

## Evidence

The pinned rustc carries the `export_executable_symbols` debugging option; the spike
(`sh capi/tests/export_spike/run.sh`) prints, per variant, how many of the 10 symbols the
binary exports and whether a dlopened extension calling all of them runs.
