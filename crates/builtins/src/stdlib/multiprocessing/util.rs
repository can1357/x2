//! `multiprocessing.util`: the port of the pinned library's `multiprocessing/util.py`
//! (ADR 0217).
//!
//! `_args_from_interpreter_flags` is an implementation import: the source imports it from
//! `subprocess` at module level only for the modules that read it through this one
//! (`spawn.get_command_line`, `resource_tracker`'s launch), so importing the pool (which
//! `Pool()` does) no longer loads `subprocess` and what it imports (`selectors`, `locale`, ...)
//! until a spawned process or the resource tracker needs the flags. Every function and class
//! is the upstream source, precompiled (`multiprocessing/util/members.py`); the module body's
//! statements run here, in upstream order, and the namespace keeps the source's order.

use abi::Value;
use objects::string::{self, Str};
use objects::{Exc, Gc, PyResult, call, dict, intern, list};
use vm::VmThread;
use vm::import::{LibraryPort, PortModule};

use crate::stdlib::port::{self, members};
use crate::stdlib::threading::{bind, import, read, small};

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "multiprocessing.util",
    doc: None,
    imports: &[("_args_from_interpreter_flags", "subprocess:_args_from_interpreter_flags")],
    natives: &[],
    exec,
};

/// `__all__`.
const ALL: &[&str] = &[
    "sub_debug",
    "debug",
    "info",
    "sub_warning",
    "warn",
    "get_logger",
    "log_to_stderr",
    "get_temp_dir",
    "register_after_fork",
    "is_exiting",
    "Finalize",
    "ForkAwareThreadLock",
    "ForkAwareLocal",
    "close_all_fds_except",
    "SUBDEBUG",
    "SUBWARNING",
];

/// The module's names in the order its source binds them (`_args_from_interpreter_flags` is
/// bound on first read).
const ORDER: &[&str] = &[
    "os",
    "itertools",
    "sys",
    "weakref",
    "atexit",
    "threading",
    "process",
    "__all__",
    "NOTSET",
    "SUBDEBUG",
    "DEBUG",
    "INFO",
    "SUBWARNING",
    "WARNING",
    "LOGGER_NAME",
    "DEFAULT_LOGGING_FORMAT",
    "_logger",
    "_log_to_stderr",
    "sub_debug",
    "debug",
    "info",
    "warn",
    "sub_warning",
    "get_logger",
    "log_to_stderr",
    "_platform_supports_abstract_sockets",
    "is_abstract_socket_namespace",
    "abstract_sockets_supported",
    "_SUN_PATH_MAX",
    "_TMPPYMP_PREFIX",
    "_TMPPYMP_PREFIXLEN",
    "_TMPPYMP_SUFFIXLEN",
    "_TMPSOCK_PREFIX",
    "_TMPSOCK_PREFIXLEN",
    "_TMPSOCK_SUFFIXLEN",
    "_SUN_PATH_LEN_RESERVED",
    "_remove_temp_dir",
    "_get_base_temp_dir",
    "get_temp_dir",
    "_has_writeable_tempdir",
    "_afterfork_registry",
    "_afterfork_counter",
    "_run_after_forkers",
    "register_after_fork",
    "_finalizer_registry",
    "_finalizer_counter",
    "Finalize",
    "_run_finalizers",
    "is_exiting",
    "_exiting",
    "_exit_function",
    "ForkAwareThreadLock",
    "ForkAwareLocal",
    "MAXFD",
    "close_all_fds_except",
    "_close_stdin",
    "_flush_std_streams",
    "spawnv_passfds",
    "close_fds",
    "_cleanup_tests",
];

/// The logging levels and names of the module body's first constants, in source order.
const LEVELS: &[(&str, i64)] = &[
    ("NOTSET", 0),
    ("SUBDEBUG", 5),
    ("DEBUG", 10),
    ("INFO", 20),
    ("SUBWARNING", 25),
    ("WARNING", 30),
];

/// The temporary path parts of the module body (`_TMPPYMP_PREFIX`, ...): `(prefix name,
/// prefix, its length's name, suffix length's name, suffix length)`.
const TEMP_PARTS: &[(&str, &str, &str, &str, i64)] = &[
    ("_TMPPYMP_PREFIX", "pymp-", "_TMPPYMP_PREFIXLEN", "_TMPPYMP_SUFFIXLEN", 8),
    ("_TMPSOCK_PREFIX", "sock-", "_TMPSOCK_PREFIXLEN", "_TMPSOCK_SUFFIXLEN", 12),
];

/// Builds `multiprocessing.util` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    // `threading` comes before this module's `atexit` registration, so its cleanup runs after.
    for name in ["os", "itertools", "sys", "weakref", "atexit", "threading"] {
        let module = import(vm, name)?;
        bind(vm, target, name, module)?;
    }
    // `from . import process`
    let process = import(vm, "multiprocessing.process")?;
    bind(vm, target, "process", process)?;
    let all = list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<list::List>::exact(all).expect("a fresh list");
    for name in ALL {
        let name = intern::intern_str(&mut vm.rt, name)?;
        list::append(&mut vm.rt, items, name)?;
    }
    bind(vm, target, "__all__", all)?;
    for &(name, level) in LEVELS {
        bind(vm, target, name, small(level))?;
    }
    let logger_name = intern::intern_str(&mut vm.rt, "multiprocessing")?;
    bind(vm, target, "LOGGER_NAME", logger_name)?;
    let format = string::from_str(&mut vm.rt, "[%(levelname)s/%(processName)s] %(message)s")?;
    bind(vm, target, "DEFAULT_LOGGING_FORMAT", format)?;
    bind(vm, target, "_logger", Value::NONE)?;
    bind(vm, target, "_log_to_stderr", Value::FALSE)?;

    let sys = import(vm, "sys")?;
    let platform = read(&mut vm.rt, sys, "platform")?;
    let platform = Gc::<Str>::exact(platform).map(|text| text.to_string()).unwrap_or_default();
    let sun_path_max = if platform == "linux" {
        small(108)
    } else if platform.starts_with("openbsd") || platform.starts_with("freebsd") {
        small(104)
    } else {
        // On Windows platforms, we do not create AF_UNIX sockets.
        let os = import(vm, "os")?;
        let name = read(&mut vm.rt, os, "name")?;
        let nt = Gc::<Str>::exact(name).is_some_and(|name| name.to_string() == "nt");
        if nt { Value::NONE } else { small(92) }
    };
    bind(vm, target, "_SUN_PATH_MAX", sun_path_max)?;
    let os = import(vm, "os")?;
    let path = read(&mut vm.rt, os, "path")?;
    let sep = read(&mut vm.rt, path, "sep")?;
    // len(os.path.sep), as the source computes it.
    let len = port::builtin(vm, "len")?;
    let sep_len = call::call(&mut vm.rt, len, &[sep], Value::NONE)?;
    let mut reserved = 2 * sep_len.as_int();
    for &(prefix_name, prefix, prefix_len_name, suffix_len_name, suffix_len) in TEMP_PARTS {
        let text = intern::intern_str(&mut vm.rt, prefix)?;
        bind(vm, target, prefix_name, text)?;
        bind(vm, target, prefix_len_name, small(prefix.len() as i64))?;
        bind(vm, target, suffix_len_name, small(suffix_len))?;
        reserved += prefix.len() as i64 + suffix_len;
    }
    bind(vm, target, "_SUN_PATH_LEN_RESERVED", small(reserved))?;
    // assert _SUN_PATH_MAX is None or _SUN_PATH_LEN_RESERVED < _SUN_PATH_MAX
    if !sun_path_max.is_none() && reserved >= sun_path_max.as_int() {
        return Err(vm.rt.raise(Exc::AssertionError, objects::ErrArg::Empty));
    }

    let weakref = import(vm, "weakref")?;
    let itertools = import(vm, "itertools")?;
    let count = read(&mut vm.rt, itertools, "count")?;
    let registry_type = read(&mut vm.rt, weakref, "WeakValueDictionary")?;
    let registry = call::call(&mut vm.rt, registry_type, &[], Value::NONE)?;
    bind(vm, target, "_afterfork_registry", registry)?;
    let counter = call::call(&mut vm.rt, count, &[], Value::NONE)?;
    bind(vm, target, "_afterfork_counter", counter)?;
    let finalizers = dict::new(&mut vm.rt)?;
    bind(vm, target, "_finalizer_registry", finalizers)?;
    let counter = call::call(&mut vm.rt, count, &[], Value::NONE)?;
    bind(vm, target, "_finalizer_counter", counter)?;
    bind(vm, target, "_exiting", Value::FALSE)?;
    // Every function and class, at its upstream line. The module's values come first:
    // definitions read some of them as defaults (`Finalize.__call__`'s `_finalizer_registry`,
    // `_exit_function`'s `process.active_children`).
    members::instantiate(vm, target, &members::MULTIPROCESSING_UTIL)?;
    // abstract_sockets_supported = _platform_supports_abstract_sockets()
    let probe = read(&mut vm.rt, target.module, "_platform_supports_abstract_sockets")?;
    let supported = call::call(&mut vm.rt, probe, &[], Value::NONE)?;
    bind(vm, target, "abstract_sockets_supported", supported)?;
    // atexit.register(_exit_function)
    let atexit = import(vm, "atexit")?;
    let register = read(&mut vm.rt, atexit, "register")?;
    let exit_function = read(&mut vm.rt, target.module, "_exit_function")?;
    call::call(&mut vm.rt, register, &[exit_function], Value::NONE)?;
    // try: MAXFD = os.sysconf("SC_OPEN_MAX")
    // except Exception: MAXFD = 256
    let sysconf = read(&mut vm.rt, os, "sysconf");
    let maxfd = match sysconf.and_then(|sysconf| {
        let name = intern::intern_str(&mut vm.rt, "SC_OPEN_MAX")?;
        call::call(&mut vm.rt, sysconf, &[name], Value::NONE)
    }) {
        Ok(value) => value,
        Err(_) if vm.rt.catch(Exc::Exception) => small(256),
        Err(raised) => return Err(raised),
    };
    bind(vm, target, "MAXFD", maxfd)?;
    port::reorder(vm, target.namespace, ORDER)
}
