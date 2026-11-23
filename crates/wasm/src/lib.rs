//! `WebAssembly` for x2: a binary decoder, a single-pass spec validator, an ahead-of-time
//! compiler to arm64 and x86-64 machine code (built on the `jit` crate's encoders and
//! executable memory), a runtime with explicit-bounds-check traps, and minimal WASI preview1.
//!
//! [`types`] holds the frozen module representation shared by every stage: the decoder
//! produces a [`types::Module`], the validator a [`types::ValidatedModule`], and the backends a
//! [`types::CompiledArtifact`]. Behind the `test-builder` feature (always on for this crate's
//! own unit tests), `test_builder` encodes arbitrary modules into binaries so tests need no
//! external toolchain.
//!
//! Embedding: [`Engine::compile`] a binary into a [`CompiledModule`], instantiate it with
//! [`Instance::new`] against [`Imports`] (host functions, WASI, or other instances' exports),
//! then [`Instance::call`] its exports.

pub mod compile;
pub mod decode;
pub mod runtime;
pub mod trap;
pub mod types;
pub mod validate;
pub mod wasi;

#[cfg(any(test, feature = "test-builder"))]
pub mod test_builder;

pub use runtime::{
    CompiledModule, Engine, ExportedFunc, ExternVal, Global, HostCallback, HostCaller, HostTrap,
    Imports, Instance, LinearMemory, Table, WasmFunc, WasmVal,
};
pub use types::{ArchFeatures, FuncType, TargetArch, Trap, TrapCode, ValType, WasmError};
pub use wasi::WasiCtx;
