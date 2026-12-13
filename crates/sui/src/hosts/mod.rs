//! Built-in [`crate::UiHost`] implementations:
//! - [`memory::TestHost`] / [`memory::HtmlHost`]: in-memory retained DOM tree with HTML
//!   serialization, surgical patch counters, event dispatch, and simulated `<#vlist>` windows.
//! - [`script::ScriptHost`]: wraps any Python or JS/TS object as a [`crate::UiHost`].

pub mod memory;
pub mod script;
