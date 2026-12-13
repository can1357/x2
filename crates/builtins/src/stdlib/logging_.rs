//! `logging`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.18; ADR 0217): the module
//! body runs in Rust in the source's order: the imports, `__all__`, the flags, the levels and
//! their tables, `_handlers`, `_handlerList`, `_srcfile`, `_lock` and the fork handlers, the
//! default formatter, `lastResort`, the root logger and its manager, the exit hook. Every
//! function and class is the source's, in `logging_/members.py`, which also keeps the
//! source's `currentframe` lambda and makes `traceback` a lazy import: `logging` reads it only
//! to format exceptions and stacks, so importing `logging` no longer imports `traceback`
//! (`logging.traceback` still resolves).

use objects::{PyResult, dict, string};
use vm::VmThread;
use vm::binding::Value;
use vm::import::{LibraryPort, PortModule};

use super::port::{Data, attr, bind, bind_data, call, call_kw, import, lookup, members, reserve, str_list};

/// The `logging` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "logging",
    doc: Some("\nLogging package for Python. Based on PEP 282 and comments thereto in\ncomp.lang.python.\n\nCopyright (C) 2001-2022 Vinay Sajip. All Rights Reserved.\n\nTo use, simply 'import logging' and log away!\n"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 99] = [
    "sys",
    "os",
    "time",
    "io",
    "re",
    "traceback",
    "warnings",
    "weakref",
    "collections",
    "GenericAlias",
    "Template",
    "__all__",
    "threading",
    "__author__",
    "__status__",
    "_startTime",
    "raiseExceptions",
    "logThreads",
    "logMultiprocessing",
    "logProcesses",
    "logAsyncioTasks",
    "CRITICAL",
    "FATAL",
    "ERROR",
    "WARNING",
    "WARN",
    "INFO",
    "DEBUG",
    "NOTSET",
    "_levelToName",
    "_nameToLevel",
    "getLevelNamesMapping",
    "getLevelName",
    "addLevelName",
    "currentframe",
    "_srcfile",
    "_is_internal_frame",
    "_checkLevel",
    "_lock",
    "_prepareFork",
    "_afterFork",
    "_at_fork_reinit_lock_weakset",
    "_register_at_fork_reinit_lock",
    "_after_at_fork_child_reinit_locks",
    "LogRecord",
    "_logRecordFactory",
    "setLogRecordFactory",
    "getLogRecordFactory",
    "makeLogRecord",
    "_str_formatter",
    "PercentStyle",
    "StrFormatStyle",
    "StringTemplateStyle",
    "BASIC_FORMAT",
    "_STYLES",
    "Formatter",
    "_defaultFormatter",
    "BufferingFormatter",
    "Filter",
    "Filterer",
    "_handlers",
    "_handlerList",
    "_removeHandlerRef",
    "_addHandlerRef",
    "getHandlerByName",
    "getHandlerNames",
    "Handler",
    "StreamHandler",
    "FileHandler",
    "_StderrHandler",
    "_defaultLastResort",
    "lastResort",
    "PlaceHolder",
    "setLoggerClass",
    "getLoggerClass",
    "Manager",
    "Logger",
    "RootLogger",
    "_loggerClass",
    "LoggerAdapter",
    "root",
    "basicConfig",
    "getLogger",
    "critical",
    "fatal",
    "error",
    "exception",
    "warning",
    "warn",
    "info",
    "debug",
    "log",
    "disable",
    "shutdown",
    "atexit",
    "NullHandler",
    "_warnings_showwarning",
    "_showwarning",
    "captureWarnings",
];

/// `__all__`.
const ALL: [&str; 45] = [
    "BASIC_FORMAT",
    "BufferingFormatter",
    "CRITICAL",
    "DEBUG",
    "ERROR",
    "FATAL",
    "FileHandler",
    "Filter",
    "Formatter",
    "Handler",
    "INFO",
    "LogRecord",
    "Logger",
    "LoggerAdapter",
    "NOTSET",
    "NullHandler",
    "StreamHandler",
    "WARN",
    "WARNING",
    "addLevelName",
    "basicConfig",
    "captureWarnings",
    "critical",
    "debug",
    "disable",
    "error",
    "exception",
    "fatal",
    "getLevelName",
    "getLogger",
    "getLoggerClass",
    "info",
    "log",
    "makeLogRecord",
    "setLoggerClass",
    "shutdown",
    "warn",
    "warning",
    "getLogRecordFactory",
    "setLogRecordFactory",
    "lastResort",
    "raiseExceptions",
    "getLevelNamesMapping",
    "getHandlerByName",
    "getHandlerNames",
];

/// The data the source binds before its first definition, in its order.
static HEAD: [(&str, &Data); 18] = [
    ("__author__", &Data::Str("Vinay Sajip <vinay_sajip@red-dove.com>")),
    ("__status__", &Data::Str("production")),
    ("raiseExceptions", &Data::Bool(true)),
    ("logThreads", &Data::Bool(true)),
    ("logMultiprocessing", &Data::Bool(true)),
    ("logProcesses", &Data::Bool(true)),
    ("logAsyncioTasks", &Data::Bool(true)),
    ("CRITICAL", &Data::Int(50)),
    ("FATAL", &Data::Int(50)),
    ("ERROR", &Data::Int(40)),
    ("WARNING", &Data::Int(30)),
    ("WARN", &Data::Int(30)),
    ("INFO", &Data::Int(20)),
    ("DEBUG", &Data::Int(10)),
    ("NOTSET", &Data::Int(0)),
    (
        "_levelToName",
        &Data::Dict(&[
            (Data::Int(50), Data::Str("CRITICAL")),
            (Data::Int(40), Data::Str("ERROR")),
            (Data::Int(30), Data::Str("WARNING")),
            (Data::Int(20), Data::Str("INFO")),
            (Data::Int(10), Data::Str("DEBUG")),
            (Data::Int(0), Data::Str("NOTSET")),
        ]),
    ),
    (
        "_nameToLevel",
        &Data::Dict(&[
            (Data::Str("CRITICAL"), Data::Int(50)),
            (Data::Str("FATAL"), Data::Int(50)),
            (Data::Str("ERROR"), Data::Int(40)),
            (Data::Str("WARN"), Data::Int(30)),
            (Data::Str("WARNING"), Data::Int(30)),
            (Data::Str("INFO"), Data::Int(20)),
            (Data::Str("DEBUG"), Data::Int(10)),
            (Data::Str("NOTSET"), Data::Int(0)),
        ]),
    ),
    ("_warnings_showwarning", &Data::None),
];

/// `BASIC_FORMAT`.
const BASIC_FORMAT: &str = "%(levelname)s:%(name)s:%(message)s";

/// `_STYLES`: the key, the style class and its default format.
const STYLES: [(&str, &str, &str); 3] = [
    ("%", "PercentStyle", BASIC_FORMAT),
    ("{", "StrFormatStyle", "{levelname}:{name}:{message}"),
    ("$", "StringTemplateStyle", "${levelname}:${name}:${message}"),
];

/// Builds `logging` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    // import sys, os, time, io, re, traceback, warnings, weakref, collections.abc
    // (`traceback` is the members' lazy import)
    for name in ["sys", "os", "time", "io", "re", "warnings", "weakref"] {
        let module = import(vm, name)?;
        bind(vm, namespace, name, module)?;
    }
    import(vm, "collections.abc")?;
    let collections = import(vm, "collections")?;
    bind(vm, namespace, "collections", collections)?;
    // from types import GenericAlias; from string import Template;
    // from string import Formatter as StrFormatter (deleted once used)
    let types = import(vm, "types")?;
    let generic_alias = attr(vm, types, "GenericAlias")?;
    bind(vm, namespace, "GenericAlias", generic_alias)?;
    let string_module = import(vm, "string")?;
    let template = attr(vm, string_module, "Template")?;
    bind(vm, namespace, "Template", template)?;
    let str_formatter = attr(vm, string_module, "Formatter")?;
    let all = str_list(vm, &ALL)?;
    bind(vm, namespace, "__all__", all.value(&vm.rt))?;
    let threading = import(vm, "threading")?;
    bind(vm, namespace, "threading", threading)?;
    // _startTime = time.time_ns()
    let time = lookup(vm, namespace, "time")?.expect("bound above");
    let time_ns = attr(vm, time, "time_ns")?;
    let start = call(vm, time_ns, &[])?;
    bind(vm, namespace, "_startTime", start)?;
    bind_data(vm, namespace, &HEAD)?;
    // _handlers = weakref.WeakValueDictionary(); _handlerList = [] (`shutdown`'s default)
    let weakref = lookup(vm, namespace, "weakref")?.expect("bound above");
    let weak_values = attr(vm, weakref, "WeakValueDictionary")?;
    let handlers = call(vm, weak_values, &[])?;
    bind(vm, namespace, "_handlers", handlers)?;
    let handler_list = objects::list::from_slice(&mut vm.rt, &[])?;
    bind(vm, namespace, "_handlerList", handler_list)?;
    // if not hasattr(os, 'register_at_fork'): (the members define the fork helpers under the
    // same test)
    let os = lookup(vm, namespace, "os")?.expect("bound above");
    let key = objects::intern::intern_static(&mut vm.rt, "register_at_fork")?;
    let register_at_fork = objects::attribute::getattr_opt(&mut vm.rt, os, key)?;
    members::instantiate(vm, target, &members::LOGGING_)?;
    // _srcfile = os.path.normcase(addLevelName.__code__.co_filename)
    let add_level_name = lookup(vm, namespace, "addLevelName")?.expect("a member");
    let code = attr(vm, add_level_name, "__code__")?;
    let filename = attr(vm, code, "co_filename")?;
    let path = attr(vm, os, "path")?;
    let normcase = attr(vm, path, "normcase")?;
    let source_file = call(vm, normcase, &[filename])?;
    bind(vm, namespace, "_srcfile", source_file)?;
    // _lock = threading.RLock()
    let rlock = attr(vm, threading, "RLock")?;
    let lock = call(vm, rlock, &[])?;
    bind(vm, namespace, "_lock", lock)?;
    if let Some(register_at_fork) = register_at_fork {
        // _at_fork_reinit_lock_weakset = weakref.WeakSet()
        let weak_set = attr(vm, weakref, "WeakSet")?;
        let weak_set = call(vm, weak_set, &[])?;
        bind(vm, namespace, "_at_fork_reinit_lock_weakset", weak_set)?;
        let before = lookup(vm, namespace, "_prepareFork")?.expect("a member");
        let child = lookup(vm, namespace, "_after_at_fork_child_reinit_locks")?.expect("a member");
        let parent = lookup(vm, namespace, "_afterFork")?.expect("a member");
        call_kw(
            vm,
            register_at_fork,
            &[],
            &[("before", before), ("after_in_child", child), ("after_in_parent", parent)],
        )?;
    }
    // _logRecordFactory = LogRecord
    let log_record = lookup(vm, namespace, "LogRecord")?.expect("a member");
    bind(vm, namespace, "_logRecordFactory", log_record)?;
    // _str_formatter = StrFormatter()
    let formatter = call(vm, str_formatter, &[])?;
    bind(vm, namespace, "_str_formatter", formatter)?;
    let basic_format = string::from_str(&mut vm.rt, BASIC_FORMAT)?;
    bind(vm, namespace, "BASIC_FORMAT", basic_format)?;
    let styles = dict::with_capacity(&mut vm.rt, STYLES.len())?;
    for (key, class, format) in STYLES {
        let class = lookup(vm, namespace, class)?.expect("a member");
        let format = string::from_str(&mut vm.rt, format)?;
        let entry = objects::tuple::from_slice(&mut vm.rt, &[class, format])?;
        let key = string::from_str(&mut vm.rt, key)?;
        dict::setitem(&mut vm.rt, styles, key, entry)?;
    }
    bind(vm, namespace, "_STYLES", styles.value(&vm.rt))?;
    // _defaultFormatter = Formatter()
    let formatter_class = lookup(vm, namespace, "Formatter")?.expect("a member");
    let default_formatter = call(vm, formatter_class, &[])?;
    bind(vm, namespace, "_defaultFormatter", default_formatter)?;
    // _defaultLastResort = _StderrHandler(WARNING); lastResort = _defaultLastResort
    let warning = Value::int(30).expect("a small int");
    let stderr_handler = lookup(vm, namespace, "_StderrHandler")?.expect("a member");
    let last_resort = call(vm, stderr_handler, &[warning])?;
    bind(vm, namespace, "_defaultLastResort", last_resort)?;
    bind(vm, namespace, "lastResort", last_resort)?;
    // _loggerClass = Logger
    let logger = lookup(vm, namespace, "Logger")?.expect("a member");
    bind(vm, namespace, "_loggerClass", logger)?;
    // root = RootLogger(WARNING); Logger.root = root; Logger.manager = Manager(Logger.root)
    let root_logger = lookup(vm, namespace, "RootLogger")?.expect("a member");
    let root = call(vm, root_logger, &[warning])?;
    bind(vm, namespace, "root", root)?;
    set_attribute(vm, logger, "root", root)?;
    let manager_class = lookup(vm, namespace, "Manager")?.expect("a member");
    let root = attr(vm, logger, "root")?;
    let manager = call(vm, manager_class, &[root])?;
    set_attribute(vm, logger, "manager", manager)?;
    // import atexit; atexit.register(shutdown)
    let atexit = import(vm, "atexit")?;
    bind(vm, namespace, "atexit", atexit)?;
    let register = attr(vm, atexit, "register")?;
    let shutdown = lookup(vm, namespace, "shutdown")?.expect("a member");
    call(vm, register, &[shutdown])?;
    Ok(())
}

/// `object.name = value`.
fn set_attribute(vm: &mut VmThread, object: Value, name: &'static str, value: Value) -> PyResult<()> {
    let key = objects::intern::intern_static(&mut vm.rt, name)?;
    objects::attribute::setattr(&mut vm.rt, object, key, value)
}
