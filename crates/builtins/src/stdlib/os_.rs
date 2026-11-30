//! `os`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.4; ADR 0217).
//!
//! The module-level statements run in Rust in the source's order: the imports, `from posix
//! import *` and the private `posix` names, `os.path` (and `sys.modules['os.path']`), the
//! `supports_*` sets from `posix._have_functions`, the `SEEK_*` constants, every `__all__`
//! addition, `environ` and `environb`, `fsencode`/`fsdecode`, the `P_*` constants and the
//! `process_cpu_count` alias. Every function and class is the source's, in `os_/members.py`,
//! including the conditional ones under the source's own `if` conditions (`fwalk`, the
//! `spawn*` families, `popen`, the Windows-only names). Names are reserved in the module's
//! namespace in the source's order, the conditional ones only when their condition holds.
//! x2 has no `nt` module: without `posix` the port raises the source's `ImportError`.

use objects::list::List;
use objects::set::{self, Set};
use objects::{Exc, Gc, PyResult, dict, string, tuple};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{
    attr, bind, builtin, call, extend_strs, import, lookup, members, public, reserve, resolve, star,
    str_list, take,
};

/// The `os` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "os",
    doc: Some("OS routines for NT or Posix depending on what system we're on.\n\nThis exports:\n  - all functions from posix or nt, e.g. unlink, stat, etc.\n  - os.path is either posixpath or ntpath\n  - os.name is either 'posix' or 'nt'\n  - os.curdir is a string representing the current directory (always '.')\n  - os.pardir is a string representing the parent directory (always '..')\n  - os.sep is the (or a most common) pathname separator ('/' or '\\\\')\n  - os.extsep is the extension separator (always '.')\n  - os.altsep is the alternate pathname separator (None or '/')\n  - os.pathsep is the component separator used in $PATH etc\n  - os.linesep is the line separator in text files ('\\n' or '\\r\\n')\n  - os.defpath is the default search path for executables\n  - os.devnull is the file path of the null device ('/dev/null', etc.)\n\nPrograms that import and use 'os' stand a better chance of being\nportable between different platforms.  Of course, they must then\nonly use functions that are defined by all platforms (e.g., unlink\nand opendir), and leave all pathname manipulation to os.path\n(e.g., split and join).\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The names the source binds before `from posix import *`, in its order.
const EARLY: [&str; 10] = [
    "abc",
    "sys",
    "st",
    "_check_methods",
    "GenericAlias",
    "__all__",
    "_exists",
    "_get_exports_list",
    "name",
    "linesep",
];

/// `__all__` as the source starts it.
const ALL: [&str; 18] = [
    "altsep", "curdir", "pardir", "sep", "pathsep", "linesep", "defpath", "name", "path",
    "devnull", "SEEK_SET", "SEEK_CUR", "SEEK_END", "fsencode", "fsdecode", "get_exec_path",
    "fdopen", "extsep",
];

/// The names `from os.path import (...)` binds.
const FROM_PATH: [&str; 8] = ["curdir", "pardir", "sep", "pathsep", "defpath", "extsep", "altsep", "devnull"];

/// Which of the source's conditions a name after the `SEEK_*` constants depends on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum When {
    /// Always bound.
    Always,
    /// `{open, stat} <= supports_dir_fd and {scandir, stat} <= supports_fd`.
    Fwalk,
    /// `_exists("_create_environ")`.
    CreateEnviron,
    /// `_exists("fork") and not _exists("spawnv") and _exists("execv")`.
    Spawn,
    /// `_exists("spawnv")` after the `spawn*` block.
    SpawnV,
    /// `_exists("spawnvp")` after the `spawn*` block.
    SpawnVp,
    /// `sys.platform != 'vxworks'`.
    Popen,
    /// `not _exists('fspath')`.
    NoFspath,
}

/// The names the source binds after the `SEEK_*` constants, in its order, with the condition
/// each depends on. (`supports_bytes_environ` is true and `name` is `'posix'` here, so the
/// bytes environment is always made and the Windows names never are.)
const LATE: [(&str, When); 47] = [
    ("makedirs", When::Always),
    ("removedirs", When::Always),
    ("renames", When::Always),
    ("_walk_symlinks_as_files", When::Always),
    ("walk", When::Always),
    ("fwalk", When::Fwalk),
    ("_fwalk_walk", When::Fwalk),
    ("_fwalk_yield", When::Fwalk),
    ("_fwalk_close", When::Fwalk),
    ("_fwalk", When::Fwalk),
    ("execl", When::Always),
    ("execle", When::Always),
    ("execlp", When::Always),
    ("execlpe", When::Always),
    ("execvp", When::Always),
    ("execvpe", When::Always),
    ("_execvpe", When::Always),
    ("get_exec_path", When::Always),
    ("MutableMapping", When::Always),
    ("Mapping", When::Always),
    ("_Environ", When::Always),
    ("reload_environ", When::CreateEnviron),
    ("getenv", When::Always),
    ("supports_bytes_environ", When::Always),
    ("environb", When::Always),
    ("getenvb", When::Always),
    ("fsencode", When::Always),
    ("fsdecode", When::Always),
    ("P_WAIT", When::Spawn),
    ("P_NOWAIT", When::Spawn),
    ("P_NOWAITO", When::Spawn),
    ("_spawnvef", When::Spawn),
    ("spawnv", When::Spawn),
    ("spawnve", When::Spawn),
    ("spawnvp", When::Spawn),
    ("spawnvpe", When::Spawn),
    ("spawnl", When::SpawnV),
    ("spawnle", When::SpawnV),
    ("spawnlp", When::SpawnVp),
    ("spawnlpe", When::SpawnVp),
    ("popen", When::Popen),
    ("_wrap_close", When::Popen),
    ("fdopen", When::Always),
    ("_fspath", When::Always),
    ("fspath", When::NoFspath),
    ("PathLike", When::Always),
    ("process_cpu_count", When::Always),
];

/// One step of the source's `supports_*` computation.
#[derive(Clone, Copy)]
enum Step {
    /// `_add(have, function)`: add the global `function` when it exists and `have` is in
    /// `_have_functions`.
    Add(&'static str, &'static str),
    /// `_set.add(function)`, unconditionally.
    Always(&'static str),
    /// `if _exists(a) and _exists(b): <step>` (`b` may equal `a`).
    IfExists(&'static str, &'static str, &'static Step),
    /// `if _exists("statx"): _set.add(statx)`.
    Statx,
}

/// `supports_dir_fd`.
const DIR_FD: &[Step] = &[
    Step::Add("HAVE_FACCESSAT", "access"),
    Step::Add("HAVE_FCHMODAT", "chmod"),
    Step::Add("HAVE_FCHOWNAT", "chown"),
    Step::Add("HAVE_FSTATAT", "stat"),
    Step::Add("HAVE_LSTAT", "lstat"),
    Step::Add("HAVE_FUTIMESAT", "utime"),
    Step::Add("HAVE_LINKAT", "link"),
    Step::Add("HAVE_MKDIRAT", "mkdir"),
    Step::Add("HAVE_MKFIFOAT", "mkfifo"),
    Step::Add("HAVE_MKNODAT", "mknod"),
    Step::Add("HAVE_OPENAT", "open"),
    Step::Add("HAVE_READLINKAT", "readlink"),
    Step::Add("HAVE_RENAMEAT", "rename"),
    Step::Add("HAVE_SYMLINKAT", "symlink"),
    Step::Add("HAVE_UNLINKAT", "unlink"),
    Step::Add("HAVE_UNLINKAT", "rmdir"),
    Step::Add("HAVE_UTIMENSAT", "utime"),
    Step::Statx,
];

/// `supports_effective_ids`.
const EFFECTIVE_IDS: &[Step] = &[Step::Add("HAVE_FACCESSAT", "access")];

/// `supports_fd`.
const FD: &[Step] = &[
    Step::Add("HAVE_FCHDIR", "chdir"),
    Step::Add("HAVE_FCHMOD", "chmod"),
    Step::Add("MS_WINDOWS", "chmod"),
    Step::Add("HAVE_FCHOWN", "chown"),
    Step::Add("HAVE_FDOPENDIR", "listdir"),
    Step::Add("HAVE_FDOPENDIR", "scandir"),
    Step::Add("HAVE_FEXECVE", "execve"),
    Step::Always("stat"),
    Step::Add("HAVE_FTRUNCATE", "truncate"),
    Step::Add("HAVE_FUTIMENS", "utime"),
    Step::Add("HAVE_FUTIMES", "utime"),
    Step::Add("HAVE_FPATHCONF", "pathconf"),
    Step::IfExists("statvfs", "fstatvfs", &Step::Add("HAVE_FSTATVFS", "statvfs")),
    Step::Statx,
];

/// `supports_follow_symlinks`.
const FOLLOW_SYMLINKS: &[Step] = &[
    Step::Add("HAVE_FACCESSAT", "access"),
    Step::Add("HAVE_FCHOWNAT", "chown"),
    Step::Add("HAVE_FSTATAT", "stat"),
    Step::Add("HAVE_LCHFLAGS", "chflags"),
    Step::Add("HAVE_LCHMOD", "chmod"),
    Step::Add("MS_WINDOWS", "chmod"),
    Step::IfExists("lchown", "lchown", &Step::Add("HAVE_LCHOWN", "chown")),
    Step::Add("HAVE_LINKAT", "link"),
    Step::Add("HAVE_LUTIMES", "utime"),
    Step::Add("HAVE_LSTAT", "stat"),
    Step::Add("HAVE_FSTATAT", "stat"),
    Step::Add("HAVE_UTIMENSAT", "utime"),
    Step::Add("MS_WINDOWS", "stat"),
    Step::Statx,
];

/// Builds `os` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &EARLY)?;
    // import abc; import sys; import stat as st
    let abc = import(vm, "abc")?;
    bind(vm, namespace, "abc", abc)?;
    let sys = import(vm, "sys")?;
    bind(vm, namespace, "sys", sys)?;
    let stat = import(vm, "stat")?;
    bind(vm, namespace, "st", stat)?;
    // from _collections_abc import _check_methods
    let collections_abc = import(vm, "_collections_abc")?;
    let check_methods = attr(vm, collections_abc, "_check_methods")?;
    bind(vm, namespace, "_check_methods", check_methods)?;
    // GenericAlias = type(list[int])
    let list_type = builtin(vm, "list")?;
    let int_type = builtin(vm, "int")?;
    let alias = objects::container::getitem(&mut vm.rt, list_type, int_type)?;
    let alias = vm.rt.type_of(alias).value(&vm.rt);
    bind(vm, namespace, "GenericAlias", alias)?;
    // _names = sys.builtin_module_names; if 'posix' in _names: ... else: raise
    let names = attr(vm, sys, "builtin_module_names")?;
    let posix_name = string::from_str(&mut vm.rt, "posix")?;
    if !objects::container::contains(&mut vm.rt, names, posix_name)? {
        return Err(vm.rt.raise(Exc::ImportError, "no os specific module found"));
    }
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    bind(vm, namespace, "name", posix_name)?;
    let linesep = string::from_str(&mut vm.rt, "\n")?;
    bind(vm, namespace, "linesep", linesep)?;
    // from posix import *
    let posix = import(vm, "posix")?;
    star(vm, namespace, posix)?;
    // from posix import _exit, _clearenv (each when posix has it)
    for private in ["_exit", "_clearenv"] {
        if let Some(value) = optional_attr(vm, posix, private)? {
            bind(vm, namespace, private, value)?;
            extend_strs(vm, all, &[private])?;
        }
    }
    // import posixpath as path
    let path = import(vm, "posixpath")?;
    bind(vm, namespace, "path", path)?;
    // from posix import _have_functions, _create_environ (each when posix has it)
    let have_functions = optional_attr(vm, posix, "_have_functions")?;
    if let Some(create_environ) = optional_attr(vm, posix, "_create_environ")? {
        bind(vm, namespace, "_create_environ", create_environ)?;
    }
    // __all__.extend(_get_exports_list(posix))
    exports(vm, all, posix)?;
    // sys.modules['os.path'] = path
    let modules = attr(vm, sys, "modules")?;
    let key = string::from_str(&mut vm.rt, "os.path")?;
    objects::container::setitem(&mut vm.rt, modules, key, path)?;
    // from os.path import (curdir, pardir, sep, pathsep, defpath, extsep, altsep, devnull)
    for name in FROM_PATH {
        let value = attr(vm, path, name)?;
        bind(vm, namespace, name, value)?;
    }
    if let Some(have_functions) = have_functions {
        for (name, steps) in [
            ("supports_dir_fd", DIR_FD),
            ("supports_effective_ids", EFFECTIVE_IDS),
            ("supports_fd", FD),
            ("supports_follow_symlinks", FOLLOW_SYMLINKS),
        ] {
            let made = supports(vm, namespace, have_functions, steps)?;
            bind(vm, namespace, name, made)?;
        }
    }
    for (name, value) in [("SEEK_SET", 0), ("SEEK_CUR", 1), ("SEEK_END", 2)] {
        bind(vm, namespace, name, Value::int(value).expect("a small int"))?;
    }
    let mut active = [false; 8];
    for when in [
        When::Always,
        When::Fwalk,
        When::CreateEnviron,
        When::Spawn,
        When::SpawnV,
        When::SpawnVp,
        When::Popen,
        When::NoFspath,
    ] {
        active[when as usize] = condition(vm, namespace, when)?;
    }
    // Reserve up to the `spawn*` block only: the members' own conditions test
    // `_exists("spawnv")` and `_exists("spawnvp")`, so those names must not exist before the
    // members run. The members then bind every later name in the source's order; the Rust
    // bindings after them (`fspath` without `posix.fspath`, the `process_cpu_count` alias)
    // follow the last member.
    let spawn_block = LATE.iter().position(|(name, _)| *name == "_spawnvef").expect("listed");
    let late: Vec<&'static str> = LATE[..spawn_block]
        .iter()
        .filter(|(_, when)| active[*when as usize])
        .map(|(name, _)| *name)
        .collect();
    reserve(vm, namespace, &late)?;
    // _walk_symlinks_as_files = object()
    let object = builtin(vm, "object")?;
    let marker = call(vm, object, &[])?;
    bind(vm, namespace, "_walk_symlinks_as_files", marker)?;
    if active[When::Fwalk as usize] {
        for (name, value) in [("_fwalk_walk", 0), ("_fwalk_yield", 1), ("_fwalk_close", 2)] {
            bind(vm, namespace, name, Value::int(value).expect("a small int"))?;
        }
    }
    // from _collections_abc import MutableMapping, Mapping
    for name in ["MutableMapping", "Mapping"] {
        let value = attr(vm, collections_abc, name)?;
        bind(vm, namespace, name, value)?;
    }
    // supports_bytes_environ = (name != 'nt'); read by the members' `if`
    bind(vm, namespace, "supports_bytes_environ", Value::TRUE)?;
    if active[When::Spawn as usize] {
        // P_WAIT = 0; P_NOWAIT = P_NOWAITO = 1
        bind(vm, namespace, "P_WAIT", Value::int(0).expect("a small int"))?;
        bind(vm, namespace, "P_NOWAIT", Value::int(1).expect("a small int"))?;
        bind(vm, namespace, "P_NOWAITO", Value::int(1).expect("a small int"))?;
    }
    members::instantiate(vm, target, &members::OS_)?;
    extend_strs(vm, all, &["makedirs", "removedirs", "renames"])?;
    extend_strs(vm, all, &["walk"])?;
    if active[When::Fwalk as usize] {
        extend_strs(vm, all, &["fwalk"])?;
    }
    extend_strs(vm, all, &["execl", "execle", "execlp", "execlpe", "execvp", "execvpe"])?;
    // environ = _create_environ_mapping(); del _create_environ_mapping
    let create = take(vm, namespace, "_create_environ_mapping")?.expect("a member");
    let environ = call(vm, create, &[])?;
    bind(vm, namespace, "environ", environ)?;
    if active[When::CreateEnviron as usize] {
        extend_strs(vm, all, &["reload_environ"])?;
    }
    extend_strs(vm, all, &["getenv", "supports_bytes_environ"])?;
    // environb = _Environ(environ._data, _check_bytes, bytes, _check_bytes, bytes)
    let environ_class = lookup(vm, namespace, "_Environ")?.expect("a member");
    let data = attr(vm, environ, "_data")?;
    let check_bytes = take(vm, namespace, "_check_bytes")?.expect("a member");
    let bytes = builtin(vm, "bytes")?;
    let environb = call(vm, environ_class, &[data, check_bytes, bytes, check_bytes, bytes])?;
    bind(vm, namespace, "environb", environb)?;
    extend_strs(vm, all, &["environb", "getenvb"])?;
    // fsencode, fsdecode = _fscodec(); del _fscodec
    let fscodec = take(vm, namespace, "_fscodec")?.expect("a member");
    let pair = call(vm, fscodec, &[])?;
    let pair = Gc::<tuple::Tuple>::exact(pair).expect("_fscodec returns a pair");
    for (index, name) in ["fsencode", "fsdecode"].into_iter().enumerate() {
        let value = tuple::item_at(pair, index).expect("a pair");
        bind(vm, namespace, name, value)?;
    }
    if active[When::Spawn as usize] {
        extend_strs(vm, all, &["P_WAIT", "P_NOWAIT", "P_NOWAITO"])?;
        extend_strs(vm, all, &["spawnv", "spawnve", "spawnvp", "spawnvpe"])?;
    }
    if active[When::SpawnV as usize] {
        extend_strs(vm, all, &["spawnl", "spawnle"])?;
    }
    if active[When::SpawnVp as usize] {
        extend_strs(vm, all, &["spawnlp", "spawnlpe"])?;
    }
    if active[When::Popen as usize] {
        extend_strs(vm, all, &["popen"])?;
    }
    if active[When::NoFspath as usize] {
        // fspath = _fspath; fspath.__name__ = "fspath"
        let fspath = lookup(vm, namespace, "_fspath")?.expect("a member");
        bind(vm, namespace, "fspath", fspath)?;
        let key = objects::intern::intern_static(&mut vm.rt, "__name__")?;
        let name = string::from_str(&mut vm.rt, "fspath")?;
        objects::attribute::setattr(&mut vm.rt, fspath, key, name)?;
    }
    // else: process_cpu_count = cpu_count (the members define it when the condition holds)
    if lookup(vm, namespace, "process_cpu_count")?.is_none_or(Value::is_none) {
        let cpu_count = resolve(vm, namespace, "cpu_count")?;
        bind(vm, namespace, "process_cpu_count", cpu_count)?;
    }
    Ok(())
}

/// Whether the source's condition `when` holds, evaluated on the module's globals as the
/// source evaluates it at that point (the `spawn*` conditions as they come out after the
/// `spawn*` block).
fn condition(vm: &mut VmThread, namespace: Gc<dict::Dict>, when: When) -> PyResult<bool> {
    Ok(match when {
        When::Always => true,
        When::Fwalk => {
            let open = resolve(vm, namespace, "open")?;
            let stat = resolve(vm, namespace, "stat")?;
            let scandir = resolve(vm, namespace, "scandir")?;
            let dir_fd = resolve(vm, namespace, "supports_dir_fd")?;
            let fd = resolve(vm, namespace, "supports_fd")?;
            set::contains_any(&mut vm.rt, dir_fd, open)?
                && set::contains_any(&mut vm.rt, dir_fd, stat)?
                && set::contains_any(&mut vm.rt, fd, scandir)?
                && set::contains_any(&mut vm.rt, fd, stat)?
        }
        When::CreateEnviron => exists(vm, namespace, "_create_environ")?,
        When::Spawn => spawn(vm, namespace)?,
        When::SpawnV => exists(vm, namespace, "spawnv")? || spawn(vm, namespace)?,
        When::SpawnVp => exists(vm, namespace, "spawnvp")? || spawn(vm, namespace)?,
        When::Popen => {
            let sys = lookup(vm, namespace, "sys")?.expect("bound first");
            let platform = attr(vm, sys, "platform")?;
            let vxworks = string::from_str(&mut vm.rt, "vxworks")?;
            !objects::compare::eq(&mut vm.rt, platform, vxworks)?
        }
        When::NoFspath => !exists(vm, namespace, "fspath")?,
    })
}

/// `_exists("fork") and not _exists("spawnv") and _exists("execv")`.
fn spawn(vm: &mut VmThread, namespace: Gc<dict::Dict>) -> PyResult<bool> {
    Ok(exists(vm, namespace, "fork")?
        && !exists(vm, namespace, "spawnv")?
        && exists(vm, namespace, "execv")?)
}

/// `_exists(name)`: `name in globals()`.
fn exists(vm: &mut VmThread, namespace: Gc<dict::Dict>, name: &'static str) -> PyResult<bool> {
    Ok(lookup(vm, namespace, name)?.is_some())
}

/// `module.name`, `None` when the module lacks it (`from module import name` inside
/// `try: ... except ImportError: pass`).
fn optional_attr(vm: &mut VmThread, module: Value, name: &'static str) -> PyResult<Option<Value>> {
    let key = objects::intern::intern_static(&mut vm.rt, name)?;
    objects::attribute::getattr_opt(&mut vm.rt, module, key)
}

/// `__all__.extend(_get_exports_list(module))`: `module.__all__`, else the public names of
/// `dir(module)`.
fn exports(vm: &mut VmThread, all: Gc<List>, module: Value) -> PyResult<()> {
    if let Some(names) = optional_attr(vm, module, "__all__")? {
        return objects::list::extend(&mut vm.rt, all, names);
    }
    let dir = builtin(vm, "dir")?;
    let names = call(vm, dir, &[module])?;
    let names = Gc::<List>::exact(names).expect("dir() returns a list");
    for index in 0..objects::list::len(names) {
        let name = objects::list::item_at(names, index).expect("in range");
        if Gc::<string::Str>::downcast(name).is_some_and(public) {
            objects::list::append(&mut vm.rt, all, name)?;
        }
    }
    Ok(())
}

/// One `supports_*` set: `_set = set()`, then `steps`.
fn supports(vm: &mut VmThread, namespace: Gc<dict::Dict>, have: Value, steps: &[Step]) -> PyResult<Value> {
    let made = set::new(&mut vm.rt)?;
    let target = Gc::<Set>::downcast(made).expect("a new set");
    for step in steps {
        run(vm, namespace, have, target, *step)?;
    }
    Ok(made)
}

/// Runs one step of a `supports_*` computation.
fn run(vm: &mut VmThread, namespace: Gc<dict::Dict>, have: Value, target: Gc<Set>, step: Step) -> PyResult<()> {
    match step {
        Step::Add(feature, function) => {
            // if (fn in _globals) and (str in _have_functions): _set.add(_globals[fn])
            let Some(value) = lookup(vm, namespace, function)? else {
                return Ok(());
            };
            let feature = string::from_str(&mut vm.rt, feature)?;
            if objects::container::contains(&mut vm.rt, have, feature)? {
                set::add(&mut vm.rt, target, value)?;
            }
        }
        Step::Always(function) => {
            let value = resolve(vm, namespace, function)?;
            set::add(&mut vm.rt, target, value)?;
        }
        Step::IfExists(first, second, then) => {
            if exists(vm, namespace, first)? && exists(vm, namespace, second)? {
                run(vm, namespace, have, target, *then)?;
            }
        }
        Step::Statx => {
            if let Some(statx) = lookup(vm, namespace, "statx")? {
                set::add(&mut vm.rt, target, statx)?;
            }
        }
    }
    Ok(())
}
