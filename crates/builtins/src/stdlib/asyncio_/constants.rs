//! `asyncio.constants`: the port of the pinned library's `asyncio/constants.py` (ADR 0217,
//! roadmap 3.19). Module constants are bound in Rust; `_SendfileMode` stays precompiled in
//! `constants/members.py`.

use vm::VmThread;
use vm::binding::{PyResult, Value};
use vm::import::{LibraryPort, PortModule};

use super::support::{self, bind_name, import, small};
use crate::stdlib::port::members;

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.constants",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &[
    "enum",
    "LOG_THRESHOLD_FOR_CONNLOST_WRITES",
    "ACCEPT_RETRY_DELAY",
    "DEBUG_STACK_DEPTH",
    "SSL_HANDSHAKE_TIMEOUT",
    "SSL_SHUTDOWN_TIMEOUT",
    "SENDFILE_FALLBACK_READBUFFER_SIZE",
    "FLOW_CONTROL_HIGH_WATER_SSL_READ",
    "FLOW_CONTROL_HIGH_WATER_SSL_WRITE",
    "THREAD_JOIN_TIMEOUT",
    "_SendfileMode",
];

/// Builds `asyncio.constants` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    support::reserve(vm, target, ORDER)?;
    let enum_module = import(vm, "enum")?;
    bind_name(vm, target, "enum", enum_module)?;
    bind_name(vm, target, "LOG_THRESHOLD_FOR_CONNLOST_WRITES", small(5))?;
    bind_name(vm, target, "ACCEPT_RETRY_DELAY", small(1))?;
    bind_name(vm, target, "DEBUG_STACK_DEPTH", small(10))?;
    bind_name(vm, target, "SSL_HANDSHAKE_TIMEOUT", Value::from_f64(60.0))?;
    bind_name(vm, target, "SSL_SHUTDOWN_TIMEOUT", Value::from_f64(30.0))?;
    bind_name(vm, target, "SENDFILE_FALLBACK_READBUFFER_SIZE", small(1024 * 256))?;
    bind_name(vm, target, "FLOW_CONTROL_HIGH_WATER_SSL_READ", small(256))?;
    bind_name(vm, target, "FLOW_CONTROL_HIGH_WATER_SSL_WRITE", small(512))?;
    bind_name(vm, target, "THREAD_JOIN_TIMEOUT", small(300))?;
    members::instantiate(vm, target, &members::ASYNCIO__CONSTANTS)
}
