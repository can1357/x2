//! Script-facing JIT introspection for Python (`_jit`) and JavaScript (`internal:jit`).
//!
//! Both namespaces use the same native bodies. Report bodies copy out what they need
//! from borrowed engine state before allocating any guest objects.

mod baseline;
mod control;
pub(crate) mod events;
pub(crate) mod inline_ir;
mod options;
mod read;
mod trace;

use abi::{Value, rooted};
use objects::{Gc, MethodDef, PyResult, Rt, descr, dict, intern, string};
use vm::binding::Fault;
use vm::code::Code;
use vm::function::Function;
use vm::{VmThread, import, js_runtime, module};

use crate::engine::Engine;

/// The interpreter's engine, if installed.
fn installed_engine<'a>(rt: &Rt) -> Option<&'a Engine> {
    // SAFETY: introspection bodies run with the linked runtime of the executing VM thread.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    let ptr = vm.jit_engine_ptr()?;
    // SAFETY: the interpreter owns the engine while the current native is running.
    // Callers use the reference only within that native; the guest cannot replace it.
    unsafe { ptr.as_ref() }.as_any().downcast_ref::<Engine>()
}

/// The calling thread's engine, provided its state can be borrowed.
pub(crate) fn engine<'a>(rt: &mut Rt) -> Result<&'a Engine, Fault> {
    let engine = installed_engine(rt).ok_or_else(|| Fault::runtime("no JIT engine"))?;
    drop(engine.state.try_borrow().map_err(|_| busy())?);
    Ok(engine)
}

/// The fault raised when an introspection operation cannot borrow engine state.
pub(crate) fn busy() -> Fault {
    Fault::runtime("engine busy")
}

/// The code object named by a code object, function or bound method.
pub(crate) fn code_arg(rt: &mut Rt, value: Value) -> Result<Gc<Code>, Fault> {
    Gc::<Code>::downcast(value)
        .or_else(|| function_arg(value).map(|function| function.code()))
        .ok_or_else(|| {
            Fault::type_error(format!(
                "expected a code object or function, not {}",
                rt.type_name(value)
            ))
        })
}

/// The function object named by a function or bound method.
pub(crate) fn function_arg(value: Value) -> Option<Gc<Function>> {
    let value = Gc::<descr::BoundMethod>::downcast(value).map_or(value, |method| method.function());
    Gc::<Function>::downcast(value)
}

/// Returns a trailing argument, treating absent, `None` and `undefined` as the default.
pub(crate) fn optional(args: &[Value], index: usize) -> Option<Value> {
    args.get(index).copied().filter(|value| !value.is_none() && !value.is_undefined())
}

const PY: &[&[MethodDef]] = &[
    baseline::PY, control::PY, events::PY, inline_ir::PY, options::PY, read::PY, trace::PY,
];
const JS: &[&[MethodDef]] = &[
    baseline::JS, control::JS, events::JS, inline_ir::JS, options::JS, read::JS, trace::JS,
];

fn python_module(vm: &mut VmThread) -> PyResult<Value> {
    rooted(vm, 1, |vm, roots| {
        let name = intern::intern_static(&mut vm.rt, "_jit")?;
        let module = module::new(&mut vm.rt, name)?;
        let value = module.value(&vm.rt);
        roots.set(0, value);
        let namespace = module::namespace(module);
        let doc_key = intern::intern_static(&mut vm.rt, "__doc__")?;
        let doc = string::from_str(&mut vm.rt, "Inspect and control x2's JIT and baseline tiers.")?;
        dict::setitem(&mut vm.rt, namespace, doc_key, doc)?;
        for def in PY.iter().flat_map(|table| table.iter()) {
            let key = intern::intern_static(&mut vm.rt, def.name)?;
            let function = descr::new_native_function(&mut vm.rt, def, value)?;
            dict::setitem(&mut vm.rt, namespace, key, function)?;
        }
        let key = intern::intern_static(&mut vm.rt, "Trace")?;
        let class = trace::Trace::PY.install(vm)?;
        dict::setitem(&mut vm.rt, namespace, key, class)?;
        Ok(value)
    })
}

fn javascript_module(vm: &mut VmThread) -> PyResult<Value> {
    rooted(vm, 1, |vm, roots| {
        let value = dict::new(&mut vm.rt)?;
        roots.set(0, value);
        let namespace = Gc::<dict::Dict>::exact(value).expect("a fresh dict");
        for &table in JS {
            js_runtime::add_natives(&mut vm.rt, namespace, table)?;
        }
        let key = intern::intern_static(&mut vm.rt, "Trace")?;
        let class = trace::Trace::JS.install(vm)?;
        dict::setitem(&mut vm.rt, namespace, key, class)?;
        Ok(value)
    })
}

/// Registers both namespaces independently of whether the interpreter uses a JIT tier.
pub(crate) fn register(vm: &mut VmThread) {
    import::register_native(vm, "_jit", python_module);
    js_runtime::register_internal(vm, "internal:jit", javascript_module);
}
