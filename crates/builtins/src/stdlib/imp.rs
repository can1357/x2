//! Low-level importlib support backed by the interpreter's native-module table.
//!
//! Browser builds load source and builtin modules, without a C extension loader.

use abi::Value;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, bytes, call, hashing, int, intern, list, number,
    repr,
};
use vm::gil::Wait;
use vm::{StateKey, VmThread};

/// Interpreter-local recursion depth of the import lock.
pub static LOCK_DEPTH: StateKey = StateKey::new("_imp.lock_depth");
/// The serial of the thread holding the import lock (0 when free).
pub static LOCK_OWNER: StateKey = StateKey::new("_imp.lock_owner");
/// Interpreter-local override of frozen-module configuration.
pub static FROZEN_OVERRIDE: StateKey = StateKey::new("_imp.frozen_override");

/// Creates `_imp`; native module initialization remains owned by `vm::import`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.state(&LOCK_DEPTH).is_unbound() {
        vm.set_state(&LOCK_DEPTH, Value::int(0).expect("zero"));
        vm.set_state(&FROZEN_OVERRIDE, Value::int(0).expect("zero"));
    }
    let module = crate::module::new(vm, "_imp")?;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    let mode = intern::intern_static(&mut vm.rt, "default")?;
    crate::module::add(vm, module, "check_hash_based_pycs", mode)?;
    let magic = int::from_i64(&mut vm.rt, i64::from(vm::source::pyc_magic_number_token()))?;
    crate::module::add(vm, module, "pyc_magic_number_token", magic)?;
    let doc = string::from_str(
        &mut vm.rt,
        "(Extremely) low-level import machinery bits as used by importlib.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}

fn require_name(rt: &mut Rt, value: Value, function: &str, argument: &str) -> PyResult<Gc<Str>> {
    Gc::<Str>::downcast(value).ok_or_else(|| {
        let actual = if value.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(value).to_string()
        };
        rt.raise(
            Exc::TypeError,
            format_args!("{function}() {argument} must be str, not {actual}"),
        )
    })
}

/// An int kept in interpreter state (0 when unset).
fn state_int(vm: &VmThread, key: &'static StateKey) -> i64 {
    let value = vm.state(key);
    if value.is_int() { value.as_int() } else { 0 }
}

/// The parking key of the import lock: the address of its owner key.
fn lock_key() -> usize {
    (&raw const LOCK_OWNER).addr()
}

/// The running thread's serial as an immediate int.
fn me(vm: &VmThread) -> i64 {
    i64::try_from(vm.thread_serial()).unwrap_or(i64::MAX >> 17)
}

fn acquire_lock(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let me = me(vm);
    loop {
        let depth = state_int(vm, &LOCK_DEPTH);
        if depth == 0 || state_int(vm, &LOCK_OWNER) == me {
            vm.set_state(&LOCK_DEPTH, Value::int(depth + 1).expect("small depth"));
            vm.set_state(&LOCK_OWNER, Value::int(me).expect("thread serial"));
            return Ok(Value::NONE);
        }
        // Another thread holds it: wait with the GIL released until it is free.
        match vm.park(Some(lock_key()), None) {
            Wait::Interrupted => vm.service_poll()?,
            #[cfg(target_os = "emscripten")]
            Wait::Unavailable => {
                return Err(vm.rt.raise(Exc::RuntimeError, "cannot wait for the import lock"));
            }
            _ => {}
        }
    }
}

fn release_lock(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let depth = state_int(vm, &LOCK_DEPTH);
    if depth == 0 || state_int(vm, &LOCK_OWNER) != me(vm) {
        return Err(vm
            .rt
            .raise(Exc::RuntimeError, "not holding the import lock"));
    }
    vm.set_state(&LOCK_DEPTH, Value::int(depth - 1).expect("small depth"));
    if depth == 1 {
        vm.set_state(&LOCK_OWNER, Value::int(0).expect("zero"));
        vm.unpark_one(lock_key());
    }
    Ok(Value::NONE)
}

/// `PyOS_BeforeFork`'s `_PyImport_AcquireLock`: takes the import lock (waiting, with the GIL
/// released, for another thread's import to finish) so the child never sees a half-imported
/// module.
#[cfg(not(target_os = "emscripten"))]
pub(crate) fn acquire_for_fork(vm: &mut VmThread) -> PyResult<()> {
    acquire_lock(&mut vm.rt, Value::NONE).map(drop)
}

/// Releases the import lock [`acquire_for_fork`] took, in the parent and in the child (where
/// the forking thread keeps its serial, so it still owns the lock).
#[cfg(not(target_os = "emscripten"))]
pub(crate) fn release_after_fork(vm: &mut VmThread) {
    if release_lock(&mut vm.rt, Value::NONE).is_err() {
        vm.rt.clear_exception();
    }
}

fn lock_held(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let depth = vm.state(&LOCK_DEPTH);
    Ok(Value::from_bool(number::truthy(&mut vm.rt, depth)?))
}

fn is_builtin(rt: &mut Rt, _module: Value, name: Value) -> PyResult<Value> {
    let name = require_name(rt, name, "is_builtin", "argument")?;
    let name = name.to_string();
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let result = if matches!(name.as_str(), "sys" | "builtins") {
        -1
    } else {
        i64::from(vm.native_initializer(&name).is_some())
    };
    Ok(Value::int(result).expect("builtin status"))
}

fn is_frozen(rt: &mut Rt, _module: Value, name: Value) -> PyResult<Value> {
    require_name(rt, name, "is_frozen", "argument")?;
    Ok(Value::FALSE)
}

fn init_frozen(rt: &mut Rt, _module: Value, name: Value) -> PyResult<Value> {
    require_name(rt, name, "init_frozen", "argument")?;
    Ok(Value::NONE)
}

fn empty_names(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    list::from_slice(rt, &[])
}

fn frozen_error(rt: &mut Rt, name: Value, prefix: &str, suffix: &str) -> objects::Raised {
    match repr::repr(rt, name) {
        Ok(name) => {
            let name = Gc::<Str>::downcast(name).expect("repr string");
            rt.raise(Exc::ImportError, format_args!("{prefix}{}{suffix}", *name))
        }
        Err(error) => error,
    }
}

fn is_frozen_package(rt: &mut Rt, _module: Value, name: Value) -> PyResult<Value> {
    require_name(rt, name, "is_frozen_package", "argument")?;
    Err(frozen_error(rt, name, "No such frozen object named ", ""))
}

fn find_frozen(rt: &mut Rt, _module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let names = Gc::<Tuple>::downcast(kwnames);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("find_frozen() takes exactly 1 positional argument ({positional} given)"),
        ));
    }
    require_name(rt, args[0], "find_frozen", "argument 1")?;
    if let Some(names) = names {
        for index in 0..keywords {
            let name = tuple::item(names, index);
            if !crate::module::name_is(name, "withdata") {
                let name = Gc::<Str>::downcast(name).expect("keyword name");
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "find_frozen() got an unexpected keyword argument '{}'",
                        *name
                    ),
                ));
            }
            // Parse even when there is no frozen entry: user __bool__ still runs.
            number::truthy(rt, args[positional + index])?;
        }
    }
    Ok(Value::NONE)
}

fn get_frozen_object(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let name = args[0];
    require_name(rt, name, "get_frozen_object", "argument 1")?;
    let data = args.get(1).copied().unwrap_or(Value::NONE);
    if data.is_none() {
        return Err(frozen_error(rt, name, "No such frozen object named ", ""));
    }
    let Some(bytes) = bytes::as_vec(data) else {
        let actual = rt.type_name(data);
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("get_frozen_object() argument 2 must be bytes, not {actual}"),
        ));
    };
    if bytes.is_empty() {
        return Err(frozen_error(
            rt,
            name,
            "Frozen object named ",
            " is invalid",
        ));
    }
    // Explicit supplied data uses marshal's validation, even when the name is absent
    // from the frozen table. Do not duplicate its binary decoder here.
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let module_name = intern::intern_static(&mut vm.rt, "marshal")?;
    let module = vm::import::import_name(
        vm,
        module_name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    let loads = crate::module::get(&mut vm.rt, module, "loads")?.expect("marshal.loads");
    let Ok(value) = call::call(&mut vm.rt, loads, &[data], Value::NONE) else {
        vm.rt.clear_exception();
        return Err(frozen_error(
            &mut vm.rt,
            name,
            "Frozen object named ",
            " is invalid",
        ));
    };
    if Gc::<vm::code::Code>::downcast(value).is_some() {
        return Ok(value);
    }
    let name = repr::repr(&mut vm.rt, name)?;
    let name = Gc::<Str>::downcast(name).expect("repr string");
    Err(vm.rt.raise(
        Exc::TypeError,
        format_args!("frozen object {} is not a code object", *name),
    ))
}

fn create_builtin(rt: &mut Rt, _module: Value, spec: Value) -> PyResult<Value> {
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    vm::import::create_builtin(unsafe { VmThread::from_rt(rt) }, spec)
}

const fn exec_builtin(rt: &mut Rt, _module: Value, module: Value) -> PyResult<Value> {
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    vm::import::exec_builtin(unsafe { VmThread::from_rt(rt) }, module)
}

/// `_imp.create_dynamic(spec, file=None)`: loads the extension module `spec` names (the
/// second argument is accepted and ignored, as in CPython).
#[cfg(not(target_os = "emscripten"))]
fn create_dynamic(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    capi::dynload::create_dynamic(unsafe { VmThread::from_rt(rt) }, args[0])
}

/// `_imp.exec_dynamic(mod)`: runs a multi-phase extension module's exec slots.
#[cfg(not(target_os = "emscripten"))]
fn exec_dynamic(rt: &mut Rt, _module: Value, module: Value) -> PyResult<Value> {
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    capi::dynload::exec_dynamic(unsafe { VmThread::from_rt(rt) }, module)
}

/// `_imp.extension_suffixes()`: the suffixes of loadable extension modules.
fn extension_suffixes(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    #[cfg(not(target_os = "emscripten"))]
    {
        capi::dynload::extension_suffixes(rt)
    }
    #[cfg(target_os = "emscripten")]
    {
        list::from_slice(rt, &[])
    }
}

fn c_integer(rt: &mut Rt, value: Value, width: &str) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    let integer = int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            format_args!("Python int too large to convert to C {width}"),
        )
    })?;
    if width == "int" && i32::try_from(integer).is_err() {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        ));
    }
    Ok(integer)
}

fn override_frozen(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let value = c_integer(rt, value, "int")?;
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.set_state(&FROZEN_OVERRIDE, Value::int(value).expect("C int"));
    Ok(Value::NONE)
}

/// `_imp._override_multi_interp_extensions_check(override)`: sets the running
/// subinterpreter's extension check override and returns the previous one.
fn override_extensions(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let value = c_integer(rt, value, "int")?;
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm::interpreters::is_main(vm) {
        return Err(vm.rt.raise(
            Exc::RuntimeError,
            "_imp._override_multi_interp_extensions_check() cannot be used in the main interpreter",
        ));
    }
    let previous = vm::interpreters::override_extensions_check(vm, value);
    Ok(Value::int(previous).expect("C int override"))
}

fn fix_co_filename(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let Some(code) = Gc::<vm::code::Code>::downcast(args[0]) else {
        let actual = if args[0].is_none() {
            "None".to_owned()
        } else {
            rt.type_name(args[0]).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("_fix_co_filename() argument 1 must be code, not {actual}"),
        ));
    };
    require_name(rt, args[1], "_fix_co_filename", "argument 2")?;
    vm::code::fix_filename(rt, code, args[1])?;
    Ok(Value::NONE)
}

/// `_imp._set_lazy_attributes(module, name)`: `name` finished loading, so it leaves
/// `sys.lazy_modules` and its parent's pending lazy children (PEP 810).
fn set_lazy_attributes(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    require_name(rt, args[1], "_set_lazy_attributes", "argument 2")?;
    // SAFETY: native module functions run on the Rt prefix of their VmThread.
    vm::import::set_lazy_attributes(unsafe { VmThread::from_rt(rt) }, args[1])?;
    Ok(Value::NONE)
}

fn source_hash(rt: &mut Rt, _module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let names = Gc::<Tuple>::downcast(kwnames);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "source_hash() takes at most 2 arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut values = Value::padded::<2>(&args[..positional]);
    if let Some(names) = names {
        for index in 0..keywords {
            let name = tuple::item(names, index);
            if let Some(slot) = ["key", "source"]
                .iter()
                .position(|expected| crate::module::name_is(name, expected))
            {
                values[slot] = args[positional + index];
            }
        }
    }
    for (index, name) in ["key", "source"].iter().enumerate() {
        if values[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "source_hash() missing required argument '{name}' (pos {})",
                    index + 1
                ),
            ));
        }
    }
    let key = c_integer(rt, values[0], "long")? as u64;
    let Some(source) = bytes::as_vec(values[1]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "a bytes-like object is required, not '{}'",
                rt.type_name(values[1])
            ),
        ));
    };
    let hash = hashing::keyed_hash(&source, key);
    bytes::from_bytes(rt, &hash.to_le_bytes())
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("acquire_lock", NativeFn::NoArgs(acquire_lock)),
    MethodDef::method("release_lock", NativeFn::NoArgs(release_lock)),
    MethodDef::method("lock_held", NativeFn::NoArgs(lock_held)),
    MethodDef::method("is_builtin", NativeFn::OneArg(is_builtin)),
    MethodDef::method("create_builtin", NativeFn::OneArg(create_builtin)),
    MethodDef::method("exec_builtin", NativeFn::OneArg(exec_builtin)),
    MethodDef::method("is_frozen", NativeFn::OneArg(is_frozen)),
    MethodDef::method("is_frozen_package", NativeFn::OneArg(is_frozen_package)),
    MethodDef::method("init_frozen", NativeFn::OneArg(init_frozen)),
    MethodDef::method("find_frozen", NativeFn::Keywords(find_frozen)),
    MethodDef::method(
        "get_frozen_object",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: get_frozen_object,
        },
    ),
    MethodDef::method("_frozen_module_names", NativeFn::NoArgs(empty_names)),
    MethodDef::method("extension_suffixes", NativeFn::NoArgs(extension_suffixes)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "create_dynamic",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: create_dynamic,
        },
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("exec_dynamic", NativeFn::OneArg(exec_dynamic)),
    MethodDef::method(
        "_override_frozen_modules_for_tests",
        NativeFn::OneArg(override_frozen),
    ),
    MethodDef::method(
        "_override_multi_interp_extensions_check",
        NativeFn::OneArg(override_extensions),
    ),
    MethodDef::method(
        "_fix_co_filename",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: fix_co_filename,
        },
    ),
    MethodDef::method("source_hash", NativeFn::Keywords(source_hash)),
    MethodDef::method(
        "_set_lazy_attributes",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: set_lazy_attributes,
        },
    ),
];
