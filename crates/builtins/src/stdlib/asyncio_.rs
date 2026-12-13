//! The `asyncio` package's ports (ADR 0217, docs/roadmap/stdlib-in-rust.md item 3.19): one
//! [`vm::import::LibraryPort`] per ported submodule, each building its module from Rust and
//! its `members.py` in upstream order. `_asyncio` (`stdlib/asyncio.rs`) stays the native
//! futures and tasks.

pub(crate) mod base_events;
pub(crate) mod base_futures;
pub(crate) mod constants;
pub(crate) mod coroutines;
pub(crate) mod events;
pub(crate) mod exceptions;
pub(crate) mod futures;
pub(crate) mod locks;
pub(crate) mod log;
pub(crate) mod mixins;
pub(crate) mod package;
pub(crate) mod queues;
pub(crate) mod runners;
pub(crate) mod selector_events;
pub(crate) mod taskgroups;
pub(crate) mod tasks;
pub(crate) mod timeouts;
pub(crate) mod unix_events;
mod support;
