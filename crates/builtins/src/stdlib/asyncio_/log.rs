//! `asyncio.log`: the port of the pinned library's `asyncio/log.py` (ADR 0217, roadmap 3.19).

use vm::VmThread;
use vm::binding::PyResult;
use vm::import::{LibraryPort, PortModule};

use super::support::{bind_name, call, import, lookup, read};

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.log",
    doc: Some("Logging configuration."),
    imports: &[],
    natives: &[],
    exec,
};

/// Builds `asyncio.log` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let logging = import(vm, "logging")?;
    bind_name(vm, target, "logging", logging)?;
    let package = lookup(vm, target, "__package__")?;
    let get_logger = read(&mut vm.rt, logging, "getLogger")?;
    let logger = call(&mut vm.rt, get_logger, &[package])?;
    bind_name(vm, target, "logger", logger)
}
