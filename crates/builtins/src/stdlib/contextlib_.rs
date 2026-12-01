//! `contextlib`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.21; ADR 0217).
//!
//! The source's imports (the lazy `inspect` one stays lazy) and every class and function are
//! the members file `contextlib_/members.py` (`contextmanager`'s helper stays a Python
//! function programs introspect); `__all__` and `_sentinel` run in Rust.

use objects::{PyResult, list, string};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use super::port::{bind, members, reserve, str_list};

/// The `contextlib` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "contextlib",
    doc: Some("Utilities for with-statement contexts.  See PEP 343."),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 33] = [
    "abc",
    "os",
    "sys",
    "_collections_abc",
    "deque",
    "wraps",
    "_isasyncgenfunction",
    "_iscoroutinefunction",
    "_isgeneratorfunction",
    "GenericAlias",
    "__all__",
    "AbstractContextManager",
    "AbstractAsyncContextManager",
    "ContextDecorator",
    "AsyncContextDecorator",
    "_GeneratorContextManagerBase",
    "_GeneratorContextManager",
    "_AsyncGeneratorContextManager",
    "contextmanager",
    "asynccontextmanager",
    "closing",
    "aclosing",
    "_RedirectStream",
    "redirect_stdout",
    "redirect_stderr",
    "suppress",
    "_lookup_special",
    "_sentinel",
    "_BaseExitStack",
    "ExitStack",
    "AsyncExitStack",
    "nullcontext",
    "chdir",
];

/// `__all__`.
const ALL: [&str; 14] = [
    "asynccontextmanager",
    "contextmanager",
    "closing",
    "nullcontext",
    "AbstractContextManager",
    "AbstractAsyncContextManager",
    "AsyncExitStack",
    "ContextDecorator",
    "ExitStack",
    "redirect_stdout",
    "redirect_stderr",
    "suppress",
    "aclosing",
    "chdir",
];

/// Builds `contextlib` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // _sentinel = ['SENTINEL']
    let sentinel = string::from_str(&mut vm.rt, "SENTINEL")?;
    let sentinel = list::from_slice(&mut vm.rt, &[sentinel])?;
    bind(vm, namespace, "_sentinel", sentinel)?;
    members::instantiate(vm, target, &members::CONTEXTLIB_)
}
