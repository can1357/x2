//! The native `sys` module and process/interpreter metadata.

use abi::Value;
use objects::dict::Dict;
use objects::string::Str;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, attribute, dict, instance,
    int, intern, list, number, repr, string, tuple, typeops,
};
use vm::image::Profile;
use vm::{StateKey, TypeKey, VmThread, function, traceback};

/// Registry identity of the read-only interpreter version record.
pub static VERSION_INFO_TYPE: TypeKey = TypeKey::new("sys.version_info");
/// Registry identity of the platform float representation record.
pub static FLOAT_INFO_TYPE: TypeKey = TypeKey::new("sys.float_info");
/// Registry identity of the integer representation record.
pub static INT_INFO_TYPE: TypeKey = TypeKey::new("sys.int_info");
/// Registry identity of the hash algorithm record.
pub static HASH_INFO_TYPE: TypeKey = TypeKey::new("sys.hash_info");
/// Registry identity of the non-constructible interpreter flags record.
pub static FLAGS_TYPE: TypeKey = TypeKey::new("sys.flags");
/// Registry identity of the platform thread implementation record.
pub static THREAD_INFO_TYPE: TypeKey = TypeKey::new("sys.thread_info");
/// Registry identity of the async-generator hook pair returned to Python.
pub static ASYNCGEN_HOOKS_TYPE: TypeKey = TypeKey::new("sys.asyncgen_hooks");
/// Per-interpreter audit callbacks, kept alive independently of mutable sys attributes.
pub static AUDIT_HOOKS: StateKey = StateKey::new("sys.audit_hooks");
/// The configured thread-switch interval in whole microseconds.
pub static SWITCH_INTERVAL: StateKey = StateKey::new("sys.switch_interval");
/// Canonical `types.SimpleNamespace`, also used for `sys.implementation` and exported by `_types`.
pub static NAMESPACE_TYPE: TypeKey = TypeKey::new("types.SimpleNamespace");

static NAMESPACE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(namespace_new)),
    MethodDef::method("__init__", NativeFn::Keywords(namespace_init)),
    MethodDef::getter("__dict__", namespace_dict),
    MethodDef::method("__repr__", NativeFn::NoArgs(namespace_repr)),
    MethodDef::method("__eq__", NativeFn::OneArg(namespace_eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(namespace_ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(namespace_lt)),
    MethodDef::method("__le__", NativeFn::OneArg(namespace_le)),
    MethodDef::method("__gt__", NativeFn::OneArg(namespace_gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(namespace_ge)),
    MethodDef::method("__replace__", NativeFn::Keywords(namespace_replace)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(namespace_reduce)),
];
use crate::{InstallOptions, io, module as modules};

static METHODS: &[MethodDef] = &[
    MethodDef::method(
        "exit",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: exit,
        },
    ),
    MethodDef::method("getrecursionlimit", NativeFn::NoArgs(getrecursionlimit)),
    MethodDef::method("setrecursionlimit", NativeFn::OneArg(setrecursionlimit)),
    MethodDef::method("exception", NativeFn::NoArgs(exception)),
    MethodDef::method("exc_info", NativeFn::NoArgs(exc_info)),
    MethodDef::method("intern", NativeFn::OneArg(intern_string)),
    MethodDef::method("getdefaultencoding", NativeFn::NoArgs(getdefaultencoding)),
    MethodDef::method(
        "getfilesystemencoding",
        NativeFn::NoArgs(getdefaultencoding),
    ),
    MethodDef::method(
        "getfilesystemencodeerrors",
        NativeFn::NoArgs(getfilesystemencodeerrors),
    ),
    MethodDef::method("getswitchinterval", NativeFn::NoArgs(getswitchinterval)),
    MethodDef::method("setswitchinterval", NativeFn::OneArg(setswitchinterval)),
    MethodDef::method("getsizeof", NativeFn::Keywords(getsizeof)),
    MethodDef::method(
        "get_int_max_str_digits",
        NativeFn::NoArgs(get_int_max_str_digits),
    ),
    MethodDef::method(
        "set_int_max_str_digits",
        NativeFn::Keywords(set_int_max_str_digits),
    ),
    MethodDef::method("get_asyncgen_hooks", NativeFn::NoArgs(get_asyncgen_hooks)),
    MethodDef::method("set_asyncgen_hooks", NativeFn::Keywords(set_asyncgen_hooks)),
    MethodDef::method("is_finalizing", NativeFn::NoArgs(is_finalizing)),
    MethodDef::method("_baserepl", NativeFn::NoArgs(baserepl)),
    MethodDef::method(
        "get_coroutine_origin_tracking_depth",
        NativeFn::NoArgs(get_coroutine_origin_tracking_depth),
    ),
    MethodDef::method(
        "set_coroutine_origin_tracking_depth",
        NativeFn::Keywords(set_coroutine_origin_tracking_depth),
    ),
    MethodDef::method("addaudithook", NativeFn::OneArg(addaudithook)),
    MethodDef::method(
        "audit",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: audit_python,
        },
    ),
    MethodDef::method("breakpointhook", NativeFn::Keywords(breakpointhook)),
    MethodDef::method(
        "activate_stack_trampoline",
        NativeFn::OneArg(activate_stack_trampoline),
    ),
    MethodDef::method(
        "deactivate_stack_trampoline",
        NativeFn::NoArgs(disabled_callback),
    ),
    MethodDef::method(
        "is_stack_trampoline_active",
        NativeFn::NoArgs(inactive_facility),
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "is_remote_debug_enabled",
        NativeFn::NoArgs(crate::stdlib::remote_debugging::sys_is_remote_debug_enabled),
    ),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method(
        "remote_exec",
        NativeFn::Keywords(crate::stdlib::remote_debugging::sys_remote_exec),
    ),
    MethodDef::method(
        "getunicodeinternedsize",
        NativeFn::Keywords(getunicodeinternedsize),
    ),
    MethodDef::method(
        "_get_cpu_count_config",
        NativeFn::NoArgs(get_cpu_count_config),
    ),
    MethodDef::method("_is_gil_enabled", NativeFn::NoArgs(is_gil_enabled)),
    MethodDef::method("_is_interned", NativeFn::OneArg(is_interned)),
    MethodDef::method("getrefcount", NativeFn::OneArg(getrefcount)),
    MethodDef::method("_is_immortal", NativeFn::OneArg(is_immortal_fn)),
    MethodDef::method("getallocatedblocks", NativeFn::NoArgs(getallocatedblocks)),
    MethodDef::method(
        "_clear_internal_caches",
        NativeFn::NoArgs(clear_internal_caches),
    ),
    MethodDef::method("_clear_type_cache", NativeFn::NoArgs(clear_type_cache)),
    MethodDef::method("_current_frames", NativeFn::NoArgs(current_frames)),
    MethodDef::method("_current_exceptions", NativeFn::NoArgs(current_exceptions)),
    MethodDef::method("_debugmallocstats", NativeFn::NoArgs(debugmallocstats)),
    MethodDef::method("_dump_tracelets", NativeFn::Keywords(dump_tracelets)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("getdlopenflags", NativeFn::NoArgs(getdlopenflags)),
    #[cfg(not(target_os = "emscripten"))]
    MethodDef::method("setdlopenflags", NativeFn::OneArg(setdlopenflags)),
    MethodDef::method("set_lazy_imports", NativeFn::Keywords(set_lazy_imports)),
    MethodDef::method("get_lazy_imports", NativeFn::NoArgs(get_lazy_imports)),
    MethodDef::method(
        "set_lazy_imports_filter",
        NativeFn::Keywords(set_lazy_imports_filter),
    ),
    MethodDef::method(
        "get_lazy_imports_filter",
        NativeFn::NoArgs(get_lazy_imports_filter),
    ),
    MethodDef::method(
        "_getframe",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: getframe,
        },
    ),
    MethodDef::method(
        "_getframemodulename",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: getframemodulename,
        },
    ),
    MethodDef::method(
        "excepthook",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: excepthook,
        },
    ),
    MethodDef::method("displayhook", NativeFn::OneArg(displayhook)),
    MethodDef::method("unraisablehook", NativeFn::OneArg(unraisablehook)),
];

pub(crate) fn module(vm: &mut VmThread) -> PyResult<Value> {
    let module = vm.sys_module();
    if module.is_none() {
        Err(vm.rt.raise(Exc::RuntimeError, "lost sys module"))
    } else {
        Ok(module)
    }
}
pub(crate) fn get(rt: &mut Rt, name: &'static str) -> PyResult<Option<Value>> {
    // SAFETY: all builtin native functions receive the runtime of their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let sys = module(vm)?;
    modules::get(&mut vm.rt, sys, name)
}

pub(crate) fn install(vm: &mut VmThread, options: &InstallOptions) -> PyResult<()> {
    install_extension_suffixes();
    let sys = modules::new(vm, "sys")?;
    vm.set_sys_module(sys);
    let hooks = list::from_slice(&mut vm.rt, &[])?;
    vm.set_state(&AUDIT_HOOKS, hooks);
    vm.set_state(
        &SWITCH_INTERVAL,
        Value::int(5000).expect("default interval"),
    );
    modules::add(vm, sys, "modules", vm.modules())?;
    install_argv(vm, sys, options)?;
    install_path(vm, sys, options)?;
    for def in METHODS.iter().chain(vm::trace::SYS_METHODS) {
        modules::native(&mut vm.rt, sys, def)?;
    }
    for (name, text) in [
        ("version", vm::program::VERSION),
        ("platform", if cfg!(windows) { "win32" } else { std::env::consts::OS }),
        (
            "byteorder",
            if cfg!(target_endian = "little") {
                "little"
            } else {
                "big"
            },
        ),
    ] {
        let text = if name == "platform" && text == "macos" {
            "darwin"
        } else {
            text
        };
        let value = string::from_str(&mut vm.rt, text)?;
        modules::add(vm, sys, name, value)?;
    }
    let maxsize = int::from_i64(&mut vm.rt, isize::MAX as i64)?;
    modules::add(vm, sys, "maxsize", maxsize)?;
    modules::add(
        vm,
        sys,
        "maxunicode",
        Value::int(0x10ffff).expect("maxunicode"),
    )?;
    modules::add(
        vm,
        sys,
        "hexversion",
        Value::int(0x030f02f0).expect("version"),
    )?;
    install_info(vm, sys)?;
    install_monitoring(vm, sys)?;
    install_jit(vm, sys)?;
    let warnoptions = list::from_slice(&mut vm.rt, &[])?;
    let list = Gc::<list::List>::exact(warnoptions).expect("warning options");
    let mut filters: Vec<&str> = Vec::with_capacity(options.warnoptions.len() + 1);
    for option in &options.warnoptions {
        filters.retain(|previous| *previous != option.as_str());
        filters.push(option.as_str());
    }
    let bytes_filter = match vm.rt.bytes_warning() {
        0 => None,
        1 => Some("default::BytesWarning"),
        _ => Some("error::BytesWarning"),
    };
    if let Some(option) = bytes_filter {
        filters.retain(|previous| *previous != option);
        filters.push(option);
    }
    for option in filters {
        let value = string::from_str(&mut vm.rt, option)?;
        list::append(&mut vm.rt, list, value)?;
    }
    modules::add(vm, sys, "warnoptions", warnoptions)?;
    let lazy_modules = vm::import::init_lazy_imports(vm)?;
    modules::add(vm, sys, "lazy_modules", lazy_modules)?;
    refresh_builtin_module_names(vm)?;
    install_environment(vm, sys)?;
    for (name, backup) in [
        ("displayhook", "__displayhook__"),
        ("excepthook", "__excepthook__"),
        ("unraisablehook", "__unraisablehook__"),
        ("breakpointhook", "__breakpointhook__"),
    ] {
        let value = modules::get(&mut vm.rt, sys, name)?.expect("installed function");
        modules::add(vm, sys, backup, value)?;
    }
    Ok(())
}

/// `sys.path`: the invocation's, or the script's directory and the standard library.
fn install_path(vm: &mut VmThread, sys: Value, options: &InstallOptions) -> PyResult<()> {
    let defaults;
    let paths = if let Some(paths) = &options.path {
        paths
    } else {
        let directory = options.argv.first().map_or_else(String::new, |script| {
            let main_path = vm::program::main_path(script);
            let absolute = std::path::PathBuf::from(main_path);
            let resolved = absolute.canonicalize().unwrap_or(absolute);
            resolved.parent().map_or_else(String::new, |directory| {
                directory
                    .canonicalize()
                    .unwrap_or_else(|_| directory.to_path_buf())
                    .to_string_lossy()
                    .into_owned()
            })
        });
        defaults = vec![
            directory,
            vm::import::default_stdlib_path()
                .to_string_lossy()
                .into_owned(),
        ];
        &defaults
    };
    let path = list::from_slice(&mut vm.rt, &[])?;
    let path_list = Gc::<list::List>::exact(path).expect("list");
    for entry in paths {
        let text = string::from_str(&mut vm.rt, entry)?;
        list::append(&mut vm.rt, path_list, text)?;
    }
    modules::add(vm, sys, "path", path)
}

/// The process-bound part of [`install`]: what a heap image (ADR 0213) of `profile` does
/// not hold, run again on an interpreter restored from one (and after a capture): the
/// extension suffixes (process-wide), `sys.argv`, `sys.orig_argv`, and for the `Base`
/// profile `sys.path` (since `Base` does not key `PYTHONPATH`). The installation location
/// (`sys.prefix`, `sys.executable`, etc.) is already in both images, keyed by executable and
/// stdlib stamps.
///
/// # Errors
/// Allocation failures.
pub(crate) fn install_process_state(
    vm: &mut VmThread,
    options: &InstallOptions,
    profile: Profile,
) -> PyResult<()> {
    install_extension_suffixes();
    let sys = vm.sys_module();
    install_argv(vm, sys, options)?;
    if profile == Profile::Base {
        install_path(vm, sys, options)?;
    }
    install_orig_argv(vm, sys)
}

/// The file finder tries the C API's extension suffixes (x2's own and the stable ABI's)
/// before `.py`, and CPython's version-specific and free-threaded stable-ABI binaries after
/// it (to refuse them by name; ADRs 0056, 0078).
fn install_extension_suffixes() {
    #[cfg(not(target_os = "emscripten"))]
    vm::import::set_extension_suffixes(
        capi::dynload::EXTENSION_SUFFIXES,
        capi::dynload::foreign_extension_suffixes(),
    );
}

/// `sys.argv`: the script and its arguments, or `['']`.
fn install_argv(vm: &mut VmThread, sys: Value, options: &InstallOptions) -> PyResult<()> {
    let argv = list::from_slice(&mut vm.rt, &[])?;
    let argv_list = Gc::<list::List>::exact(argv).expect("list");
    // A start-up built for a heap image holds no arguments: `install_process_state` fills
    // `sys.argv` after the capture or restore.
    if vm::image::capturing() {
        return modules::add(vm, sys, "argv", argv);
    }
    if options.argv.is_empty() {
        let empty = vm.rt.shared().consts.empty_str;
        list::append(&mut vm.rt, argv_list, empty)?;
    } else {
        for arg in &options.argv {
            let text = string::from_str(&mut vm.rt, arg)?;
            list::append(&mut vm.rt, argv_list, text)?;
        }
    }
    modules::add(vm, sys, "argv", argv)
}

/// `sys.get_coroutine_origin_tracking_depth()`: this thread's `cr_origin` depth.
fn get_coroutine_origin_tracking_depth(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let depth = unsafe { VmThread::from_rt(rt) }.coroutine_origin_depth();
    Ok(Value::int(i64::from(depth)).expect("a u32 fits an immediate int"))
}

/// `sys.set_coroutine_origin_tracking_depth(depth)`: a C int, `ValueError` when negative.
fn set_coroutine_origin_tracking_depth(
    rt: &mut Rt,
    _: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [depth] = crate::scope::bind(
        rt,
        "set_coroutine_origin_tracking_depth",
        args,
        names,
        ["depth"],
        1,
    )?;
    let depth = c_int(rt, depth)?;
    let Ok(depth) = u32::try_from(depth) else {
        return Err(rt.raise(Exc::ValueError, "depth must be >= 0"));
    };
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    unsafe { VmThread::from_rt(rt) }.set_coroutine_origin_depth(depth);
    Ok(Value::NONE)
}

/// `sys._baserepl()`: the basic read-eval-print loop on the standard streams.
fn baserepl(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    vm::program::base_repl(unsafe { VmThread::from_rt(rt) })?;
    Ok(Value::NONE)
}

fn getfilesystemencodeerrors(rt: &mut Rt, _: Value) -> PyResult<Value> {
    intern::intern_static(rt, "surrogateescape")
}

fn getswitchinterval(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let interval = vm.state(&SWITCH_INTERVAL);
    let interval = int::to_f64(&mut vm.rt, interval)?;
    Ok(Value::from_f64(interval * 1e-6))
}

fn setswitchinterval(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let interval = number::as_f64(rt, value)?;
    if interval <= 0.0 {
        return Err(rt.raise(Exc::ValueError, "switch interval must be strictly positive"));
    }
    // ARM64 CPython saturates conversion to unsigned long, including NaN -> 0.
    let micros = (interval * 1e6) as u64;
    let value = int::from_i128(rt, micros as i128)?;
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.set_state(&SWITCH_INTERVAL, value);
    vm.gil().set_interval_us(micros);
    Ok(Value::NONE)
}

fn sizeof_value(rt: &mut Rt, object: Value) -> PyResult<Value> {
    let name = intern::intern_static(rt, "__sizeof__")?;
    let name = Gc::<Str>::downcast(name).expect("interned name");
    let ty = rt.type_of(object);
    let method = objects::mro::lookup(ty, name).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!("Type {} doesn't define __sizeof__", ty.display_name()),
        )
    })?;
    let size = objects::call::call_method_value(rt, method, object, &[], Value::NONE)?;
    if !rt.has_type_flags(size, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "an integer is required"));
    }
    let size = int::to_exact(rt, size)?;
    let size = int::to_i64(size).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })?;
    if size < 0 {
        return Err(rt.raise(Exc::ValueError, "__sizeof__() should return >= 0"));
    }
    // The runtime's object headers are already included by __sizeof__; there is no GC pre-header.
    int::from_i64(rt, size)
}

fn getsizeof(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [object, default] =
        crate::scope::bind(rt, "getsizeof", args, names, ["object", "default"], 1)?;
    match sizeof_value(rt, object) {
        Err(_) if !default.is_unbound() && rt.catch(Exc::TypeError) => Ok(default),
        result => result,
    }
}

fn get_int_max_str_digits(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let limit = rt.shared().int_max_str_digits;
    int::from_i128(rt, limit as i128)
}

fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn set_int_max_str_digits(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = crate::scope::bind(rt, "set_int_max_str_digits", args, names, ["maxdigits"], 1)?;
    let value = c_int(rt, value)?;
    if value != 0 && value < 640 {
        return Err(rt.raise(
            Exc::ValueError,
            "maxdigits must be >= 640 or 0 for unlimited",
        ));
    }
    rt.shared_mut().int_max_str_digits = value as usize;
    Ok(Value::NONE)
}

fn get_asyncgen_hooks(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&ASYNCGEN_HOOKS_TYPE)
        .expect("sys installed hook record");
    let (firstiter, finalizer) = vm.asyncgen_hooks();
    structseq::new(&mut vm.rt, ty, &[firstiter, finalizer])
}

fn set_asyncgen_hooks(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("function takes at most 2 arguments ({} given)", args.len()),
        ));
    }
    let names = Gc::<tuple::Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    let mut values = [Value::UNBOUND; 2];
    values[..positional].copy_from_slice(&args[..positional]);
    for i in 0..keywords {
        let key = tuple::item(names.expect("keyword tuple"), i);
        let index = if modules::name_is(key, "firstiter") {
            0
        } else if modules::name_is(key, "finalizer") {
            1
        } else {
            let name = Gc::<Str>::downcast(key).expect("keyword string");
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "this function got an unexpected keyword argument '{}'",
                    *name
                ),
            ));
        };
        if !values[index].is_unbound() {
            let name = Gc::<Str>::downcast(key).expect("keyword string");
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for function given by name ('{}') and position ({})",
                    *name,
                    index + 1
                ),
            ));
        }
        values[index] = args[positional + i];
    }
    for (name, value) in [("finalizer", values[1]), ("firstiter", values[0])] {
        if !value.is_unbound()
            && !value.is_none()
            && !value.is_func()
            && rt.type_of(value).slot(objects::Slot::Call).is_none()
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!("callable {name} expected, got {}", rt.type_name(value)),
            ));
        }
    }
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let (_, old_finalizer) = vm.asyncgen_hooks();
    if !values[1].is_unbound() {
        set_async_hook(vm, AsyncHook::Finalizer, values[1])?;
    }
    if !values[0].is_unbound() && set_async_hook(vm, AsyncHook::Firstiter, values[0]).is_err() {
        let exception = vm.rt.take_exception();
        if set_async_hook(vm, AsyncHook::Finalizer, old_finalizer).is_err() {
            vm.rt.clear_exception();
        }
        return Err(vm.rt.raise_value(exception));
    }
    Ok(Value::NONE)
}

enum AsyncHook {
    Firstiter,
    Finalizer,
}

fn set_async_hook(vm: &mut VmThread, hook: AsyncHook, value: Value) -> PyResult<()> {
    let event = match hook {
        AsyncHook::Firstiter => "sys.set_asyncgen_hook_firstiter",
        AsyncHook::Finalizer => "sys.set_asyncgen_hook_finalizer",
    };
    audit(vm, event, &[])?;
    let (firstiter, finalizer) = vm.asyncgen_hooks();
    match hook {
        AsyncHook::Firstiter => vm.set_asyncgen_hooks(value, finalizer),
        AsyncHook::Finalizer => vm.set_asyncgen_hooks(firstiter, value),
    }
    Ok(())
}

const fn is_finalizing(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    Ok(Value::from_bool(
        unsafe { VmThread::from_rt(rt) }.is_finalizing(),
    ))
}

const fn disabled_callback(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

const fn inactive_facility(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

const fn is_gil_enabled(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}

fn activate_stack_trampoline(rt: &mut Rt, _: Value, backend: Value) -> PyResult<Value> {
    let backend = Gc::<Str>::downcast(backend).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "activate_stack_trampoline() argument must be str, not {}",
                rt.type_name(backend)
            ),
        )
    })?;
    if string::code_points(backend).any(|point| point == 0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Err(rt.raise(Exc::ValueError, "perf trampoline not available"))
}

/// CPython 3.15's reference count of an immortal object (`_Py_IMMORTAL_INITIAL_REFCNT`).
const IMMORTAL_REFCNT: i64 = 3_221_225_472;

/// Whether CPython 3.15 keeps `value` immortal (PEP 683): the singletons, small ints, the
/// empty tuple, `str` and `bytes`, one-character Latin-1 strings, single bytes and the static
/// (non-heap) types. (CPython's statically allocated identifier strings and code constants are
/// immortal too; x2 cannot tell them apart.)
fn is_immortal(rt: &Rt, value: Value) -> bool {
    if value.is_none()
        || value == Value::TRUE
        || value == Value::FALSE
        || value == Value::NOT_IMPLEMENTED
        || rt.is_exact(value, BuiltinType::Ellipsis)
    {
        return true;
    }
    if rt.is_exact(value, BuiltinType::Int) {
        return int::to_i64(value).is_some_and(|small| (-5..=256).contains(&small));
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        let mut chars = string::code_points(text);
        return match (chars.next(), chars.next()) {
            (None, _) => true,
            (Some(first), None) => first < 256,
            _ => false,
        };
    }
    if let Some(items) = Gc::<tuple::Tuple>::exact(value) {
        return tuple::len(items) == 0;
    }
    if let Some(bytes) = Gc::<objects::bytes::Bytes>::downcast(value) {
        return objects::bytes::as_bytes(&bytes).len() <= 1;
    }
    Gc::<objects::Type>::downcast(value).is_some_and(|ty| !ty.has_flags(TypeFlags::HEAP_TYPE))
}

/// `sys.getrefcount(object)`: CPython's immortal count for recognized immortals; otherwise
/// 2 (one binding plus the argument) plus counted C references, if any.
fn getrefcount(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let count = if is_immortal(rt, value) {
        IMMORTAL_REFCNT
    } else {
        2 + i64::from(rt.capi_hooks().map_or(0, |hooks| (hooks.c_refcount)(value)))
    };
    int::from_i64(rt, count)
}

/// `sys._is_immortal(op)`.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for native functions"
)]
fn is_immortal_fn(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    Ok(Value::from_bool(is_immortal(rt, value)))
}

/// `sys.getallocatedblocks()`: the heap objects allocated and not yet collected.
fn getallocatedblocks(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let stats = rt.heap().stats();
    let live = stats
        .objects_allocated
        .saturating_sub(stats.objects_collected);
    int::from_i64(rt, i64::try_from(live).unwrap_or(i64::MAX))
}

/// `sys._clear_internal_caches()`: x2's caches check their own guards, so nothing is kept
/// that could go stale.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for native functions"
)]
const fn clear_internal_caches(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `sys._clear_type_cache()`: deprecated in 3.15 in favour of `_clear_internal_caches`.
fn clear_type_cache(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let category = vm.rt.ty(BuiltinType::DeprecationWarning).value(&vm.rt);
    vm.warn(
        category,
        "sys._clear_type_cache() is deprecated and scheduled for removal in a future version. Use sys._clear_internal_caches() instead.",
        1,
    )?;
    Ok(Value::NONE)
}

/// `sys._current_frames()`: every thread's innermost frame, by thread id.
fn current_frames(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    traceback::current_frames(vm)
}

/// `sys._current_exceptions()`: the exception every thread is handling (or `None`), by
/// thread id.
fn current_exceptions(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    traceback::current_exceptions(vm)
}

/// `sys._debugmallocstats()`: x2 has no pymalloc, so there is nothing to report.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for native functions"
)]
const fn debugmallocstats(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `sys._dump_tracelets(outpath)`: writes CPython's tracelet graph, which has no tracelets
/// (x2's traces are not CPython's), as CPython does with its JIT off.
fn dump_tracelets(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [path] = crate::scope::bind(rt, "_dump_tracelets", args, names, ["outpath"], 1)?;
    let fspath = intern::intern_static(rt, "__fspath__")?;
    let path_like = rt.has_type_flags(path, TypeFlags::STR_SUBCLASS)
        || rt.has_type_flags(path, TypeFlags::BYTES_SUBCLASS)
        || {
            let class = rt.type_of(path).value(rt);
            attribute::getattr_opt(rt, class, fspath)?.is_some()
        };
    if !path_like {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(path)
            ),
        ));
    }
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let open_key = intern::intern_static(&mut vm.rt, "open")?;
    let builtins = Gc::<Dict>::exact(vm.builtins()).expect("the builtins dict");
    let open = dict::lookup(&mut vm.rt, builtins, open_key)?
        .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost builtins.open"))?;
    let mode = string::from_str(&mut vm.rt, "w")?;
    let file = objects::call::call(&mut vm.rt, open, &[path, mode], Value::NONE)?;
    let graph = string::from_str(
        &mut vm.rt,
        "digraph ideal {\n\n    rankdir = \"LR\"\n\n    node [colorscheme=greys9]\n}\n\n",
    )?;
    let write = intern::intern_static(&mut vm.rt, "write")?;
    let write = attribute::getattr(&mut vm.rt, file, write)?;
    objects::call::call(&mut vm.rt, write, &[graph], Value::NONE)?;
    let close = intern::intern_static(&mut vm.rt, "close")?;
    let close = attribute::getattr(&mut vm.rt, file, close)?;
    objects::call::call(&mut vm.rt, close, &[], Value::NONE)?;
    Ok(Value::NONE)
}

/// `sys._jit.is_available()`: x2 has its tracing JIT.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for native functions"
)]
const fn jit_is_available(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}

/// `sys._jit.is_enabled()`: `--jit=on`.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for native functions"
)]
const fn jit_is_enabled(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    Ok(Value::from_bool(
        unsafe { VmThread::from_rt(rt) }.config().jit,
    ))
}

/// `sys._jit.is_active()`: a native call always runs outside a trace.
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for native functions"
)]
const fn jit_is_active(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

static JIT_METHODS: &[MethodDef] = &[
    MethodDef::method("is_available", NativeFn::NoArgs(jit_is_available)),
    MethodDef::method("is_enabled", NativeFn::NoArgs(jit_is_enabled)),
    MethodDef::method("is_active", NativeFn::NoArgs(jit_is_active)),
];

/// `sys._jit`: a module object not entered in `sys.modules`, as in CPython.
fn install_jit(vm: &mut VmThread, sys: Value) -> PyResult<()> {
    let name = intern::intern_static(&mut vm.rt, "sys._jit")?;
    let jit = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    let doc = string::from_str(
        &mut vm.rt,
        "Utilities for observing just-in-time compilation.",
    )?;
    modules::set(&mut vm.rt, jit, "__doc__", doc)?;
    for def in JIT_METHODS {
        modules::native(&mut vm.rt, jit, def)?;
    }
    modules::add(vm, sys, "_jit", jit)
}

/// `sys.getdlopenflags()`: the `dlopen` flags extension modules are loaded with.
#[cfg(not(target_os = "emscripten"))]
fn getdlopenflags(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::int(i64::from(capi::dynload::dlopen_flags())).expect("a C int"))
}

/// `sys.setdlopenflags(flags)`: a C int.
#[cfg(not(target_os = "emscripten"))]
fn setdlopenflags(rt: &mut Rt, _: Value, flags: Value) -> PyResult<Value> {
    let flags = number::index(rt, flags)?;
    let flags = int::to_i64(flags)
        .and_then(|flags| i32::try_from(flags).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })?;
    capi::dynload::set_dlopen_flags(flags);
    Ok(Value::NONE)
}

/// `sys.set_lazy_imports(mode)`: `'normal'` or `'all'` (PEP 810).
fn set_lazy_imports(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [mode] = crate::scope::bind(rt, "set_lazy_imports", args, names, ["mode"], 1)?;
    let Some(text) = Gc::<Str>::downcast(mode) else {
        return Err(rt.raise(Exc::TypeError, "mode must be a string: 'normal' or 'all'"));
    };
    let all = match &*text.to_string() {
        "normal" => false,
        "all" => true,
        _ => return Err(rt.raise(Exc::ValueError, "mode must be 'normal' or 'all'")),
    };
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    vm::import::set_lazy_imports_all(unsafe { VmThread::from_rt(rt) }, all);
    Ok(Value::NONE)
}

/// `sys.get_lazy_imports()`: `'all'` or `'normal'`.
fn get_lazy_imports(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let all = vm::import::lazy_imports_all(unsafe { VmThread::from_rt(rt) });
    intern::intern_static(rt, if all { "all" } else { "normal" })
}

/// `sys.set_lazy_imports_filter(filter)`: a callable or `None`.
fn set_lazy_imports_filter(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [filter] = crate::scope::bind(rt, "set_lazy_imports_filter", args, names, ["filter"], 1)?;
    let callable = rt.type_of(filter).slot(objects::Slot::Call).is_some() || filter.is_func();
    if !filter.is_none() && !callable {
        return Err(rt.raise(Exc::ValueError, "filter provided but is not callable"));
    }
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    vm::import::set_lazy_imports_filter(unsafe { VmThread::from_rt(rt) }, filter);
    Ok(Value::NONE)
}

/// `sys.get_lazy_imports_filter()`: the filter or `None`.
fn get_lazy_imports_filter(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    Ok(vm::import::lazy_imports_filter(unsafe {
        VmThread::from_rt(rt)
    }))
}

fn get_cpu_count_config(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::int(i64::from(rt.shared().cpu_count)).expect("a C int fits an immediate int"))
}

fn getunicodeinternedsize(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if args.len() != keywords {
        return Err(rt.raise(
            Exc::TypeError,
            "getunicodeinternedsize() takes no positional arguments",
        ));
    }
    let [only_immortal] = crate::scope::bind(
        rt,
        "getunicodeinternedsize",
        args,
        names,
        ["_only_immortal"],
        0,
    )?;
    let immortal = !only_immortal.is_unbound() && number::truthy(rt, only_immortal)?;
    // GC-managed strings have no immortal reference-count state.
    let count = if immortal {
        0
    } else {
        string::interned_count(rt)
    };
    int::from_i128(rt, count as i128)
}

fn is_interned(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let text = Gc::<Str>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "_is_interned() argument must be str, not {}",
                rt.type_name(value)
            ),
        )
    })?;
    Ok(Value::from_bool(string::is_interned(text)))
}

/// Reports whether audit-only payload objects need to be materialized for Python callbacks.
pub fn has_audit_hooks(vm: &VmThread) -> bool {
    let hooks = vm.state(&AUDIT_HOOKS);
    !hooks.is_unbound() && list::len(Gc::<list::List>::exact(hooks).expect("audit hooks")) != 0
}

/// Delivers an audit event to this interpreter's registered Python callbacks.
pub fn audit(vm: &mut VmThread, event: &str, args: &[Value]) -> PyResult<()> {
    let hooks = vm.state(&AUDIT_HOOKS);
    if hooks.is_unbound() || list::len(Gc::<list::List>::exact(hooks).expect("audit hooks")) == 0 {
        return Ok(());
    }
    let event = string::from_str(&mut vm.rt, event)?;
    audit_values(vm, event, args)
}

fn audit_values(vm: &mut VmThread, event: Value, args: &[Value]) -> PyResult<()> {
    let hooks = vm.state(&AUDIT_HOOKS);
    if hooks.is_unbound() {
        return Ok(());
    }
    let hooks = Gc::<list::List>::exact(hooks).expect("audit hook list");
    if list::len(hooks) == 0 {
        return Ok(());
    }
    vm.rt.check_native_stack(" while calling an audit hook")?;
    let args = tuple::from_slice(&mut vm.rt, args)?;
    // As CPython's `sys_audit_tstate`: hooks run with tracing off unless the hook's
    // `__cantrace__` is true, which restores the caller's state for that hook.
    let outer = vm.suspend_events(true);
    let result = call_audit_hooks(vm, hooks, event, args, outer);
    vm.suspend_events(outer);
    result
}

/// The hook loop of [`audit_values`]; `outer` is the event-delivery state of the caller.
fn call_audit_hooks(
    vm: &mut VmThread,
    hooks: Gc<list::List>,
    event: Value,
    args: Value,
    outer: bool,
) -> PyResult<()> {
    let can_trace = intern::intern_static(&mut vm.rt, "__cantrace__")?;
    let mut index = 0;
    while let Some(hook) = list::item_at(hooks, index) {
        let flag = objects::attribute::getattr_opt(&mut vm.rt, hook, can_trace)?;
        let traced = flag
            .map(|flag| objects::number::truthy(&mut vm.rt, flag))
            .transpose()?
            .unwrap_or(false);
        if traced {
            vm.suspend_events(outer);
        }
        let called = objects::call::call(&mut vm.rt, hook, &[event, args], Value::NONE);
        if traced {
            vm.suspend_events(true);
        }
        called?;
        index += 1;
    }
    Ok(())
}

fn audit_python(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(&event) = args.first() else {
        return Err(rt.raise(Exc::TypeError, "audit expected at least 1 argument, got 0"));
    };
    if !rt.has_type_flags(event, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "audit() argument 1 must be str, not {}",
                rt.type_name(event)
            ),
        ));
    }
    let text = Gc::<Str>::downcast(event)
        .expect("a str subclass instance")
        .to_string();
    // Through the runtime's audit hook, so hooks added from C see Python-raised events too.
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    unsafe { VmThread::from_rt(rt) }.audit(&text, &args[1..])?;
    Ok(Value::NONE)
}

fn addaudithook(rt: &mut Rt, _: Value, hook: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if let Err(error) = vm.audit("sys.addaudithook", &[]) {
        if vm.rt.catch(Exc::Exception) {
            return Ok(Value::NONE);
        }
        return Err(error);
    }
    let hooks = Gc::<list::List>::exact(vm.state(&AUDIT_HOOKS)).expect("audit hook list");
    list::append(&mut vm.rt, hooks, hook)?;
    vm.mark_audit_callbacks();
    Ok(Value::NONE)
}

fn import_module(vm: &mut VmThread, name: &str) -> PyResult<Value> {
    let name = string::from_str(&mut vm.rt, name)?;
    let member = vm.rt.name(objects::Name::DunderName);
    let fromlist = tuple::from_slice(&mut vm.rt, &[member])?;
    vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        fromlist,
        Value::int(0).expect("zero"),
    )
}

fn breakpointhook(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let configured = std::env::var("PYTHONBREAKPOINT").unwrap_or_default();
    if configured == "0" {
        return Ok(Value::NONE);
    }
    let target = if configured.is_empty() {
        "pdb.set_trace"
    } else {
        &configured
    };
    let callable = match target.rsplit_once('.') {
        // A dot in first place names no module (CPython warns without importing).
        Some(("", _)) => None,
        split => {
            let (module, name) = split.unwrap_or(("builtins", target));
            let callable = (|| {
                let module = import_module(vm, module)?;
                let key = string::from_str(&mut vm.rt, name)?;
                attribute::getattr(&mut vm.rt, module, key)
            })();
            match callable {
                Ok(callable) => Some(callable),
                Err(_) if vm.rt.catch(Exc::ImportError) || vm.rt.catch(Exc::AttributeError) => None,
                Err(error) => return Err(error),
            }
        }
    };
    let Some(callable) = callable else {
        let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
        vm.warn(
            category,
            &format!("Ignoring unimportable $PYTHONBREAKPOINT: \"{target}\""),
            1,
        )?;
        return Ok(Value::NONE);
    };
    objects::call::call(&mut vm.rt, callable, args, names)
}

fn exit(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let status = args.first().copied().unwrap_or(Value::NONE);
    // `PyErr_SetObject(PyExc_SystemExit, status)`: a tuple supplies the arguments
    // (`sys.exit((42,))` exits with 42).
    if Gc::<tuple::Tuple>::downcast(status).is_some() {
        return Err(rt.raise(Exc::SystemExit, objects::ErrArg::Args(status)));
    }
    Err(rt.raise(Exc::SystemExit, status))
}
fn getrecursionlimit(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let limit = i64::from(rt.thread().recursion_limit());
    int::from_i64(rt, limit)
}
fn setrecursionlimit(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let limit = c_int(rt, value)?;
    if limit < 1 {
        return Err(rt.raise(
            Exc::ValueError,
            "recursion limit must be greater or equal than 1",
        ));
    }
    let depth = rt.thread().depth;
    if depth >= limit as u32 {
        return Err(rt.raise(Exc::RecursionError, format!("cannot set the recursion limit to {limit} at the recursion depth {depth}: the limit is too low")));
    }
    // SAFETY: native sys functions receive the linked runtime of the executing thread.
    unsafe { VmThread::from_rt(rt) }.set_recursion_limit(limit as u32);
    Ok(Value::NONE)
}
const fn exception(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: called only in a VmThread.
    Ok(unsafe { VmThread::from_rt(rt) }.handled_exception())
}
fn exc_info(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let exception = exception(rt, Value::NONE)?;
    let (class, tb) = if exception.is_none() {
        (Value::NONE, Value::NONE)
    } else {
        let class = rt.type_of(exception).value(rt);
        let tb = traceback::exception_field(rt, exception, objects::Name::Traceback)?;
        (class, tb)
    };
    tuple::from_slice(rt, &[class, exception, tb])
}
fn intern_string(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    if !rt.is_exact(value, BuiltinType::Str) {
        if rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("can't intern {}", rt.type_name(value)),
            ));
        }
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("intern() argument must be str, not {}", rt.type_name(value)),
        ));
    }
    intern::intern(rt, Gc::<Str>::exact(value).expect("str"))
}
fn getdefaultencoding(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "utf-8")
}
fn frame_at(rt: &mut Rt, depth: isize) -> Option<(*mut Value, *const abi::Ins)> {
    // SAFETY: sys native functions receive their enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.python_frames()
        .nth(depth.max(0) as usize)
        .map(|frame| (frame.base, frame.pc))
}
fn getframe(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let depth = if let Some(&arg) = args.first() {
        c_int(rt, arg)?
    } else {
        0
    };
    let (base, pc) = frame_at(rt, depth as isize)
        .ok_or_else(|| rt.raise(Exc::ValueError, "call stack is not deep enough"))?;
    // SAFETY: base and pc identify a live frame and rt belongs to VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    // SAFETY: frame_at obtained this live frame from the interpreter's PythonFrames iterator.
    let frame = unsafe { traceback::live_frame(vm, base, pc) }?;
    audit(vm, "sys._getframe", &[frame])?;
    Ok(frame)
}
fn getframemodulename(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let depth = if let Some(&value) = args.first() {
        c_int(rt, value)?
    } else {
        0
    };
    // SAFETY: sys native functions receive the enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let argument = Value::int(depth as i64).expect("C int fits immediate");
    audit(vm, "sys._getframemodulename", &[argument])?;
    let frame = vm.python_frames().nth(depth.max(0) as usize);
    Ok(frame.map_or(Value::NONE, |frame| {
        function::field_value(&vm.rt, frame.function, function::FunctionField::Module)
    }))
}
fn excepthook(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    // SAFETY: builtin functions are called in a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let value = args[1];
    let base = vm.rt.ty(BuiltinType::BaseException);
    if !objects::mro::is_subtype(vm.rt.type_of(value), base) {
        // CPython's `print_exception_invalid_type`.
        let text = format!(
            "TypeError: print_exception(): Exception expected for value, {} found\n",
            vm.rt.type_name(value)
        );
        traceback::write_to_sys_stderr(vm, &text);
        return Ok(Value::NONE);
    }
    vm::exc::print_exception(vm, value);
    Ok(Value::NONE)
}
fn unraisablehook(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    // SAFETY: sys native functions receive their enclosing interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    if !vm.is_registered_exact(value, &traceback::UNRAISABLE_HOOK_ARGS_TYPE) {
        return Err(vm.rt.raise(
            Exc::TypeError,
            "sys.unraisablehook argument type must be UnraisableHookArgs",
        ));
    }
    let get = |vm: &mut VmThread, name: &'static str| {
        let key = intern::intern_static(&mut vm.rt, name)?;
        attribute::getattr(&mut vm.rt, value, key)
    };
    let exception = get(vm, "exc_value")?;
    let message = get(vm, "err_msg")?;
    let context = get(vm, "object")?;
    traceback::write_default_unraisable(vm, exception, message, context);
    Ok(Value::NONE)
}
pub(crate) fn displayhook(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    if value.is_none() {
        return Ok(Value::NONE);
    }
    // SAFETY: rt belongs to VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let builtins = Gc::<Dict>::exact(vm.builtins()).expect("builtins dict");
    let key = intern::intern_static(&mut vm.rt, "_")?;
    dict::setitem(&mut vm.rt, builtins, key, Value::NONE)?;
    let file = get(&mut vm.rt, "stdout")?
        .ok_or_else(|| vm.rt.raise(Exc::RuntimeError, "lost sys.stdout"))?;
    let text = repr::repr(&mut vm.rt, value)?;
    match io::call_method(&mut vm.rt, file, "write", &[text]) {
        Ok(_) => {}
        Err(_) if vm.rt.catch(Exc::UnicodeEncodeError) => {
            let key = intern::intern_static(&mut vm.rt, "encoding")?;
            let encoding = attribute::getattr(&mut vm.rt, file, key)?;
            let errors = intern::intern_static(&mut vm.rt, "backslashreplace")?;
            let encoded = io::call_method(&mut vm.rt, text, "encode", &[encoding, errors])?;
            let key = intern::intern_static(&mut vm.rt, "buffer")?;
            if let Some(buffer) = attribute::getattr_opt(&mut vm.rt, file, key)? {
                io::call_method(&mut vm.rt, buffer, "write", &[encoded])?;
            } else {
                let decoded = io::call_method(&mut vm.rt, encoded, "decode", &[encoding])?;
                io::call_method(&mut vm.rt, file, "write", &[decoded])?;
            }
        }
        Err(error) => return Err(error),
    }
    let newline = vm.rt.shared().consts.latin1_chars[10];
    io::call_method(&mut vm.rt, file, "write", &[newline])?;
    dict::setitem(&mut vm.rt, builtins, key, value)?;
    Ok(Value::NONE)
}

static VERSION_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("major", Some("Major release number")),
    StructSeqField::named("minor", Some("Minor release number")),
    StructSeqField::named("micro", Some("Patch release number")),
    StructSeqField::named(
        "releaselevel",
        Some("'alpha', 'beta', 'candidate', or 'final'"),
    ),
    StructSeqField::named("serial", Some("Serial release number")),
];
static FLOAT_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("max", Some("DBL_MAX -- maximum representable finite float")),
    StructSeqField::named(
        "max_exp",
        Some("DBL_MAX_EXP -- maximum int e such that radix**(e-1) is representable"),
    ),
    StructSeqField::named(
        "max_10_exp",
        Some("DBL_MAX_10_EXP -- maximum int e such that 10**e is representable"),
    ),
    StructSeqField::named("min", Some("DBL_MIN -- Minimum positive normalized float")),
    StructSeqField::named(
        "min_exp",
        Some("DBL_MIN_EXP -- minimum int e such that radix**(e-1) is a normalized float"),
    ),
    StructSeqField::named(
        "min_10_exp",
        Some("DBL_MIN_10_EXP -- minimum int e such that 10**e is a normalized float"),
    ),
    StructSeqField::named(
        "dig",
        Some(
            "DBL_DIG -- maximum number of decimal digits that can be faithfully represented in a float",
        ),
    ),
    StructSeqField::named("mant_dig", Some("DBL_MANT_DIG -- mantissa digits")),
    StructSeqField::named(
        "epsilon",
        Some("DBL_EPSILON -- Difference between 1 and the next representable float"),
    ),
    StructSeqField::named("radix", Some("FLT_RADIX -- radix of exponent")),
    StructSeqField::named(
        "rounds",
        Some("FLT_ROUNDS -- rounding mode used for arithmetic operations"),
    ),
];
static INT_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("bits_per_digit", Some("size of a digit in bits")),
    StructSeqField::named(
        "sizeof_digit",
        Some("size in bytes of the C type used to represent a digit"),
    ),
    StructSeqField::named(
        "default_max_str_digits",
        Some("maximum string conversion digits limitation"),
    ),
    StructSeqField::named(
        "str_digits_check_threshold",
        Some("minimum positive value for int_max_str_digits"),
    ),
];
static HASH_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("width", Some("width of the type used for hashing, in bits")),
    StructSeqField::named(
        "modulus",
        Some("prime number giving the modulus on which the hash function is based"),
    ),
    StructSeqField::named(
        "inf",
        Some("value to be used for hash of a positive infinity"),
    ),
    StructSeqField::named("nan", Some("value to be used for hash of a nan")),
    StructSeqField::named(
        "imag",
        Some("multiplier used for the imaginary part of a complex number"),
    ),
    StructSeqField::named(
        "algorithm",
        Some("name of the algorithm for hashing of str, bytes and memoryviews"),
    ),
    StructSeqField::named("hash_bits", Some("internal output size of hash algorithm")),
    StructSeqField::named("seed_bits", Some("seed size of hash algorithm")),
    StructSeqField::named("cutoff", Some("small string optimization cutoff")),
];
static FLAGS_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("debug", Some("-d")),
    StructSeqField::named("inspect", Some("-i")),
    StructSeqField::named("interactive", Some("-i")),
    StructSeqField::named("optimize", Some("-O or -OO")),
    StructSeqField::named("dont_write_bytecode", Some("-B")),
    StructSeqField::named("no_user_site", Some("-s")),
    StructSeqField::named("no_site", Some("-S")),
    StructSeqField::named("ignore_environment", Some("-E")),
    StructSeqField::named("verbose", Some("-v")),
    StructSeqField::named("bytes_warning", Some("-b")),
    StructSeqField::named("quiet", Some("-q")),
    StructSeqField::named("hash_randomization", Some("-R")),
    StructSeqField::named("isolated", Some("-I")),
    StructSeqField::named("dev_mode", Some("-X dev")),
    StructSeqField::named("utf8_mode", Some("-X utf8")),
    StructSeqField::named("warn_default_encoding", Some("-X warn_default_encoding")),
    StructSeqField::named("safe_path", Some("-P")),
    StructSeqField::named("int_max_str_digits", Some("-X int_max_str_digits")),
    StructSeqField::named("gil", Some("-X gil")),
    StructSeqField::named("thread_inherit_context", Some("-X thread_inherit_context")),
    StructSeqField::named("context_aware_warnings", Some("-X context_aware_warnings")),
    StructSeqField::named("lazy_imports", Some("-X lazy_imports")),
];
static THREAD_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("name", Some("name of the thread implementation")),
    StructSeqField::named("lock", Some("name of the lock implementation")),
    StructSeqField::named("version", Some("name and version of the thread library")),
];
static VERSION_SPEC: StructSeqSpec = StructSeqSpec {
    name: "version_info",
    module: "sys",
    doc: Some("sys.version_info\n\nVersion information as a named tuple."),
    fields: VERSION_FIELDS,
    n_in_sequence: 5,
    constructible: false,
};
static FLOAT_SPEC: StructSeqSpec = StructSeqSpec {
    name: "float_info",
    module: "sys",
    doc: Some(
        "sys.float_info\n\nA named tuple holding information about the float type. It contains low level\ninformation about the precision and internal representation. Please study\nyour system's :file:`float.h` for more information.",
    ),
    fields: FLOAT_FIELDS,
    n_in_sequence: 11,
    constructible: true,
};
static INT_SPEC: StructSeqSpec = StructSeqSpec {
    name: "int_info",
    module: "sys",
    doc: Some(
        "sys.int_info\n\nA named tuple that holds information about Python's\ninternal representation of integers.  The attributes are read only.",
    ),
    fields: INT_FIELDS,
    n_in_sequence: 4,
    constructible: true,
};
static HASH_SPEC: StructSeqSpec = StructSeqSpec {
    name: "hash_info",
    module: "sys",
    doc: Some(
        "hash_info\n\nA named tuple providing parameters used for computing\nhashes. The attributes are read only.",
    ),
    fields: HASH_FIELDS,
    n_in_sequence: 9,
    constructible: true,
};
static FLAGS_SPEC: StructSeqSpec = StructSeqSpec {
    name: "flags",
    module: "sys",
    doc: Some("sys.flags\n\nFlags provided through command line arguments or environment vars."),
    fields: FLAGS_FIELDS,
    n_in_sequence: 18,
    constructible: false,
};
static ASYNCGEN_HOOK_FIELDS: &[StructSeqField] = &[
    StructSeqField::named("firstiter", Some("Hook to intercept first iteration")),
    StructSeqField::named("finalizer", Some("Hook to intercept finalization")),
];
static ASYNCGEN_HOOK_SPEC: StructSeqSpec = StructSeqSpec {
    name: "asyncgen_hooks",
    module: "builtins",
    doc: Some(
        "asyncgen_hooks\n\nA named tuple providing information about asynchronous\ngenerators hooks.  The attributes are read only.",
    ),
    fields: ASYNCGEN_HOOK_FIELDS,
    n_in_sequence: 2,
    constructible: true,
};
static THREAD_SPEC: StructSeqSpec = StructSeqSpec {
    name: "thread_info",
    module: "sys",
    doc: Some(
        "sys.thread_info\n\nA named tuple holding information about the thread implementation.",
    ),
    fields: THREAD_FIELDS,
    n_in_sequence: 3,
    constructible: true,
};

fn info(
    vm: &mut VmThread,
    sys: Value,
    spec: &'static StructSeqSpec,
    key: &'static TypeKey,
    values: &[Value],
) -> PyResult<Value> {
    let ty = structseq::new_type(&mut vm.rt, spec)?;
    vm.register_type(key, ty);
    let value = structseq::new(&mut vm.rt, ty, values)?;
    modules::add(vm, sys, spec.name, value)?;
    Ok(value)
}

/// Refreshes `sys.builtin_module_names` after all lazy native initializers are registered.
pub fn refresh_builtin_module_names(vm: &mut VmThread) -> PyResult<()> {
    let mut names = vm::import::native_module_names(vm);
    // These native modules are populated eagerly by the builtins installation sequence.
    names.extend(["_io", "_typing", "_types"]);
    names.sort_unstable();
    names.dedup();
    let items = list::from_slice(&mut vm.rt, &[])?;
    let target = Gc::<list::List>::exact(items).expect("name list");
    for name in names {
        let name = intern::intern_static(&mut vm.rt, name)?;
        list::append(&mut vm.rt, target, name)?;
    }
    let tuple_type = vm.rt.ty(BuiltinType::Tuple).value(&vm.rt);
    let names = objects::call::call(&mut vm.rt, tuple_type, &[items], Value::NONE)?;
    let sys = vm.sys_module();
    modules::add(vm, sys, "builtin_module_names", names)
}

// The standard library inventory is versioned with the reference Lib tree. Like CPython,
// it includes modules unavailable on the current OS; it is not an availability promise.
const STDLIB_MODULE_NAMES: &str = "
__future__ _abc _aix_support _android_support _apple_support _ast _ast_unparse
_asyncio _bisect _blake2 _bz2 _codecs _codecs_cn _codecs_hk _codecs_iso2022
_codecs_jp _codecs_kr _codecs_tw _collections _collections_abc _colorize
_compat_pickle _contextvars _csv _ctypes _curses _curses_panel _datetime _dbm
_decimal _elementtree _frozen_importlib _frozen_importlib_external _functools
_gdbm _hashlib _heapq _hmac _imp _interpchannels _interpqueues _interpreters _io
_ios_support _json _locale _lsprof _lzma _markupbase _math_integer _md5
_multibytecodec _multiprocessing _opcode _opcode_metadata _operator _osx_support
_overlapped _pickle _posixshmem _posixsubprocess _py_abc _py_warnings
_pydatetime _pydecimal _pyio _pylong _pyrepl _queue _random _remote_debugging
_scproxy _sha1 _sha2 _sha3 _signal _sitebuiltins _socket _sqlite3 _sre _ssl
_stat _statistics _string _strptime _struct _suggestions _symtable _sysconfig
_thread _threading_local _tkinter _tokenize _tracemalloc _types _typing _uuid
_warnings _weakref _weakrefset _winapi _wmi _zoneinfo _zstd abc annotationlib
antigravity argparse array ast asyncio atexit base64 bdb binascii bisect
builtins bz2 cProfile calendar cmath cmd code codecs codeop collections colorsys
compileall compression concurrent configparser contextlib contextvars copy
copyreg csv ctypes curses dataclasses datetime dbm decimal difflib dis doctest
email encodings ensurepip enum errno faulthandler fcntl filecmp fileinput
fnmatch fractions ftplib functools gc genericpath getopt getpass gettext glob
graphlib grp gzip hashlib heapq hmac html http idlelib imaplib importlib inspect
io ipaddress itertools json keyword linecache locale logging lzma mailbox
marshal math mimetypes mmap modulefinder msvcrt multiprocessing netrc nt ntpath
nturl2path numbers opcode operator optparse os pathlib pdb pickle pickletools
pkgutil platform plistlib poplib posix posixpath pprint profile profiling pstats
pty pwd py_compile pyclbr pydoc pydoc_data pyexpat queue quopri random re
readline reprlib resource rlcompleter runpy sched secrets select selectors
shelve shlex shutil signal site smtplib socket socketserver sqlite3 ssl stat
statistics string stringprep struct subprocess symtable sys sysconfig syslog
tabnanny tarfile tempfile termios textwrap this threading time timeit tkinter
token tokenize tomllib trace traceback tracemalloc tty turtle turtledemo types
typing unicodedata unittest urllib uuid venv warnings wave weakref webbrowser
winreg winsound wsgiref xml xmlrpc zipapp zipfile zipimport zlib zoneinfo
";

fn os_string(rt: &mut Rt, value: &std::ffi::OsStr) -> PyResult<Value> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let encoding = intern::intern_static(rt, "utf-8")?;
        let errors = intern::intern_static(rt, "surrogateescape")?;
        objects::bytes::decode_builtin(rt, value.as_bytes(), encoding, errors)
    }
    #[cfg(not(unix))]
    {
        string::from_str(rt, &value.to_string_lossy())
    }
}

fn add_text(vm: &mut VmThread, sys: Value, name: &'static str, text: &str) -> PyResult<()> {
    let text = string::from_str(&mut vm.rt, text)?;
    modules::add(vm, sys, name, text)
}

/// `sys.monitoring`: the namespace module with `events`, a `types.SimpleNamespace` of the
/// event bits in CPython's order, `NO_EVENTS` last.
fn install_monitoring(vm: &mut VmThread, sys: Value) -> PyResult<()> {
    let class = namespace_type(&mut vm.rt);
    let events = namespace_alloc(&mut vm.rt, class)?;
    for (index, name) in vm::monitoring::EVENT_NAMES.iter().enumerate() {
        let key = intern::intern_static(&mut vm.rt, name)?;
        let bit = Value::int(1 << index).expect("event bits fit an int");
        attribute::setattr(&mut vm.rt, events, key, bit)?;
    }
    let key = intern::intern_static(&mut vm.rt, "NO_EVENTS")?;
    attribute::setattr(&mut vm.rt, events, key, Value::int(0).expect("zero"))?;
    let monitoring = vm::monitoring::new_module(vm, events)?;
    modules::add(vm, sys, "monitoring", monitoring)
}

fn install_environment(vm: &mut VmThread, sys: Value) -> PyResult<()> {
    for name in ["meta_path", "path_hooks"] {
        let value = list::from_slice(&mut vm.rt, &[])?;
        modules::add(vm, sys, name, value)?;
    }
    let importer_cache = dict::new(&mut vm.rt)?;
    modules::add(vm, sys, "path_importer_cache", importer_cache)?;
    let xoptions = vm::program::xoptions(vm)?;
    modules::add(vm, sys, "_xoptions", xoptions)?;
    for name in ["pycache_prefix", "_home"] {
        modules::add(vm, sys, name, Value::NONE)?;
    }
    modules::add(vm, sys, "dont_write_bytecode", Value::TRUE)?;
    modules::add(
        vm,
        sys,
        "api_version",
        Value::int(1013).expect("API version"),
    )?;
    for (name, text) in [
        ("abiflags", ""),
        ("_framework", ""),
        ("float_repr_style", "short"),
    ] {
        add_text(vm, sys, name, text)?;
    }
    add_text(
        vm,
        sys,
        "copyright",
        "Copyright (c) 2001 Python Software Foundation.\nAll Rights Reserved.\n\nCopyright (c) 2000 BeOpen.com.\nAll Rights Reserved.\n\nCopyright (c) 1995-2001 Corporation for National Research Initiatives.\nAll Rights Reserved.\n\nCopyright (c) 1991-1995 Stichting Mathematisch Centrum, Amsterdam.\nAll Rights Reserved.",
    )?;
    install_location(vm, sys)?;
    let implementation = intern::intern_static(&mut vm.rt, "x2")?;
    let empty = vm.rt.shared().consts.empty_str;
    let git = tuple::from_slice(&mut vm.rt, &[implementation, empty, empty])?;
    modules::add(vm, sys, "_git", git)?;
    let names = list::from_slice(&mut vm.rt, &[])?;
    let name_list = Gc::<list::List>::exact(names).expect("stdlib names");
    for name in STDLIB_MODULE_NAMES.split_ascii_whitespace() {
        let name = intern::intern_static(&mut vm.rt, name)?;
        list::append(&mut vm.rt, name_list, name)?;
    }
    let frozen = vm.rt.ty(BuiltinType::FrozenSet).value(&vm.rt);
    let names = objects::call::call(&mut vm.rt, frozen, &[names], Value::NONE)?;
    modules::add(vm, sys, "stdlib_module_names", names)
}

/// The installation's location: `sys.prefix`, `exec_prefix`, `base_prefix`,
/// `base_exec_prefix`, `platlibdir` and `_stdlib_dir` from the standard library's directory,
/// `sys.executable` and `_base_executable`, and `sys.orig_argv`.
fn install_location(vm: &mut VmThread, sys: Value) -> PyResult<()> {
    let stdlib = vm::import::default_stdlib_path();
    let stdlib = stdlib
        .canonicalize()
        .unwrap_or_else(|_| stdlib.to_path_buf());
    let prefix = stdlib
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap_or_else(|| std::path::Path::new(""));
    let prefix = os_string(&mut vm.rt, prefix.as_os_str())?;
    for name in ["prefix", "exec_prefix", "base_prefix", "base_exec_prefix"] {
        modules::add(vm, sys, name, prefix)?;
    }
    let library_dir = stdlib
        .parent()
        .and_then(std::path::Path::file_name)
        .unwrap_or_else(|| std::ffi::OsStr::new("lib"));
    let library_dir = os_string(&mut vm.rt, library_dir)?;
    modules::add(vm, sys, "platlibdir", library_dir)?;
    let stdlib = os_string(&mut vm.rt, stdlib.as_os_str())?;
    modules::add(vm, sys, "_stdlib_dir", stdlib)?;
    #[cfg(target_os = "emscripten")]
    let executable = vm.rt.shared().consts.empty_str;
    #[cfg(not(target_os = "emscripten"))]
    let executable = {
        let path = std::env::current_exe()
            .map_err(|error| vm.rt.raise(Exc::OSError, error.to_string()))?;
        os_string(&mut vm.rt, path.as_os_str())?
    };
    modules::add(vm, sys, "executable", executable)?;
    modules::add(vm, sys, "_base_executable", executable)?;
    install_orig_argv(vm, sys)
}

/// `sys.orig_argv`: the process's arguments.
fn install_orig_argv(vm: &mut VmThread, sys: Value) -> PyResult<()> {
    let arguments = list::from_slice(&mut vm.rt, &[])?;
    let argument_list = Gc::<list::List>::exact(arguments).expect("argument list");
    // A start-up built for a heap image holds no arguments (as `sys.argv`).
    if !vm::image::capturing() {
        for argument in std::env::args_os() {
            let text = os_string(&mut vm.rt, &argument)?;
            list::append(&mut vm.rt, argument_list, text)?;
        }
    }
    modules::add(vm, sys, "orig_argv", arguments)
}

fn namespace_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<objects::Type>::downcast(class).expect("namespace __new__ class");
    namespace_alloc(rt, class)
}

fn namespace_alloc(rt: &mut Rt, class: Gc<objects::Type>) -> PyResult<Value> {
    let value = instance::new(rt, class)?;
    let namespace = dict::new(rt)?;
    rt.fields(value)
        .expect("namespace fields")
        .set(rt, 0, namespace);
    Ok(value)
}

fn namespace_keywords(rt: &mut Rt, target: Gc<Dict>, args: &[Value], names: Value) -> PyResult<()> {
    if let Some(names) = Gc::<tuple::Tuple>::downcast(names) {
        let count = tuple::len(names);
        let positional = args.len() - count;
        for index in 0..count {
            dict::setitem(
                rt,
                target,
                tuple::item(names, index),
                args[positional + index],
            )?;
        }
    }
    Ok(())
}

fn namespace_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional > 1 {
        let name =
            Gc::<Str>::downcast(rt.type_of(this).qualname.get()).expect("namespace class name");
        return Err(rt.raise(
            Exc::TypeError,
            format!("{} expected at most 1 argument, got {positional}", *name),
        ));
    }
    let namespace = namespace_dict(rt, this)?;
    let target = Gc::<Dict>::exact(namespace).expect("namespace dictionary");
    if positional == 1 {
        let source = if args[0].is_dict() {
            args[0]
        } else {
            let class = rt.ty(BuiltinType::Dict).value(rt);
            objects::call::call(rt, class, &[args[0]], Value::NONE)?
        };
        let dictionary = Gc::<Dict>::exact(source).expect("dict conversion");
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(dictionary, &mut cursor) {
            if !rt.has_type_flags(key, TypeFlags::STR_SUBCLASS) {
                return Err(rt.raise(Exc::TypeError, "keywords must be strings"));
            }
        }
        dict::update_mapping(rt, target, source)?;
    }
    namespace_keywords(rt, target, args, names)?;
    Ok(Value::NONE)
}

fn namespace_type(rt: &mut Rt) -> Gc<objects::Type> {
    // SAFETY: namespace methods receive their enclosing interpreter's runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(&NAMESPACE_TYPE)
        .expect("namespace type installed")
}

fn namespace_compare(
    rt: &mut Rt,
    this: Value,
    other: Value,
    op: objects::RichOp,
) -> PyResult<Value> {
    let base = namespace_type(rt);
    // CPython 3.15 compares the namespaces for `==` and `!=` only.
    if !matches!(op, objects::RichOp::Eq | objects::RichOp::Ne)
        || !objects::mro::is_subtype(rt.type_of(other), base)
    {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let left = namespace_dict(rt, this)?;
    let right = namespace_dict(rt, other)?;
    objects::compare::rich_compare(rt, left, right, op)
}

macro_rules! namespace_comparisons {
    ($($function:ident => $op:ident),* $(,)?) => {
        $(fn $function(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            namespace_compare(rt, this, other, objects::RichOp::$op)
        })*
    };
}
namespace_comparisons!(
    namespace_eq => Eq,
    namespace_ne => Ne,
    namespace_lt => Lt,
    namespace_le => Le,
    namespace_gt => Gt,
    namespace_ge => Ge,
);

fn namespace_reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let namespace = namespace_dict(rt, this)?;
    let empty = rt.shared().consts.empty_tuple;
    tuple::from_slice(rt, &[class, empty, namespace])
}

fn namespace_replace(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if args.len() != keywords {
        return Err(rt.raise(
            Exc::TypeError,
            "__replace__() takes no positional arguments",
        ));
    }
    let class = rt.type_of(this).value(rt);
    let result = objects::call::call(rt, class, &[], Value::NONE)?;
    let base = namespace_type(rt);
    if !objects::mro::is_subtype(rt.type_of(result), base) {
        let (own, returned) = (rt.type_of(this), rt.type_of(result));
        let expected = objects::typeops::fully_qualified_name(rt, base)?;
        let own = objects::typeops::fully_qualified_name(rt, own)?;
        let returned = objects::typeops::fully_qualified_name(rt, returned)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("expect {expected} type, but {own}() returned '{returned}' object"),
        ));
    }
    let source = namespace_dict(rt, this)?;
    let namespace = namespace_dict(rt, result)?;
    let target = Gc::<Dict>::exact(namespace).expect("namespace dictionary");
    dict::update_mapping(rt, target, source)?;
    namespace_keywords(rt, target, args, names)?;
    Ok(result)
}

fn namespace_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let fields = rt.fields(this).expect("namespace");
    let namespace = fields.get(0);
    if namespace.is_unbound() {
        let namespace = dict::new(rt)?;
        fields.set(rt, 0, namespace);
        Ok(namespace)
    } else {
        Ok(namespace)
    }
}
fn namespace_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let base = namespace_type(rt);
    let label = if rt.type_of(this) == base {
        "namespace".to_owned()
    } else {
        rt.type_name(this).to_string()
    };
    let result = rt.repr_guard(this, |rt| {
        let namespace = namespace_dict(rt, this)?;
        let dictionary = Gc::<Dict>::exact(namespace).expect("namespace dictionary");
        let keys = list::from_slice(rt, &[])?;
        let key_list = Gc::<list::List>::exact(keys).expect("snapshot list");
        let mut cursor = 0;
        while let Some((key, _)) = dict::next_item(dictionary, &mut cursor) {
            list::append(rt, key_list, key)?;
        }
        let parts = list::from_slice(rt, &[])?;
        let output = Gc::<list::List>::exact(parts).expect("repr parts");
        let prefix = string::from_str(rt, &format!("{label}("))?;
        list::append(rt, output, prefix)?;
        let separator = intern::intern_static(rt, ", ")?;
        let equal = rt.shared().consts.latin1_chars[61];
        let mut first = true;
        for index in 0..list::len(key_list) {
            let key = list::item_at(key_list, index).expect("snapshot key");
            let Some(_) = Gc::<Str>::downcast(key).filter(|name| string::len(*name) != 0) else {
                continue;
            };
            let Some(value) = dict::lookup(rt, dictionary, key)? else {
                continue;
            };
            let value = repr::repr(rt, value)?;
            if !first {
                list::append(rt, output, separator)?;
            }
            first = false;
            list::append(rt, output, key)?;
            list::append(rt, output, equal)?;
            list::append(rt, output, value)?;
        }
        let closing = rt.shared().consts.latin1_chars[41];
        list::append(rt, output, closing)?;
        let empty = rt.shared().consts.empty_str;
        io::call_method(rt, empty, "join", &[parts])
    })?;
    match result {
        Some(value) => Ok(value),
        None => string::from_str(rt, &format!("{label}(...)")),
    }
}
fn install_info(vm: &mut VmThread, sys: Value) -> PyResult<()> {
    let n = |v| Value::int(v).expect("metadata int");
    let final_ = string::from_str(&mut vm.rt, "final")?;
    let version = info(
        vm,
        sys,
        &VERSION_SPEC,
        &VERSION_INFO_TYPE,
        &[n(3), n(15), n(2), final_, n(0)],
    )?;
    info(
        vm,
        sys,
        &FLOAT_SPEC,
        &FLOAT_INFO_TYPE,
        &[
            Value::from_f64(f64::MAX),
            n(1024),
            n(308),
            Value::from_f64(f64::MIN_POSITIVE),
            n(-1021),
            n(-307),
            n(15),
            n(53),
            Value::from_f64(f64::EPSILON),
            n(2),
            n(1),
        ],
    )?;
    info(
        vm,
        sys,
        &INT_SPEC,
        &INT_INFO_TYPE,
        &[n(30), n(4), n(4300), n(640)],
    )?;
    let algorithm = string::from_str(&mut vm.rt, "siphash13")?;
    let modulus = int::from_i64(&mut vm.rt, (1_i64 << 61) - 1)?;
    info(
        vm,
        sys,
        &HASH_SPEC,
        &HASH_INFO_TYPE,
        &[
            n(64),
            modulus,
            n(314159),
            n(0),
            n(1000003),
            algorithm,
            n(64),
            n(128),
            n(0),
        ],
    )?;
    let hash_randomization = n(i64::from(vm.config().hash_seed != Some(0)));
    let bytes_warning = n(i64::from(vm.rt.bytes_warning()));
    let flags = vm::program::flags(vm);
    let max_str_digits = n(vm.rt.shared().int_max_str_digits as i64);
    let flag = |on: bool| n(i64::from(on));
    info(
        vm,
        sys,
        &FLAGS_SPEC,
        &FLAGS_TYPE,
        &[
            flag(flags.debug),
            flag(flags.inspect),
            flag(flags.interactive),
            n(i64::from(flags.optimize)),
            flag(flags.dont_write_bytecode),
            flag(flags.no_user_site),
            flag(flags.no_site),
            flag(flags.ignore_environment),
            n(i64::from(flags.verbose)),
            bytes_warning,
            flag(flags.quiet),
            hash_randomization,
            flag(flags.isolated),
            Value::from_bool(flags.dev_mode),
            flag(flags.utf8_mode),
            flag(flags.warn_default_encoding),
            Value::from_bool(flags.safe_path),
            max_str_digits,
            n(1),
            n(0),
            n(0),
            n(if flags.lazy_imports { 1 } else { -1 }),
        ],
    )?;
    let hook_type = structseq::new_type(&mut vm.rt, &ASYNCGEN_HOOK_SPEC)?;
    vm.register_type(&ASYNCGEN_HOOKS_TYPE, hook_type);
    let thread_name = intern::intern_static(&mut vm.rt, "pthread")?;
    let lock_name = intern::intern_static(&mut vm.rt, "pymutex")?;
    info(
        vm,
        sys,
        &THREAD_SPEC,
        &THREAD_INFO_TYPE,
        &[thread_name, lock_name, Value::NONE],
    )?;
    let base = vm.rt.ty(BuiltinType::Object);
    let mut layout = instance::layout(1);
    layout.dict_field = 0;
    let namespace_type = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "SimpleNamespace",
            module: "types",
            doc: Some(
                "SimpleNamespace(mapping_or_iterable=(), /, **kwargs)\n--\n\nA simple attribute-based namespace.",
            ),
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: NAMESPACE_METHODS,
        },
        &[base],
    )?;
    vm.register_type(&NAMESPACE_TYPE, namespace_type);
    let implementation = namespace_alloc(&mut vm.rt, namespace_type)?;
    let name_key = intern::intern_static(&mut vm.rt, "name")?;
    let name = string::from_str(&mut vm.rt, "x2")?;
    attribute::setattr(&mut vm.rt, implementation, name_key, name)?;
    // importlib's `.pyc` files hold marshalled x2 code (ADR 0079).
    let cache_key = intern::intern_static(&mut vm.rt, "cache_tag")?;
    let cache_tag = string::from_str(&mut vm.rt, vm::source::CACHE_TAG)?;
    attribute::setattr(&mut vm.rt, implementation, cache_key, cache_tag)?;
    #[cfg(not(target_os = "emscripten"))]
    let multiarch = capi::dynload::MULTIARCH;
    #[cfg(target_os = "emscripten")]
    let multiarch = "wasm32-emscripten";
    let key = intern::intern_static(&mut vm.rt, "_multiarch")?;
    let text = string::from_str(&mut vm.rt, multiarch)?;
    attribute::setattr(&mut vm.rt, implementation, key, text)?;
    for (name, value) in [
        ("version", version),
        ("hexversion", n(0x030f02f0)),
        ("supports_isolated_interpreters", Value::FALSE),
    ] {
        let key = intern::intern_static(&mut vm.rt, name)?;
        attribute::setattr(&mut vm.rt, implementation, key, value)?;
    }
    modules::add(vm, sys, "implementation", implementation)?;
    let abi_info = namespace_alloc(&mut vm.rt, namespace_type)?;
    let byteorder = intern::intern_static(
        &mut vm.rt,
        if cfg!(target_endian = "little") {
            "little"
        } else {
            "big"
        },
    )?;
    for (name, value) in [
        ("pointer_bits", n(i64::from(usize::BITS))),
        ("free_threaded", Value::FALSE),
        ("debug", Value::FALSE),
        ("byteorder", byteorder),
    ] {
        let key = intern::intern_static(&mut vm.rt, name)?;
        attribute::setattr(&mut vm.rt, abi_info, key, value)?;
    }
    modules::add(vm, sys, "abi_info", abi_info)
}
