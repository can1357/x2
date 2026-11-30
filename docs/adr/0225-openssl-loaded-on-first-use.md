# 0225 — The shared libcrypto loaded on first use

## Context

`internal:openssl` (Web Crypto's AES and RSA, node:crypto's streaming ciphers) called libcrypto
through functions declared `extern "C"` and linked into `x2`: the dead-stripped static archive
on macOS (Homebrew's `libcrypto.a`), the shared `libcrypto.so.3` elsewhere. The C `_ssl`
module links OpenSSL too (ADR 0082): statically on macOS, the shared libraries elsewhere.

On Linux every start of `x2` mapped, relocated and initialized `libcrypto.so.3`, whether or not
the program used crypto: on the x86-64 Linux build box, 0.77 M instructions and 0.8 ms of
`--version`, `empty.py` and `empty.js` alike.

On macOS the static subset adds about 21,000 pointer fixups to the executable (of 77,000), but
dyld applies chained fixups to a page when the program first touches it: a build without it
starts in the same number of instructions (`empty.py` 50.13 M either way). Loading OpenSSL
from a separate image on first use instead costs that first use about 2.5–2.9 M more
instructions (dyld finding, mapping and validating one more image).

## Decision

1. **The shared libcrypto is loaded on first use.** Where the build finds no static archive
   (Linux, and macOS without Homebrew's archives), `crates/vm/build.rs` (`link_openssl`) does
   not link libcrypto and sets `cfg(x2_openssl_dlopen)`, with `X2_OPENSSL_IMAGE`: the path of
   the library a probe program linked with `-lcrypto` loaded (`build_cext::libcrypto_path`).
   `internal:openssl` declares its entry points once, in an `entry_points!` block
   (`js_runtime/openssl.rs`). With the cfg, that block is a table of function pointers resolved
   with `dlsym`, plus a function of each C name and signature that calls through it, so call
   sites are unchanged. Every native of the module calls `ffi::ensure` first, and the first one
   loads the library (`crate::openssl_image`) and resolves the table, once per process. A
   binary copied to a machine without that path loads the library by file name through the
   loader's search path, which also serves standalone executables.
2. **One copy.** `dlopen` of the library `_ssl` links returns the same image, so a process that
   imports `_ssl` and uses Web Crypto holds one libcrypto, as before.
3. **macOS with the static archives** keeps linking libcrypto into `x2` (no load at first use,
   no start-up cost), and `_ssl` keeps its own static copy (ADR 0082): two copies of OpenSSL
   in a process that uses both, each with its own state, as before.
4. **Failures.** A missing library, or one without an entry point, raises
   `RuntimeError("OpenSSL is not available: <loader message>")` at the first operation and at
   every later one. Start-up never touches it. A build without OpenSSL keeps raising
   `RuntimeError("OpenSSL is not available: x2 was built without OpenSSL")`.

## Consequences

- Linux start-up no longer loads libcrypto. The first crypto operation of a process loads it,
  and an `import _ssl` loads it with `_ssl`.
- A new libcrypto function in `internal:openssl` goes into its `entry_points!` block.
