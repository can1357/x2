//! Tracing JIT for x2 (`docs/contracts/jit-ir.md`).
//!
//! Hot loops are recorded into an SSA IR ([`ir`]), optimised, and assembled into machine code
//! for arm64 and x86-64 ([`isa`], [`target`]) held in executable memory ([`mcode`]); the
//! runtime ([`engine`], [`entry`], [`exit`], [`trace`]) enters traces and restores snapshots.
//! The trace recorder ([`record`]) turns interpreted instructions into IR; the assembler
//! ([`asm`]) allocates registers and drives the instruction-set backends.

// `likely`/`unlikely` mark rare conditions that have no block of their own for `cold_path`.
#![feature(likely_unlikely)]

pub mod asm;
pub mod baseline;
pub(crate) mod bigfuse;
pub mod compile;
pub mod crash;
pub mod deps;
pub mod engine;
pub mod entry;
pub mod exit;
pub(crate) mod fused_exit;
pub mod helpers;
pub(crate) mod introspect;
pub mod ir;
pub mod listing;
pub mod mcode;
pub mod opt;
pub mod perf;
pub mod record;
pub mod target;
pub mod trace;

pub use engine::{Engine, install, install_without_backend};
