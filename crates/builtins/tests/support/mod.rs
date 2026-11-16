//! Shared builtins test helpers.

#[path = "../../../vm/tests/support/mod.rs"]
mod vm_support;

pub use vm_support::*;

/// Compiles a test source, reporting the pending exception on failure.
pub fn compile(vm: &mut vm::VmThread, source: &str, filename: &str) -> compiler::CodeUnit {
    vm::source::compile(
        vm,
        source.as_bytes(),
        filename,
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{filename}: {}", describe_pending(vm)))
}
