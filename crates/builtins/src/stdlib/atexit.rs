//! Interpreter-local exit callbacks, run in reverse registration order.

use abi::Value;
use objects::list::{self, List};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, attribute, call, compare, int, intern, repr,
};
use vm::{StateKey, VmThread};

/// Interpreter-local, GC-traced list of registered callbacks.
pub static CALLBACKS: StateKey = StateKey::new("atexit.callbacks");

/// Creates the native `atexit` module and registers its interpreter shutdown hook.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.state(&CALLBACKS).is_unbound() {
        let callbacks = list::from_slice(&mut vm.rt, &[])?;
        vm.set_state(&CALLBACKS, callbacks);
        vm.at_exit(run_exitfuncs);
    }
    let module = crate::module::new(vm, "atexit")?;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    let doc = objects::string::from_str(
        &mut vm.rt,
        "allow programmer to define multiple exit functions to be executed\nupon normal program termination.\n\nTwo public functions, register and unregister, are defined.\n",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

fn callbacks(vm: &VmThread) -> Option<Gc<List>> {
    let value = vm.state(&CALLBACKS);
    if value.is_unbound() {
        None
    } else {
        Some(Gc::<List>::downcast(value).expect("atexit callback list"))
    }
}

fn list_method(rt: &mut Rt, list: Gc<List>, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    let value = list.value(rt);
    let method = attribute::getattr(rt, value, name)?;
    call::call(rt, method, args, Value::NONE)
}

fn register(rt: &mut Rt, _module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = Gc::<Tuple>::downcast(kwnames).map_or(0, tuple::len);
    if args.len() == keywords {
        return Err(rt.raise(
            Exc::TypeError,
            "register() takes at least 1 argument (0 given)",
        ));
    }
    let function = args[0];
    if rt.type_of(function).slot(Slot::Call).is_none() {
        return Err(rt.raise(Exc::TypeError, "the first argument must be callable"));
    }
    // Keep vectorcall's positional and keyword values together; its immutable names
    // tuple is enough to replay the call without rebuilding a keyword dictionary.
    let arguments = tuple::from_slice(rt, &args[1..])?;
    let record = tuple::from_slice(rt, &[function, arguments, kwnames])?;
    // SAFETY: native builtin functions receive the Rt prefix of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let callbacks = callbacks(vm).expect("atexit initialized");
    list_method(
        &mut vm.rt,
        callbacks,
        "insert",
        &[Value::int(0).expect("zero"), record],
    )?;
    Ok(function)
}

fn unregister(rt: &mut Rt, _module: Value, function: Value) -> PyResult<Value> {
    // SAFETY: native builtin functions receive the Rt prefix of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let callbacks = callbacks(vm).expect("atexit initialized");
    let mut index = list::len(callbacks);
    while index != 0 {
        index -= 1;
        let record = list::item_at(callbacks, index).expect("index is refreshed after callbacks");
        let tuple = Gc::<Tuple>::downcast(record).expect("callback record");
        // CPython compares the supplied object on the left, oldest callbacks first.
        let equal = compare::eq(&mut vm.rt, function, tuple::item(tuple, 0))?;
        if equal {
            // Equality can recursively unregister, register, or clear callbacks. Locate
            // this exact record again, without removing any newly equal record.
            let mut current = list::len(callbacks).min(index + 1);
            while current != 0 {
                current -= 1;
                if list::item_at(callbacks, current) == Some(record) {
                    let key = int::from_i64(&mut vm.rt, current as i64)?;
                    list::delitem(&mut vm.rt, callbacks, key)?;
                    index = current;
                    break;
                }
            }
        }
        index = index.min(list::len(callbacks));
    }
    Ok(Value::NONE)
}

fn clear(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: native builtin functions receive the Rt prefix of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let callbacks = callbacks(vm).expect("atexit initialized");
    list_method(&mut vm.rt, callbacks, "clear", &[])?;
    Ok(Value::NONE)
}

fn ncallbacks(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: native builtin functions receive the Rt prefix of a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let callbacks = callbacks(vm).expect("atexit initialized");
    int::from_i64(&mut vm.rt, list::len(callbacks) as i64)
}

fn run(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: native builtin functions receive the Rt prefix of a VmThread.
    run_exitfuncs(unsafe { VmThread::from_rt(rt) });
    Ok(Value::NONE)
}

/// Runs a snapshot of the callbacks, reports failures through `sys.unraisablehook`,
/// then clears even callbacks registered during execution. Safe before the first import.
pub fn run_exitfuncs(vm: &mut VmThread) {
    let Some(callbacks) = callbacks(vm) else {
        return;
    };
    let tuple_type = vm.rt.ty(objects::BuiltinType::Tuple).value(&vm.rt);
    let callback_list = callbacks.value(&vm.rt);
    let snapshot =
        if let Ok(snapshot) = call::call(&mut vm.rt, tuple_type, &[callback_list], Value::NONE) {
            Gc::<Tuple>::downcast(snapshot).expect("callback snapshot")
        } else {
            vm::traceback::write_unraisable_message(
                vm,
                Value::NONE,
                "Exception ignored while copying atexit callbacks",
            );
            return;
        };
    for index in 0..tuple::len(snapshot) {
        let record = Gc::<Tuple>::downcast(tuple::item(snapshot, index)).expect("callback record");
        let function = tuple::item(record, 0);
        let arguments = Gc::<Tuple>::downcast(tuple::item(record, 1)).expect("callback arguments");
        let kwnames = tuple::item(record, 2);
        if call::call(&mut vm.rt, function, tuple::as_slice(&arguments), kwnames).is_err() {
            let exception = vm.rt.take_exception();
            let description = if let Ok(description) = repr::repr(&mut vm.rt, function) {
                Some(
                    Gc::<Str>::downcast(description)
                        .expect("repr result")
                        .to_string(),
                )
            } else {
                vm.rt.clear_exception();
                None
            };
            let _raised = vm.rt.raise_value(exception);
            if let Some(description) = description {
                vm::traceback::write_unraisable_message(
                    vm,
                    Value::NONE,
                    &format!("Exception ignored in atexit callback {description}"),
                );
            } else {
                vm::traceback::write_unraisable(vm, Value::NONE);
            }
        }
    }
    if list_method(&mut vm.rt, callbacks, "clear", &[]).is_err() {
        vm::traceback::write_unraisable_message(
            vm,
            Value::NONE,
            "Exception ignored while clearing atexit callbacks",
        );
    }
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("register", NativeFn::Keywords(register)),
    MethodDef::method("unregister", NativeFn::OneArg(unregister)),
    MethodDef::method("_clear", NativeFn::NoArgs(clear)),
    MethodDef::method("_ncallbacks", NativeFn::NoArgs(ncallbacks)),
    MethodDef::method("_run_exitfuncs", NativeFn::NoArgs(run)),
];
