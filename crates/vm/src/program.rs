//! Running a program (`x2 FILE.py`): compile the file, run it as `__main__`, and report an
//! uncaught exception as CPython does (`corpus/README.md`, "How programs are run").
//!
//! - [`crate::source::compile_file`] decodes through the runtime codec registry, parses,
//!   analyzes and compiles (the compiler verifies every code unit in debug builds). A
//!   rejected source becomes a Python exception and follows the same uncaught-exception
//!   path, including `sys.excepthook`, as an exception raised by the module body.
//! - `__main__` is a new module whose namespace holds `__name__`, `__doc__`,
//!   `__package__`, `__loader__`, `__spec__` (all `None` but the name), `__file__`,
//!   `__cached__ = None` and `__builtins__`; it is entered in `sys.modules` when that exists.
//!   Its code runs as a function over that namespace ([`call::run_with_locals`]).
//! - An uncaught `SystemExit` exits with its code: `None` → 0, an int → that int (the OS keeps
//!   the low 8 bits), anything else → printed to stderr, status 1. Any other uncaught
//!   exception is CPython's `_PyErr_PrintEx`: `sys.last_exc`, `last_type`, `last_value` and
//!   `last_traceback` are set on the canonical `sys` module, then `sys.excepthook(type,
//!   value, traceback)` reports it (its default prints [`traceback::format_exception`] to
//!   stderr), status 1.
//!   An unreadable file reports `can't open file` with status 2.
//! - The script's name everywhere (`__file__`, the code's filename in tracebacks and syntax
//!   errors, the `can't open file` message) is [`main_path`]: CPython 3.9+'s absolute form.

use std::env;
use std::fs;
use std::io::{self, Write};

use abi::Value;
use compiler::CodeUnit;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Rt, attribute, intern, mro, repr, string,
};

use crate::state::VmThread;
use crate::{call, function, module, traceback};

/// Runs the program in `path` on `vm` and returns the process exit status.
///
/// On every exit path the order is (CPython's `Py_FinalizeEx` as far as observable, probed
/// on 3.14.6): the module runs; Rust's stdout/stderr are flushed (`flush_io`); an uncaught
/// exception is reported (`SystemExit` decides the status); the exit hooks run
/// ([`VmThread::at_exit`]: `atexit` callbacks); `sys.is_finalizing()` becomes true; the
/// finalizers due at exit run ([`VmThread::finalize_at_exit`]: a collection and its queues,
/// then every registered object: `__del__`, file finalizers, suspended generators' cleanup,
/// never-awaited coroutine warnings; they may still print); the standard streams are flushed,
/// last ([`VmThread::flush_std_streams`]: the I/O layer's flush hook); the `--cache-stats`
/// report and the `--gc-stats` line are printed. Nothing after the script changes the status.
pub fn run_file(vm: &mut VmThread, path: &str) -> u8 {
    let status = run_script(vm, path);
    vm.run_exit_hooks();
    vm.set_finalizing();
    vm.finalize_at_exit();
    vm.flush_std_streams();
    vm.print_cache_stats();
    vm.print_gc_stats();
    status
}

/// [`run_file`] up to the exit hooks.
fn run_script(vm: &mut VmThread, path: &str) -> u8 {
    let path = &main_path(path);
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(error) => {
            let errno = error.raw_os_error().unwrap_or(0);
            let reason = error.to_string();
            let reason = reason.split(" (os error").next().unwrap_or(&reason);
            eprintln!("x2: can't open file '{path}': [Errno {errno}] {reason}");
            return 2;
        }
    };
    let unit = match crate::source::compile_file(vm, &raw, path, &compiler::Options::default()) {
        Ok(unit) => unit,
        Err(_) => return uncaught(vm),
    };
    let outcome = run_main(vm, &unit, path);
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();
    match outcome {
        Ok(()) => 0,
        Err(_) => uncaught(vm),
    }
}

/// The name a script given on the command line runs under.
///
/// CPython 3.9+ (`_Py_abspath` on `sys.argv[0]`'s file): an absolute path stays exactly as
/// given; a relative one is appended to the current directory as `getcwd()` reports it (the
/// physical path, e.g. `/private/tmp/…` for a shell in `/tmp` on macOS) with one `/`, without
/// normalising `.`, `..` or repeated slashes and without resolving symlinks in the script's
/// own path (`./sub/../s.py` in `/private/tmp/p` → `/private/tmp/p/./sub/../s.py`). If the
/// current directory cannot be read the path stays as given. `sys.argv[0]` keeps the path as
/// typed; `sys.path[0]` is the `realpath` of this path's directory.
pub fn main_path(path: &str) -> String {
    if path.starts_with('/') {
        return path.to_owned();
    }
    env::current_dir().map_or_else(
        |_| path.to_owned(),
        |cwd| format!("{}/{path}", cwd.display()),
    )
}

/// Creates `__main__` and runs `unit` in it.
fn run_main(vm: &mut VmThread, unit: &CodeUnit, path: &str) -> PyResult<()> {
    let code = vm.load_code(unit)?;
    let rt = &mut vm.rt;
    let name = intern::intern_static(rt, "__main__")?;
    let main = module::new(rt, name)?;
    let namespace = module::namespace(main);
    let file = string::from_str(rt, path)?;
    let file_key = rt.name(Name::File);
    dict::setitem(rt, namespace, file_key, file)?;
    let cached_key = intern::intern_static(rt, "__cached__")?;
    dict::setitem(rt, namespace, cached_key, Value::NONE)?;
    let builtins = if vm.builtins().is_dict() {
        vm.builtins()
    } else {
        dict::new(&mut vm.rt)?
    };
    let rt = &mut vm.rt;
    let builtins_key = rt.name(Name::Builtins);
    dict::setitem(rt, namespace, builtins_key, builtins)?;
    if let Some(modules) = Gc::<Dict>::exact(vm.modules()) {
        let rt = &mut vm.rt;
        let main_value = main.value(rt);
        dict::setitem(rt, modules, name, main_value)?;
    }
    let globals = namespace.value(&vm.rt);
    let function = function::new(vm, code, globals, builtins)?;
    // CPython's `run_mod` raises the `exec` audit event for the main module's code.
    let code_value = code.value(&vm.rt);
    vm.audit("exec", &[code_value])?;
    call::run_with_locals(vm, function, globals).map(drop)
}

/// Reports the pending uncaught exception and returns the exit status (CPython's
/// `_PyErr_PrintEx`, probed on 3.14.6).
///
/// `SystemExit` exits without touching `sys`. Before the hook runs, the audit event
/// `sys.excepthook` is raised with `(hook or None, type, value, traceback)`; an audit hook
/// raising `RuntimeError` silences the report, any other error is reported as unraisable
/// (`Exception ignored in audit hook`) and the report continues.
///
/// Anything else first becomes `sys.last_exc`
/// (with `last_type`, `last_value`, `last_traceback`), then goes to `sys.excepthook(type,
/// value, traceback)`: missing → `sys.excepthook is missing` and the traceback; the default
/// `sys.__excepthook__` → the traceback directly; a hook that raises `SystemExit` → that exit
/// status; a hook that raises anything else (including a non-callable hook's `TypeError`) →
/// `Error in sys.excepthook:`, its error, a blank line, `Original exception was:` and the
/// original. Without a `sys` module the traceback is printed directly.
fn uncaught(vm: &mut VmThread) -> u8 {
    let exception = vm.rt.take_exception();
    if is_system_exit(&vm.rt, exception) {
        return system_exit(vm, exception);
    }
    let sys = vm.sys_module();
    if sys.is_none() {
        eprint!("{}", traceback::format_exception(vm, exception));
        return 1;
    }
    let exception_type = vm.rt.type_of(exception).value(&vm.rt);
    let exception_traceback = traceback::exception_field(&mut vm.rt, exception, Name::Traceback)
        .unwrap_or_else(|_| {
            vm.rt.clear_exception();
            Value::NONE
        });
    for (name, value) in [
        ("last_exc", exception),
        ("last_type", exception_type),
        ("last_value", exception),
        ("last_traceback", exception_traceback),
    ] {
        set_sys_attribute(vm, sys, name, value);
    }
    let hook = sys_attribute(vm, sys, "excepthook");
    let audit_args = [
        hook.unwrap_or(Value::NONE),
        exception_type,
        exception,
        exception_traceback,
    ];
    if vm.audit("sys.excepthook", &audit_args).is_err() {
        if vm.rt.catch(Exc::RuntimeError) {
            return 1;
        }
        traceback::write_unraisable_message(vm, Value::NONE, "Exception ignored in audit hook");
    }
    let Some(hook) = hook else {
        eprint!(
            "sys.excepthook is missing\n{}",
            traceback::format_exception(vm, exception)
        );
        return 1;
    };
    if Some(hook) == sys_attribute(vm, sys, "__excepthook__") {
        eprint!("{}", traceback::format_exception(vm, exception));
        return 1;
    }
    let args = [exception_type, exception, exception_traceback];
    if call::call_value(vm, hook, &args, Value::NONE).is_ok() {
        return 1;
    }
    let failure = vm.rt.take_exception();
    if is_system_exit(&vm.rt, failure) {
        return system_exit(vm, failure);
    }
    let failure_text = traceback::format_exception(vm, failure);
    let original_text = traceback::format_exception(vm, exception);
    eprint!("Error in sys.excepthook:\n{failure_text}\nOriginal exception was:\n{original_text}");
    1
}

/// True when `exception` is a `SystemExit`.
fn is_system_exit(rt: &Rt, exception: Value) -> bool {
    mro::is_subtype(rt.type_of(exception), rt.ty(BuiltinType::SystemExit))
}

/// `getattr(sys, name)`, `None` when missing (lookup errors are dropped).
fn sys_attribute(vm: &mut VmThread, sys: Value, name: &'static str) -> Option<Value> {
    let rt = &mut vm.rt;
    let found = intern::intern_static(rt, name)
        .and_then(|key| attribute::getattr_opt(rt, sys, key))
        .ok()
        .flatten();
    rt.clear_exception();
    found
}

/// `setattr(sys, name, value)`, errors dropped.
fn set_sys_attribute(vm: &mut VmThread, sys: Value, name: &'static str, value: Value) {
    let rt = &mut vm.rt;
    let stored =
        intern::intern_static(rt, name).and_then(|key| attribute::setattr(rt, sys, key, value));
    if stored.is_err() {
        rt.clear_exception();
    }
}

/// The exit status for an uncaught `SystemExit` (CPython's `_Py_HandleSystemExit`).
fn system_exit(vm: &mut VmThread, exception: Value) -> u8 {
    let rt = &mut vm.rt;
    let code = intern::intern_static(rt, "code")
        .and_then(|key| attribute::getattr_opt(rt, exception, key))
        .ok()
        .flatten()
        .unwrap_or(Value::NONE);
    rt.clear_exception();
    if code.is_none() {
        return 0;
    }
    if code.is_int_or_bool() {
        return code.as_int() as u8;
    }
    if code.is_bigint() {
        return u8::MAX;
    }
    match repr::to_str(rt, code) {
        Ok(text) => {
            let text = Gc::<Str>::downcast(text).map_or_else(String::new, |text| text.to_string());
            eprintln!("{text}");
        }
        Err(_) => rt.clear_exception(),
    }
    1
}
