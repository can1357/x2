//! `asyncio.exceptions`: the port of the pinned library's `asyncio/exceptions.py` (ADR 0217,
//! roadmap 3.19). `__all__` and `TimeoutError` are bound in Rust; the exception classes stay
//! precompiled in `exceptions/members.py`.

use objects::Exc;
use vm::VmThread;
use vm::binding::PyResult;
use vm::import::{LibraryPort, PortModule};

use super::support::{self, bind_name, str_tuple};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.exceptions",
    doc: Some("asyncio exceptions."),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "__all__",
    "CancelledError",
    "TimeoutError",
    "InvalidStateError",
    "SendfileNotAvailableError",
    "IncompleteReadError",
    "LimitOverrunError",
    "BrokenBarrierError",
];

/// Builds `asyncio.exceptions` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let all = str_tuple(
        &mut vm.rt,
        &[
            "BrokenBarrierError",
            "CancelledError",
            "InvalidStateError",
            "TimeoutError",
            "IncompleteReadError",
            "LimitOverrunError",
            "SendfileNotAvailableError",
        ],
    )?;
    bind_name(vm, target, "__all__", all)?;
    let timeout_error = vm.rt.ty(Exc::TimeoutError.builtin()).value(&vm.rt);
    bind_name(vm, target, "TimeoutError", timeout_error)?;
    members::instantiate(vm, target, &members::ASYNCIO__EXCEPTIONS)
}
