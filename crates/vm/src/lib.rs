//! `vm`: the x2 interpreter (PLAN.md §2.5–§2.7, §2.10). The contract for handler and builtins
//! engineers is `docs/contracts/vm.md`.
//!
//! # Map
//!
//! - [`state`]: [`VmThread`], the per-thread state (`Rt` first, so `*mut Thread`, `*mut Rt`
//!   and `*mut VmThread` are linked explicitly), start-up ([`Interpreter::new`], objects-api §2.2),
//!   the GC root source, the handled-exception stack, the call hook, recursion accounting.
//! - `stack`: the reserved value-stack region, with a guard page on native hosts.
//! - Runtime objects, each a heap family registered through the `objects` layout API:
//!   [`code`] (materialised from a compiler `CodeUnit`: canonical words, execution copy, K
//!   block with the inline-cache arrays at negative slots, tables, hot counters),
//!   [`function`], [`cell`], [`module`], [`generator`] (generator, coroutine, async
//!   generator). Native functions (`builtin_function_or_method`, method descriptors) and
//!   bound methods (`method`) are `objects::descr`'s families. They meet Python functions in
//!   two places: `objects::call::call` hands every exact Python function (including the
//!   function inside a bound method, after prepending the receiver) to this crate's call
//!   hook, and the call handlers recognise exact functions themselves and push a `PY` frame
//!   without leaving the driver. `function.__get__` creates `method` objects.
//! - [`frame`]: header words, frame tops, the Python call/return protocol (F2, F4), `ENTRY`
//!   frames and nested drivers (F5), the recursion depth, the collector's stack extent (F1).
//! - [`call`]: the call paths from handlers and from Rust, the argument binder (F7),
//!   generator creation and the call hook.
//! - [`unwind`]: the unwinder: tracebacks, context chaining, exception tables, frame pops.
//! - [`traceback`]: `traceback` and `frame` objects and CPython's printing of exceptions.
//! - [`program`]: `x2 FILE.py`: compile, run `__main__`, report an uncaught exception.
//! - [`operand`]: operand decoding shared by the normal and `WIDE` forms of every body.
//! - [`slow`]: the slow-path convention: `slow!`, `slow_opt!`, `poll!`, `branch!` (D2–D5).
//! - `dispatch`: the threaded and step-reenter tables and the `match` driver, generated from
//!   `abi::for_each_op!` (D1, D6).
//! - `ops`: one handler body per opcode, and the rules every body follows (read its docs
//!   before writing a handler).
//!
//! # Control flow between Rust and bytecode
//!
//! Python→Python calls and returns never recurse natively: handlers move `st.base`,
//! `st.kbase` and `st.pc` and return `Ctl::Next`. Rust runs Python by pushing an `ENTRY`
//! frame above the innermost frame ([`frame::push_entry`]) and running a nested driver
//! ([`frame::run_nested`]), which `RETURN` leaves with `Ctl::Exit(value)` and the unwinder
//! with `Ctl::Exit(ERR)`. Generators resumed from Rust run the same way in a `GEN` frame
//! ([`generator::resume_native`]); `SEND` resumes them without native recursion
//! ([`generator::resume_from_send`]). Between two instructions the whole interpreter state
//! is `(pc, BASE)`, the frames and the heap (D7); `--step-reenter` proves it by leaving and
//! re-entering the driver after every instruction.
//!
//! # Embedding
//!
//! ```text
//! let mut interpreter = vm::Interpreter::new(VmConfig { driver: Driver::Match, ..VmConfig::default() })?;
//! let vm = interpreter.main_context_mut();
//! builtins::install(&mut vm)?;            // builtins dict, method tables, intrinsics
//! let status = vm::program::run_file(&mut vm, "main.py");
//! ```
// `likely`/`unlikely` mark rare conditions that have no block of their own for `cold_path`.
#![feature(likely_unlikely)]
#![feature(portable_simd)]
#![feature(explicit_tail_calls)]
#![cfg_attr(not(target_family = "wasm"), feature(rust_preserve_none_cc))]
#![expect(
    clippy::unnecessary_wraps,
    reason = "native functions and slow paths share fallible signatures, so many bodies wrap an infallible result"
)]
#![allow(
    incomplete_features,
    reason = "explicit_tail_calls may still be flagged incomplete on the pinned nightly"
)]

// Attribute expansions use the same absolute path inside and outside this crate.
extern crate self as vm;

pub mod binding;
pub mod call;
pub mod callables;
pub mod cell;
pub mod class;
pub mod code;
pub mod coro;
pub mod cpu_profile;
mod dispatch;
pub mod dunder;
pub mod emit;
pub mod environment;
pub mod exc;
pub mod exec;
pub mod frame;
pub mod function;
pub mod generator;
pub mod gil;
pub mod heap_profile;
pub mod hot;
pub mod import;
pub mod interpreters;
pub mod jit_api;
pub mod js_runtime;
pub mod module;
pub mod modules;
pub mod monitoring;
pub mod native;
pub mod operand;
#[cfg(x2_openssl_dlopen)]
pub(crate) mod openssl_image;
#[cfg(unix)]
pub mod os_state;
mod ops;
pub mod program;
pub mod quicken;
pub mod record;
pub mod registry;
pub mod remote;
mod scratch;
pub mod sha2;
pub mod slow;
pub mod source;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod standalone;
mod stack;
pub mod stack_sampler;
pub mod state;
pub mod template;
pub mod threads;
pub mod trace;
pub mod traceback;
pub mod tracemalloc;
pub mod unwind;

pub use registry::{StateKey, TypeKey};
pub use stack::STACK_BYTES;
pub use state::{
    AuditHook, CollectionHook, Driver, ExcEntry, ExitHook, Interpreter, Quicken, Record,
    SignalHook, SourcedWarningHook, StartError, TeardownHook, VmConfig, VmThread, WarningHook,
};
