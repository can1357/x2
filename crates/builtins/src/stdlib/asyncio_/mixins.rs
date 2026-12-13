//! `asyncio.mixins`: the port of the pinned library's `asyncio/mixins.py` (ADR 0217, roadmap
//! 3.19). `_LoopBoundMixin` is a `#[native(py, open)]` class.

use objects::Exc;
use vm::binding::{Gc, PyResult, Rt, This, Value, native};
use vm::import::{LibraryPort, PortModule};
use vm::VmThread;

use super::support::{bind_name, call_method, get, globals, import, import_sibling, names, read, set, with_block};

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "asyncio.mixins",
    doc: Some("Event loop mixins."),
    imports: &[],
    natives: &[],
    exec,
};

names! {
    LOOP = "_loop";
    GET_RUNNING_LOOP = "_get_running_loop";
}

globals! { "asyncio.mixins":
    EVENTS = "events";
    GLOBAL_LOCK = "_global_lock";
}

/// `asyncio.mixins._LoopBoundMixin`.
pub(crate) struct LoopBoundMixin;

#[native(py, open, module = "asyncio.mixins", name = "_LoopBoundMixin", firstlineno = 9, fields = ["_loop"])]
impl LoopBoundMixin {
    #[native(attr)]
    fn _loop(_rt: &mut Rt) -> PyResult<Value> {
        Ok(Value::NONE)
    }

    fn _get_loop(this: This, rt: &mut Rt) -> PyResult<Value> {
        Self::get_loop(rt, this.value())
    }
}

impl LoopBoundMixin {
    /// `_LoopBoundMixin._get_loop`: the running loop, which `this` is bound to on first use.
    pub(super) fn get_loop(rt: &mut Rt, this: Value) -> PyResult<Value> {
        let events = EVENTS.get_for(rt, this)?;
        let running = call_method(rt, events, &GET_RUNNING_LOOP, &[])?;
        let bound = get(rt, this, &LOOP)?;
        if bound.is_none() {
            let lock = GLOBAL_LOCK.get_for(rt, this)?;
            with_block(rt, lock, |rt| {
                let bound = get(rt, this, &LOOP)?;
                if bound.is_none() {
                    set(rt, this, &LOOP, running)?;
                }
                Ok(())
            })?;
        }
        let bound = get(rt, this, &LOOP)?;
        if running != bound {
            let shown = objects::repr::repr(rt, this)?;
            let shown = Gc::<objects::string::Str>::downcast(shown).expect("repr() returns a str");
            return Err(rt.raise(Exc::RuntimeError, format!("{} is bound to a different event loop", *shown)));
        }
        Ok(running)
    }
}

/// Builds `asyncio.mixins` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let threading = import(vm, "threading")?;
    bind_name(vm, target, "threading", threading)?;
    import_sibling(vm, target, "events", "asyncio.events")?;
    let lock = read(&mut vm.rt, threading, "Lock")?;
    let lock = super::support::call(&mut vm.rt, lock, &[])?;
    bind_name(vm, target, "_global_lock", lock)?;
    let class = LoopBoundMixin::PY.create(vm, target)?;
    bind_name(vm, target, "_LoopBoundMixin", class)
}
