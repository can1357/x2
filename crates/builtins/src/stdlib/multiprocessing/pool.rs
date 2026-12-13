//! `multiprocessing.pool`: the port of the pinned library's `multiprocessing/pool.py`
//! (ADR 0217, roadmap 3.17).
//!
//! `traceback` is an implementation import: the source imports it at module level for one
//! call, in `ExceptionWithTraceback.__init__`, when a task raised. That class runs here and
//! reads `traceback` through the module, so importing the pool (which `Pool()` does) no longer
//! loads `traceback` and what it imports (`linecache`, `tokenize`, `textwrap`, ...) until a
//! task fails. Every other member is the upstream source, precompiled
//! (`multiprocessing/pool/members.py`); the module body's statements run here, in upstream
//! order, and the namespace keeps the source's order.
//!
//! `ExceptionWithTraceback`'s methods have no trace body: each formats or builds Python
//! objects through calls into the library, so traces call them as generic steps.

use abi::Value;
use objects::number::BinOp;
use objects::{Gc, PyResult, Rt, intern, list, string, tuple};
use vm::VmThread;
use vm::binding::protocol::{self, Global, Name};
use vm::binding::{This, native};
use vm::import::{LibraryPort, PortModule};

use crate::stdlib::port::{members, reorder};
use crate::stdlib::threading::{arithmetic, bind, import, read};

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "multiprocessing.pool",
    doc: None,
    imports: &[("traceback", "traceback")],
    natives: &[],
    exec,
};

/// The module's names in the order its source binds them (`traceback` is bound on first read).
const ORDER: &[&str] = &[
    "__all__",
    "collections",
    "itertools",
    "os",
    "queue",
    "threading",
    "time",
    "types",
    "warnings",
    "util",
    "get_context",
    "TimeoutError",
    "wait",
    "INIT",
    "RUN",
    "CLOSE",
    "TERMINATE",
    "job_counter",
    "mapstar",
    "starmapstar",
    "RemoteTraceback",
    "ExceptionWithTraceback",
    "rebuild_exc",
    "MaybeEncodingError",
    "worker",
    "_helper_reraises_exception",
    "_PoolCache",
    "Pool",
    "ApplyResult",
    "AsyncResult",
    "MapResult",
    "IMapIterator",
    "IMapUnorderedIterator",
    "ThreadPool",
];

static TRACEBACK: Global = Global::new("multiprocessing.pool", "traceback");
static REBUILD_EXC: Global = Global::new("multiprocessing.pool", "rebuild_exc");
static FORMAT_EXCEPTION: Name = Name::new("format_exception");
static JOIN: Name = Name::new("join");
static EXC: Name = Name::new("exc");
static TB: Name = Name::new("tb");

/// `multiprocessing.pool.ExceptionWithTraceback`: a task's exception with its formatted
/// traceback, which pickles as `rebuild_exc(exc, tb)`.
pub(crate) struct ExceptionWithTraceback;

#[native(py, open, module = "multiprocessing.pool", firstlineno = 63, fields = ["exc", "tb"])]
impl ExceptionWithTraceback {
    #[native(signature = "(self, exc, tb)")]
    fn __init__(this: This, rt: &mut Rt, exc: Value, tb: Value) -> PyResult<()> {
        // tb = traceback.format_exception(type(exc), exc, tb)
        let traceback = TRACEBACK.get_for(rt, this.value())?;
        let kind = rt.type_of(exc).value(rt);
        let lines = protocol::call_method(rt, traceback, &FORMAT_EXCEPTION, &[kind, exc, tb], Value::NONE)?;
        // tb = ''.join(tb)
        let empty = string::from_str(rt, "")?;
        let text = protocol::call_method(rt, empty, &JOIN, &[lines], Value::NONE)?;
        protocol::setattr(rt, this.value(), &EXC, exc)?;
        // self.tb = '\n"""\n%s"""' % tb
        let template = string::from_str(rt, "\n\"\"\"\n%s\"\"\"")?;
        let quoted = arithmetic(rt, template, BinOp::Mod, text)?;
        protocol::setattr(rt, this.value(), &TB, quoted)
    }

    fn __reduce__(this: This, rt: &mut Rt) -> PyResult<Value> {
        // return rebuild_exc, (self.exc, self.tb)
        let rebuild = REBUILD_EXC.get_for(rt, this.value())?;
        let exc = protocol::getattr(rt, this.value(), &EXC)?;
        let tb = protocol::getattr(rt, this.value(), &TB)?;
        let args = tuple::from_slice(rt, &[exc, tb])?;
        tuple::from_slice(rt, &[rebuild, args])
    }
}

/// Builds `multiprocessing.pool` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let all = list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<list::List>::exact(all).expect("a fresh list");
    for name in ["Pool", "ThreadPool"] {
        let name = intern::intern_str(&mut vm.rt, name)?;
        list::append(&mut vm.rt, items, name)?;
    }
    bind(vm, target, "__all__", all)?;
    for name in ["collections", "itertools", "os", "queue", "threading", "time", "types", "warnings"] {
        let module = import(vm, name)?;
        bind(vm, target, name, module)?;
    }
    // `from . import util`
    let util = import(vm, "multiprocessing.util")?;
    bind(vm, target, "util", util)?;
    // `from . import get_context, TimeoutError`
    let package = import(vm, "multiprocessing")?;
    for name in ["get_context", "TimeoutError"] {
        let value = read(&mut vm.rt, package, name)?;
        bind(vm, target, name, value)?;
    }
    // `from .connection import wait`
    let connection = import(vm, "multiprocessing.connection")?;
    let wait = read(&mut vm.rt, connection, "wait")?;
    bind(vm, target, "wait", wait)?;
    for name in ["INIT", "RUN", "CLOSE", "TERMINATE"] {
        let value = intern::intern_str(&mut vm.rt, name)?;
        bind(vm, target, name, value)?;
    }
    // job_counter = itertools.count()
    let itertools = import(vm, "itertools")?;
    let count = read(&mut vm.rt, itertools, "count")?;
    let counter = objects::call::call(&mut vm.rt, count, &[], Value::NONE)?;
    bind(vm, target, "job_counter", counter)?;

    let class = ExceptionWithTraceback::PY.create(vm, target)?;
    bind(vm, target, "ExceptionWithTraceback", class)?;
    // Every function and class that stays Python, at its upstream line.
    members::instantiate(vm, target, &members::MULTIPROCESSING_POOL)?;
    // AsyncResult = ApplyResult
    let apply_result = read(&mut vm.rt, target.module, "ApplyResult")?;
    bind(vm, target, "AsyncResult", apply_result)?;
    reorder(vm, target.namespace, ORDER)
}
