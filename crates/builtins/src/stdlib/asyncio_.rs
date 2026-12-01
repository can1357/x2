//! The `asyncio` package's ports (ADR 0217, docs/roadmap/stdlib-in-rust.md item 3.19): one
//! [`vm::import::LibraryPort`] per ported submodule, each building its module from Rust and
//! its `members.py` in upstream order. `_asyncio` (`stdlib/asyncio.rs`) stays the native
//! futures and tasks.

pub(crate) mod base_events;
pub(crate) mod events;
pub(crate) mod runners;
pub(crate) mod selector_events;
pub(crate) mod unix_events;
mod support;
