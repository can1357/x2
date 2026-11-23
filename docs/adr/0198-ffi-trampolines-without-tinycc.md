# 0198 — FFI trampolines without TinyCC

## Context

`bun:ffi` binds functions from existing native libraries and lets those functions call JavaScript.
Neither operation needs to compile user C. This replaces the C wrapper generation in ADR 0184.

## Decision

- Boxed calls convert values in Rust. One assembly routine per architecture loads the arguments
  and calls the symbol. The layout handles SysV x86-64, AAPCS64, and Apple's packed arm64 stack
  arguments. The JIT still calls ABI-direct symbols without a trampoline.
- Callbacks and register-sized boxed JIT entries use small executable stubs that bind a context
  pointer and enter a shared register-saving trampoline. Stub addresses remain valid for the life
  of the process, including when C retains a callback pointer past `close()`.
- The runtime ships no C compiler. `cc()` reports `ERR_FFI_CC_DISABLED` after Bun's JS-side
  option checks. `viewSource` shows symbol declarations rather than claiming to show generated C.

## Evidence

`crates/cli/tests/bun_ffi.rs` exercises mixed register and stack arguments, callbacks, exceptions,
and closing libraries in the interpreter, baseline tier, and tracing JIT.
