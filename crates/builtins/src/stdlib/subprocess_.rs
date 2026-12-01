//! `subprocess`, ported (docs/roadmap/stdlib-in-rust.md, P3; ADR 0217).
//!
//! The module body runs here in the source's order; every function and class but
//! `_text_encoding` is the source's, compiled at build time with the source's line numbers
//! (`subprocess_/members.py`: `if True:` keeps the POSIX `_del_safe`, `_communicate_io_posix`
//! and `_cleanup` at their upstream indentation, and the source's own `if _can_fork_exec:`
//! chooses `_del_safe`). `_text_encoding` is Rust: it is the only reader of `locale`, which is
//! therefore an implementation import, so importing `subprocess` (which `multiprocessing.util`
//! does) no longer loads `locale` and `encodings.aliases` until a `Popen` in text mode without
//! an encoding needs the locale's.
//!
//! On Windows-like platforms the source imports `_winapi`; x2 has none, so the port raises
//! there what the source's import raises.

use objects::compare::RichOp;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, descr, dict, number, string};
use vm::VmThread;
use vm::binding::protocol::{self, Global, Name};
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{attr, bind, has_attr, import, members, reserve, resolve, str_list};

/// The `subprocess` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "subprocess",
    doc: Some(DOC),
    imports: &[("locale", "locale")],
    natives: &[],
    exec,
};

/// The source's module docstring.
const DOC: &str = "Subprocesses with accessible I/O streams\n\nThis module allows you to spawn processes, connect to their\ninput/output/error pipes, and obtain their return codes.\n\nFor a complete description of this module see the Python documentation.\n\nMain API\n========\nrun(...): Runs a command, waits for it to complete, then returns a\n          CompletedProcess instance.\nPopen(...): A class for flexibly executing a command in a new process\n\nConstants\n---------\nDEVNULL: Special value that indicates that os.devnull should be used\nPIPE:    Special value that indicates a pipe should be created\nSTDOUT:  Special value that indicates that stderr should go to stdout\n\n\nOlder API\n=========\ncall(...): Runs a command, waits for it to complete, then returns\n    the return code.\ncheck_call(...): Same as call() but raises CalledProcessError()\n    if return code is not 0\ncheck_output(...): Same as check_call() but returns the contents of\n    stdout instead of a return code\ngetoutput(...): Runs a command in the shell, waits for it to complete,\n    then returns the output\ngetstatusoutput(...): Runs a command in the shell, waits for it to complete,\n    then returns a (exitcode, output) tuple\n";

/// The module's names in the order the source binds them, but `locale` (bound on first read).
const ORDER: [&str; 55] = [
    "builtins", "errno", "io", "os", "time",
    "signal", "sys", "threading", "warnings", "contextlib", "_time",
    "types", "fcntl", "__all__", "_mswindows", "_can_fork_exec", "_fork_exec",
    "_del_safe", "select", "selectors", "SubprocessError", "CalledProcessError", "TimeoutExpired",
    "_PIPE_BUF", "_PopenSelector", "_communicate_io_posix", "_active", "_cleanup", "PIPE",
    "STDOUT", "DEVNULL", "_deadline_remaining", "_flush_stdin", "_make_input_view", "_translate_newlines",
    "_optim_args_from_interpreter_flags", "_args_from_interpreter_flags", "_text_encoding", "call", "check_call", "check_output",
    "CompletedProcess", "run", "list2cmdline", "getstatusoutput", "getoutput", "_use_posix_spawn",
    "_can_use_pidfd_open", "_can_use_kqueue", "_CAN_USE_PIDFD_OPEN", "_CAN_USE_KQUEUE", "_MAXIMUM_WAIT_TIMEOUT", "_USE_POSIX_SPAWN",
    "_HAVE_POSIX_SPAWN_CLOSEFROM", "Popen",
];

/// `__all__`.
const ALL: [&str; 14] = [
    "Popen", "PIPE", "STDOUT", "call", "check_call", "getstatusoutput",
    "getoutput", "check_output", "run", "CalledProcessError", "DEVNULL",
    "SubprocessError", "TimeoutExpired", "CompletedProcess",
];

/// The platforms without subprocesses (`_can_fork_exec`).
const NO_FORK_EXEC: [&str; 5] = ["emscripten", "wasi", "ios", "tvos", "watchos"];

/// The file name of the module's code, for `_text_encoding`'s stack walk.
static FILENAME: vm::StateKey = vm::StateKey::new("subprocess.filename");

/// Builds `subprocess` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let filename = string::from_str(&mut vm.rt, target.filename)?;
    vm.set_state(&FILENAME, filename);
    for name in ["builtins", "errno", "io", "os", "time", "signal", "sys", "threading", "warnings", "contextlib"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    // from time import monotonic as _time
    let time = resolve(vm, namespace, "time")?;
    let monotonic = attr(vm, time, "monotonic")?;
    bind(vm, namespace, "_time", monotonic)?;
    let types = import(vm, "types")?;
    bind(vm, namespace, "types", types)?;
    // try: import fcntl / except ImportError: fcntl = None
    let fcntl = match import(vm, "fcntl") {
        Ok(module) => module,
        Err(_) if vm.rt.catch(Exc::ImportError) => Value::NONE,
        Err(raised) => return Err(raised),
    };
    bind(vm, namespace, "fcntl", fcntl)?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    // try: import msvcrt / except ModuleNotFoundError: _mswindows = False / else: True
    let windows = match import(vm, "msvcrt") {
        Ok(_) => true,
        Err(_) if vm.rt.catch(Exc::ModuleNotFoundError) => false,
        Err(raised) => return Err(raised),
    };
    bind(vm, namespace, "_mswindows", Value::from_bool(windows))?;
    // _can_fork_exec = sys.platform not in {"emscripten", "wasi", "ios", "tvos", "watchos"}
    let sys = resolve(vm, namespace, "sys")?;
    let platform = attr(vm, sys, "platform")?;
    let excluded = objects::set::new(&mut vm.rt)?;
    for name in NO_FORK_EXEC {
        let name = string::from_str(&mut vm.rt, name)?;
        objects::set::add_any(&mut vm.rt, excluded, name)?;
    }
    let can_fork_exec = !objects::container::contains(&mut vm.rt, excluded, platform)?;
    bind(vm, namespace, "_can_fork_exec", Value::from_bool(can_fork_exec))?;
    if windows {
        // The source's Windows branch starts with `import _winapi`.
        import(vm, "_winapi")?;
        return Err(vm.rt.raise(Exc::ImportError, "x2 has no Windows process support"));
    }
    if can_fork_exec {
        // from _posixsubprocess import fork_exec as _fork_exec
        let native = import(vm, "_posixsubprocess")?;
        let fork_exec = attr(vm, native, "fork_exec")?;
        bind(vm, namespace, "_fork_exec", fork_exec)?;
    } else {
        super::port::take(vm, namespace, "_fork_exec")?;
    }
    let select = import(vm, "select")?;
    bind(vm, namespace, "select", select)?;
    let selectors = import(vm, "selectors")?;
    bind(vm, namespace, "selectors", selectors)?;
    // _PIPE_BUF = getattr(select, 'PIPE_BUF', 512)
    let key = objects::intern::intern_static(&mut vm.rt, "PIPE_BUF")?;
    let pipe_buf = objects::attribute::getattr_opt(&mut vm.rt, select, key)?
        .unwrap_or_else(|| Value::int(512).expect("a small int"));
    bind(vm, namespace, "_PIPE_BUF", pipe_buf)?;
    // _PopenSelector = selectors.PollSelector if it exists, else selectors.SelectSelector
    let chosen = if has_attr(vm, selectors, "PollSelector")? { "PollSelector" } else { "SelectSelector" };
    let popen_selector = attr(vm, selectors, chosen)?;
    bind(vm, namespace, "_PopenSelector", popen_selector)?;
    // _active = []
    let active = objects::list::from_slice(&mut vm.rt, &[])?;
    bind(vm, namespace, "_active", active)?;
    for (name, value) in [("PIPE", -1), ("STDOUT", -2), ("DEVNULL", -3)] {
        bind(vm, namespace, name, Value::int(value).expect("a small int"))?;
    }
    let text_encoding = descr::new_native_function(&mut vm.rt, &TEXT_ENCODING, target.module)?;
    bind(vm, namespace, "_text_encoding", text_encoding)?;
    // Every other function and class, at its upstream line.
    members::instantiate(vm, target, &members::SUBPROCESS_)?;
    // _CAN_USE_PIDFD_OPEN = not _mswindows and _can_use_pidfd_open()
    // _CAN_USE_KQUEUE = not _mswindows and _can_use_kqueue()
    for (flag, probe) in [("_CAN_USE_PIDFD_OPEN", "_can_use_pidfd_open"), ("_CAN_USE_KQUEUE", "_can_use_kqueue")] {
        let probe = resolve(vm, namespace, probe)?;
        let result = objects::call::call(&mut vm.rt, probe, &[], Value::NONE)?;
        let result = Value::from_bool(number::truthy(&mut vm.rt, result)?);
        bind(vm, namespace, flag, result)?;
    }
    bind(vm, namespace, "_MAXIMUM_WAIT_TIMEOUT", Value::int(24 * 3600).expect("a small int"))?;
    // _USE_POSIX_SPAWN = _use_posix_spawn()
    let probe = resolve(vm, namespace, "_use_posix_spawn")?;
    let use_posix_spawn = objects::call::call(&mut vm.rt, probe, &[], Value::NONE)?;
    bind(vm, namespace, "_USE_POSIX_SPAWN", use_posix_spawn)?;
    // _HAVE_POSIX_SPAWN_CLOSEFROM = hasattr(os, 'POSIX_SPAWN_CLOSEFROM')
    let os = resolve(vm, namespace, "os")?;
    let closefrom = has_attr(vm, os, "POSIX_SPAWN_CLOSEFROM")?;
    bind(vm, namespace, "_HAVE_POSIX_SPAWN_CLOSEFROM", Value::from_bool(closefrom))
}

/// `subprocess._text_encoding`.
static TEXT_ENCODING: MethodDef = MethodDef::method("_text_encoding", NativeFn::NoArgs(text_encoding));

static SYS: Global = Global::new("subprocess", "sys");
static WARNINGS: Global = Global::new("subprocess", "warnings");
static LOCALE: Global = Global::new("subprocess", "locale");
static FLAGS: Name = Name::new("flags");
static WARN_DEFAULT_ENCODING: Name = Name::new("warn_default_encoding");
static UTF8_MODE: Name = Name::new("utf8_mode");
static GETFRAME: Name = Name::new("_getframe");
static F_BACK: Name = Name::new("f_back");
static F_CODE: Name = Name::new("f_code");
static CO_FILENAME: Name = Name::new("co_filename");
static WARN: Name = Name::new("warn");
static GETENCODING: Name = Name::new("getencoding");
static ENCODING_WARNING: Name = Name::new("EncodingWarning");

/// The source's `_text_encoding()`: the default text encoding, after an `EncodingWarning`
/// when `sys.flags.warn_default_encoding` is set, attributed to the first frame outside this
/// module.
fn text_encoding(rt: &mut Rt, module: Value) -> PyResult<Value> {
    let sys = SYS.get_for(rt, module)?;
    let flags = protocol::getattr(rt, sys, &FLAGS)?;
    let warn = protocol::getattr(rt, flags, &WARN_DEFAULT_ENCODING)?;
    if number::truthy(rt, warn)? {
        // f = sys._getframe(); filename = f.f_code.co_filename; stacklevel = 2
        // while f := f.f_back: if f.f_code.co_filename != filename: break; stacklevel += 1
        // The source's own frame is the one this native does not have: its caller is first.
        // SAFETY: natives run in the VmThread whose runtime they receive.
        let filename = unsafe { VmThread::from_rt(rt) }.state(&FILENAME);
        let mut frame = protocol::call_method(rt, sys, &GETFRAME, &[], Value::NONE)?;
        let mut stacklevel: i64 = 2;
        while number::truthy(rt, frame)? {
            let code = protocol::getattr(rt, frame, &F_CODE)?;
            let file = protocol::getattr(rt, code, &CO_FILENAME)?;
            let other = objects::compare::rich_compare(rt, file, filename, RichOp::Ne)?;
            if number::truthy(rt, other)? {
                break;
            }
            stacklevel += 1;
            frame = protocol::getattr(rt, frame, &F_BACK)?;
        }
        // warnings.warn("'encoding' argument not specified.", EncodingWarning, stacklevel),
        // one level less from here than from the source's frame.
        let warnings = WARNINGS.get_for(rt, module)?;
        let message = string::from_str(rt, "'encoding' argument not specified.")?;
        let category = encoding_warning(rt, module)?;
        let level = Value::int(stacklevel - 1).expect("a small int");
        protocol::call_method(rt, warnings, &WARN, &[message, category, level], Value::NONE)?;
    }
    // if sys.flags.utf8_mode: return "utf-8"
    let sys = SYS.get_for(rt, module)?;
    let flags = protocol::getattr(rt, sys, &FLAGS)?;
    let utf8 = protocol::getattr(rt, flags, &UTF8_MODE)?;
    if number::truthy(rt, utf8)? {
        return string::from_str(rt, "utf-8");
    }
    // return locale.getencoding()
    let locale = LOCALE.get_for(rt, module)?;
    protocol::call_method(rt, locale, &GETENCODING, &[], Value::NONE)
}

/// `EncodingWarning` as the source's code finds it: a global of `module`, else the builtin.
fn encoding_warning(rt: &mut Rt, module: Value) -> PyResult<Value> {
    let key = ENCODING_WARNING.get(rt)?;
    let namespace = super::port::namespace(rt, module, "subprocess")?;
    if let Some(value) = dict::lookup(rt, namespace, key)? {
        return Ok(value);
    }
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let builtins = unsafe { VmThread::from_rt(rt) }.builtins();
    let builtins = Gc::<dict::Dict>::downcast(builtins).expect("the builtins namespace is a dict");
    dict::lookup(rt, builtins, key)?
        .ok_or_else(|| rt.raise(Exc::NameError, "name 'EncodingWarning' is not defined"))
}
