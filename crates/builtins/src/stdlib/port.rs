//! The port kit's builtins side (ADR 0217): native library modules, Rust that builds a module of
//! the pinned standard library in place of executing its source.
//!
//! A port is a [`vm::import::LibraryPort`] beside its Rust: the module's name, the upstream
//! docstring, its implementation imports and its `exec`, which fills the module in upstream
//! order through the [`vm::import::PortModule`] it receives: natives and values with
//! `crate::module::add` and friends, classes with `#[native(py, open)]`, and the members that
//! stay Python with [`members::instantiate`]. `stdlib::register` enters each port with
//! [`vm::import::register_port`]; the source loader runs it (docs/contracts/builtins.md,
//! "Native library modules").

pub mod members;
mod prepare;
