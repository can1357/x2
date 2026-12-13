//! `asyncio.timeouts`: the port of the pinned library's `asyncio/timeouts.py` (ADR 0217, roadmap
//! 3.19). The module body runs in Rust; `_State`, `Timeout`, `timeout` and `timeout_at` are the
//! source's, precompiled in `timeouts/members.py`: their annotations are part of their
//! signatures (`inspect.signature(asyncio.timeout)`), which natives do not carry.

use vm::VmThread;
use vm::binding::PyResult;
use vm::import::{LibraryPort, PortModule};

use super::support::{self, bind_name, import, import_sibling, read, str_tuple};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort { name: "asyncio.timeouts", doc: None, imports: &[], natives: &[], exec };

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "enum",
    "TracebackType",
    "events",
    "exceptions",
    "tasks",
    "__all__",
    "_State",
    "Timeout",
    "timeout",
    "timeout_at",
];

/// Builds `asyncio.timeouts` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let enum_module = import(vm, "enum")?;
    bind_name(vm, target, "enum", enum_module)?;
    let types = import(vm, "types")?;
    let traceback_type = read(&mut vm.rt, types, "TracebackType")?;
    bind_name(vm, target, "TracebackType", traceback_type)?;
    import_sibling(vm, target, "events", "asyncio.events")?;
    import_sibling(vm, target, "exceptions", "asyncio.exceptions")?;
    import_sibling(vm, target, "tasks", "asyncio.tasks")?;
    let all = str_tuple(&mut vm.rt, &["Timeout", "timeout", "timeout_at"])?;
    bind_name(vm, target, "__all__", all)?;
    members::instantiate(vm, target, &members::ASYNCIO__TIMEOUTS)
}
