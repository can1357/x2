//! `multiprocessing.popen_fork`: the port of the pinned library's
//! `multiprocessing/popen_fork.py` (ADR 0217).
//!
//! `Popen` is a `#[native(py, open)]` class (ADR 0218) following upstream line by line over
//! the instance attributes upstream keeps (`returncode`, `finalizer`, `pid`, `sentinel`),
//! reading `os`, `signal`, `atexit` and `util` as module globals at call time.
//!
//! The one departure is in `_launch`: the source imports `multiprocessing.resource_tracker`
//! at every launch to set `_fork_intent.preserve_fd` around the fork, which tells the tracker's
//! at-fork handler (registered by that module's import) to keep its inherited fd in the
//! child. While the tracker module was never imported no such handler exists and the flag
//! has no reader, so the port sets it only when the module is in `sys.modules`: a forked
//! pool no longer imports the tracker, `spawn`, `runpy`, `json` and `base64`.

use abi::Value;
use objects::compare::RichOp;
use objects::{Exc, Gc, PyResult, Rt, compare, container, intern, list, number, tuple};
use vm::{StateKey, VmThread};
use vm::binding::protocol::{self, Global, Name};
use vm::binding::{This, native};
use vm::import::{LibraryPort, PortModule};

use crate::stdlib::port::reorder;
use crate::stdlib::threading::{bind, import};

/// The port, registered by `stdlib::register`.
pub static PORT: LibraryPort = LibraryPort {
    name: "multiprocessing.popen_fork",
    doc: None,
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order its source binds them.
const ORDER: &[&str] = &["atexit", "os", "signal", "util", "__all__", "Popen"];

/// The module the tracker's fork intent lives in.
const RESOURCE_TRACKER: &str = "multiprocessing.resource_tracker";

/// The unmodified `os.waitpid` captured when the port initialized.
static ORIGINAL_WAITPID: StateKey = StateKey::new("multiprocessing.popen_fork.waitpid");

static OS: Global = Global::new("multiprocessing.popen_fork", "os");
static SIGNAL: Global = Global::new("multiprocessing.popen_fork", "signal");
static ATEXIT: Global = Global::new("multiprocessing.popen_fork", "atexit");
static UTIL: Global = Global::new("multiprocessing.popen_fork", "util");

static RETURNCODE: Name = Name::new("returncode");
static FINALIZER: Name = Name::new("finalizer");
static PID: Name = Name::new("pid");
static SENTINEL: Name = Name::new("sentinel");
static LAUNCH: Name = Name::new("_launch");
static POLL: Name = Name::new("poll");
static WAIT: Name = Name::new("wait");
static SEND_SIGNAL: Name = Name::new("_send_signal");
static FLUSH_STD_STREAMS: Name = Name::new("_flush_std_streams");
static WAITPID: Name = Name::new("waitpid");
static WAITSTATUS_TO_EXITCODE: Name = Name::new("waitstatus_to_exitcode");
static WNOHANG: Name = Name::new("WNOHANG");
static KILL: Name = Name::new("kill");
static FORK: Name = Name::new("fork");
static PIPE: Name = Name::new("pipe");
static CLOSE: Name = Name::new("close");
static EXIT: Name = Name::new("_exit");
static CLEAR: Name = Name::new("_clear");
static REGISTER: Name = Name::new("register");
static RUN_EXITFUNCS: Name = Name::new("_run_exitfuncs");
static EXIT_FUNCTION: Name = Name::new("_exit_function");
static BOOTSTRAP: Name = Name::new("_bootstrap");
static PARENT_SENTINEL: Name = Name::new("parent_sentinel");
static FINALIZE: Name = Name::new("Finalize");
static CLOSE_FDS: Name = Name::new("close_fds");
static FORK_INTENT: Name = Name::new("_fork_intent");
static PRESERVE_FD: Name = Name::new("preserve_fd");
static TIMEOUT: Name = Name::new("timeout");
static SIGINT: Name = Name::new("SIGINT");
static SIGTERM: Name = Name::new("SIGTERM");
static SIGKILL: Name = Name::new("SIGKILL");
static CONTEXT: Name = Name::new("__context__");
static MODULES: Name = Name::new("modules");
static GET: Name = Name::new("get");

/// The small int `value`.
fn small(value: i64) -> Value {
    Value::int(value).expect("a small int")
}

/// The exception raised while `pending` was being handled gets `pending` as its
/// `__context__`, as the interpreter chains an exception raised in a `finally`; the new
/// exception stays pending.
fn chain(rt: &mut Rt, pending: Value) -> objects::Raised {
    let raised = rt.take_exception();
    if raised != pending && protocol::setattr(rt, raised, &CONTEXT, pending).is_err() {
        // The chaining itself must not replace the exception being raised.
        rt.clear_exception();
    }
    rt.raise_value(raised)
}

/// `try: body finally: then`: `then` runs on every exit; its exception replaces `body`'s
/// (chained to it), else `body`'s result or exception stands.
fn finally<R>(
    rt: &mut Rt,
    body: impl FnOnce(&mut Rt) -> PyResult<R>,
    then: impl FnOnce(&mut Rt) -> PyResult<()>,
) -> PyResult<R> {
    match body(rt) {
        Ok(value) => then(rt).map(|()| value),
        Err(_) => {
            let pending = rt.take_exception();
            match then(rt) {
                Ok(()) => Err(rt.raise_value(pending)),
                Err(_) => Err(chain(rt, pending)),
            }
        }
    }
}

/// `_fork_intent` of `multiprocessing.resource_tracker` when that module is imported, else
/// `None` (no at-fork handler reads the intent).
fn fork_intent(rt: &mut Rt) -> PyResult<Option<Value>> {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    let vm = unsafe { VmThread::from_rt(rt) };
    // sys.modules.get('multiprocessing.resource_tracker')
    let sys = import(vm, "sys")?;
    let modules = protocol::getattr(&mut vm.rt, sys, &MODULES)?;
    let key = intern::intern_str(&mut vm.rt, RESOURCE_TRACKER)?;
    let module = protocol::call_method(&mut vm.rt, modules, &GET, &[key], Value::NONE)?;
    if module.is_none() {
        return Ok(None);
    }
    protocol::getattr(&mut vm.rt, module, &FORK_INTENT).map(Some)
}

/// `multiprocessing.popen_fork.Popen`.
pub(crate) struct Popen;

#[native(py, open, module = "multiprocessing.popen_fork", firstlineno = 13,
         fields = ["finalizer", "pid", "returncode", "sentinel"])]
impl Popen {
    #[native(attr)]
    fn method(rt: &mut Rt) -> PyResult<Value> {
        intern::intern_str(rt, "fork")
    }

    fn __init__(this: This, rt: &mut Rt, process_obj: Value) -> PyResult<()> {
        let this = this.value();
        let util = UTIL.get_for(rt, this)?;
        protocol::call_method(rt, util, &FLUSH_STD_STREAMS, &[], Value::NONE)?;
        protocol::setattr(rt, this, &RETURNCODE, Value::NONE)?;
        protocol::setattr(rt, this, &FINALIZER, Value::NONE)?;
        protocol::call_method(rt, this, &LAUNCH, &[process_obj], Value::NONE)?;
        Ok(())
    }

    fn duplicate_for_child(this: This, fd: Value) -> Value {
        let _ = this;
        fd
    }

    #[native(signature = "(self, flag=1)")]
    fn poll(this: This, rt: &mut Rt, flag: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        let returncode = protocol::getattr(rt, this, &RETURNCODE)?;
        if !returncode.is_none() {
            return Ok(returncode);
        }
        // The default is `os.WNOHANG` as the class statement evaluated it.
        let flag = flag.unwrap_or(small(i64::from(libc::WNOHANG)));
        let os = OS.get_for(rt, this)?;
        let pid = protocol::getattr(rt, this, &PID)?;
        if flag.is_int()
            && flag.as_int() == i64::from(libc::WNOHANG)
            && pid.is_int()
            && let Ok(pid_t) = libc::pid_t::try_from(pid.as_int())
            && pid_t > 0
        {
            // SAFETY: natives run in the VmThread whose runtime they receive.
            let orig = unsafe { VmThread::from_rt(rt) }.state(&ORIGINAL_WAITPID);
            if !orig.is_unbound() && protocol::getattr(rt, os, &WAITPID)? == orig {
                let mut child_status: libc::c_int = 0;
                let waited = loop {
                    // SAFETY: `child_status` is writable; `pid_t` and `WNOHANG` are scalars.
                    let result = unsafe { libc::waitpid(pid_t, &raw mut child_status, libc::WNOHANG) };
                    if result >= 0 {
                        break Ok(result);
                    }
                    let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if err == libc::EINTR {
                        // SAFETY: natives run in the VmThread whose runtime they receive.
                        unsafe { VmThread::from_rt(rt) }.service_poll()?;
                        continue;
                    }
                    break Err(err);
                };
                match waited {
                    Ok(child) if child == pid_t => {
                        let status = small(i64::from(child_status));
                        let code = protocol::call_method(
                            rt,
                            os,
                            &WAITSTATUS_TO_EXITCODE,
                            &[status],
                            Value::NONE,
                        )?;
                        protocol::setattr(rt, this, &RETURNCODE, code)?;
                        return protocol::getattr(rt, this, &RETURNCODE);
                    }
                    Ok(_) | Err(_) => return Ok(Value::NONE),
                }
            }
        }
        let waited = match protocol::call_method(rt, os, &WAITPID, &[pid, flag], Value::NONE) {
            Ok(waited) => waited,
            // Child process not yet created. See #1731717 (errno ECHILD).
            Err(_) if rt.catch(Exc::OSError) => return Ok(Value::NONE),
            Err(raised) => return Err(raised),
        };
        let (child, status) = unpack_pair(rt, waited)?;
        let pid = protocol::getattr(rt, this, &PID)?;
        if compare::compare_bool(rt, child, pid, RichOp::Eq)? {
            let code = protocol::call_method(rt, os, &WAITSTATUS_TO_EXITCODE, &[status], Value::NONE)?;
            protocol::setattr(rt, this, &RETURNCODE, code)?;
        }
        protocol::getattr(rt, this, &RETURNCODE)
    }

    #[native(signature = "(self, timeout=None)")]
    fn wait(this: This, rt: &mut Rt, timeout: Option<Value>) -> PyResult<Value> {
        let this = this.value();
        let returncode = protocol::getattr(rt, this, &RETURNCODE)?;
        if !returncode.is_none() {
            return Ok(returncode);
        }
        let timeout = timeout.unwrap_or(Value::NONE);
        if !timeout.is_none() {
            // from multiprocessing.connection import wait
            // SAFETY: natives run in the VmThread whose runtime they receive.
            let vm = unsafe { VmThread::from_rt(rt) };
            let connection = import(vm, "multiprocessing.connection")?;
            let wait = protocol::getattr(&mut vm.rt, connection, &WAIT)?;
            let sentinel = protocol::getattr(&mut vm.rt, this, &SENTINEL)?;
            let sentinels = list::from_slice(&mut vm.rt, &[sentinel])?;
            let ready = objects::call::call(&mut vm.rt, wait, &[sentinels, timeout], Value::NONE)?;
            if !number::truthy(&mut vm.rt, ready)? {
                return Ok(Value::NONE);
            }
        }
        // This shouldn't block if wait() returned successfully.
        let zero = Value::from_f64(0.0);
        let flag = if compare::compare_bool(rt, timeout, zero, RichOp::Eq)? {
            let os = OS.get_for(rt, this)?;
            protocol::getattr(rt, os, &WNOHANG)?
        } else {
            small(0)
        };
        protocol::call_method(rt, this, &POLL, &[flag], Value::NONE)
    }

    fn _send_signal(this: This, rt: &mut Rt, sig: Value) -> PyResult<()> {
        let this = this.value();
        if !protocol::getattr(rt, this, &RETURNCODE)?.is_none() {
            return Ok(());
        }
        let os = OS.get_for(rt, this)?;
        let pid = protocol::getattr(rt, this, &PID)?;
        match protocol::call_method(rt, os, &KILL, &[pid, sig], Value::NONE) {
            Ok(_) => Ok(()),
            Err(_) if rt.catch(Exc::ProcessLookupError) => Ok(()),
            Err(raised) if !rt.pending_matches(Exc::OSError) => Err(raised),
            Err(_) => {
                let pending = rt.take_exception();
                // if self.wait(timeout=0.1) is None: raise
                let keyword = TIMEOUT.get(rt)?;
                let names = tuple::from_slice(rt, &[keyword])?;
                let waited = match protocol::call_method(rt, this, &WAIT, &[Value::from_f64(0.1)], names) {
                    Ok(waited) => waited,
                    Err(_) => return Err(chain(rt, pending)),
                };
                if waited.is_none() { Err(rt.raise_value(pending)) } else { Ok(()) }
            }
        }
    }

    fn interrupt(this: This, rt: &mut Rt) -> PyResult<()> {
        send_named_signal(rt, this.value(), &SIGINT)
    }

    fn terminate(this: This, rt: &mut Rt) -> PyResult<()> {
        send_named_signal(rt, this.value(), &SIGTERM)
    }

    fn kill(this: This, rt: &mut Rt) -> PyResult<()> {
        send_named_signal(rt, this.value(), &SIGKILL)
    }

    fn _launch(this: This, rt: &mut Rt, process_obj: Value) -> PyResult<()> {
        let this = this.value();
        let os = OS.get_for(rt, this)?;
        // parent_r, child_w = os.pipe(); child_r, parent_w = os.pipe()
        let first = protocol::call_method(rt, os, &PIPE, &[], Value::NONE)?;
        let (parent_r, child_w) = unpack_pair(rt, first)?;
        let second = protocol::call_method(rt, os, &PIPE, &[], Value::NONE)?;
        let (child_r, parent_w) = unpack_pair(rt, second)?;
        // gh-146313: Tell the resource tracker's at-fork handler to keep the inherited pipe fd
        // so this child reuses the parent's tracker (gh-80849): only an imported tracker has
        // that handler.
        let intent = fork_intent(rt)?;
        if let Some(intent) = intent {
            protocol::setattr(rt, intent, &PRESERVE_FD, Value::TRUE)?;
        }
        let pid = finally(
            rt,
            |rt| protocol::call_method(rt, os, &FORK, &[], Value::NONE),
            // Reset in both parent and child so the flag does not leak into a subsequent raw
            // os.fork() or nested Process launch.
            |rt| match intent {
                Some(intent) => protocol::setattr(rt, intent, &PRESERVE_FD, Value::FALSE),
                None => Ok(()),
            },
        )?;
        protocol::setattr(rt, this, &PID, pid)?;
        let pid = protocol::getattr(rt, this, &PID)?;
        if compare::compare_bool(rt, pid, small(0), RichOp::Eq)? {
            return child(rt, this, os, process_obj, [parent_r, parent_w, child_r]);
        }
        protocol::call_method(rt, os, &CLOSE, &[child_w], Value::NONE)?;
        protocol::call_method(rt, os, &CLOSE, &[child_r], Value::NONE)?;
        // self.finalizer = util.Finalize(self, util.close_fds, (parent_r, parent_w,))
        let util = UTIL.get_for(rt, this)?;
        let close_fds = protocol::getattr(rt, util, &CLOSE_FDS)?;
        let fds = tuple::from_slice(rt, &[parent_r, parent_w])?;
        let finalizer = protocol::call_method(rt, util, &FINALIZE, &[this, close_fds, fds], Value::NONE)?;
        protocol::setattr(rt, this, &FINALIZER, finalizer)?;
        protocol::setattr(rt, this, &SENTINEL, parent_r)
    }

    fn close(this: This, rt: &mut Rt) -> PyResult<()> {
        let finalizer = protocol::getattr(rt, this.value(), &FINALIZER)?;
        if !finalizer.is_none() {
            objects::call::call(rt, finalizer, &[], Value::NONE)?;
        }
        Ok(())
    }
}

/// `self._send_signal(signal.<name>)`.
fn send_named_signal(rt: &mut Rt, this: Value, name: &'static Name) -> PyResult<()> {
    let signal = SIGNAL.get_for(rt, this)?;
    let sig = protocol::getattr(rt, signal, name)?;
    protocol::call_method(rt, this, &SEND_SIGNAL, &[sig], Value::NONE).map(drop)
}

/// `a, b = value` (`os.pipe()`, `os.waitpid()`), with the interpreter's errors for another
/// length.
fn unpack_pair(rt: &mut Rt, value: Value) -> PyResult<(Value, Value)> {
    if let Some(pair) = Gc::<tuple::Tuple>::exact(value)
        && let [a, b] = *tuple::as_slice(&pair)
    {
        return Ok((a, b));
    }
    let iterator = container::iter(rt, value)?;
    let mut items = [Value::NONE; 2];
    for (index, item) in items.iter_mut().enumerate() {
        let Some(next) = container::next(rt, iterator)? else {
            let message = format!("not enough values to unpack (expected 2, got {index})");
            return Err(rt.raise(Exc::ValueError, message));
        };
        *item = next;
    }
    if container::next(rt, iterator)?.is_some() {
        return Err(rt.raise(Exc::ValueError, "too many values to unpack (expected 2)"));
    }
    Ok((items[0], items[1]))
}

/// The child's side of `_launch`: runs the process object and leaves with its exit code,
/// never returning (an exception from the exit functions propagates, as the source's).
fn child(
    rt: &mut Rt,
    this: Value,
    os: Value,
    process_obj: Value,
    [parent_r, parent_w, child_r]: [Value; 3],
) -> PyResult<()> {
    let atexit = ATEXIT.get_for(rt, this)?;
    let mut code = small(1);
    let ran = (|| -> PyResult<Value> {
        protocol::call_method(rt, atexit, &CLEAR, &[], Value::NONE)?;
        let util = UTIL.get_for(rt, this)?;
        let exit_function = protocol::getattr(rt, util, &EXIT_FUNCTION)?;
        protocol::call_method(rt, atexit, &REGISTER, &[exit_function], Value::NONE)?;
        protocol::call_method(rt, os, &CLOSE, &[parent_r], Value::NONE)?;
        protocol::call_method(rt, os, &CLOSE, &[parent_w], Value::NONE)?;
        let keyword = PARENT_SENTINEL.get(rt)?;
        let names = tuple::from_slice(rt, &[keyword])?;
        protocol::call_method(rt, process_obj, &BOOTSTRAP, &[child_r], names)
    })();
    let pending = match ran {
        Ok(value) => {
            code = value;
            None
        }
        Err(_) => Some(rt.take_exception()),
    };
    // finally: atexit._run_exitfuncs(); os._exit(code)
    let exited = protocol::call_method(rt, atexit, &RUN_EXITFUNCS, &[], Value::NONE)
        .and_then(|_| protocol::call_method(rt, os, &EXIT, &[code], Value::NONE));
    match (exited, pending) {
        (Ok(_), None) => Ok(()),
        (Ok(_), Some(pending)) => Err(rt.raise_value(pending)),
        (Err(raised), None) => Err(raised),
        (Err(_), Some(pending)) => Err(chain(rt, pending)),
    }
}

/// Builds `multiprocessing.popen_fork` in the upstream order of its module body.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    for name in ["atexit", "os", "signal"] {
        let module = import(vm, name)?;
        if name == "os"
            && let Ok(waitpid) = protocol::getattr(&mut vm.rt, module, &WAITPID)
        {
            vm.set_state(&ORIGINAL_WAITPID, waitpid);
        }
        bind(vm, target, name, module)?;
    }
    // from . import util
    let util = import(vm, "multiprocessing.util")?;
    bind(vm, target, "util", util)?;
    let all = list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<list::List>::exact(all).expect("a fresh list");
    let name = intern::intern_str(&mut vm.rt, "Popen")?;
    list::append(&mut vm.rt, items, name)?;
    bind(vm, target, "__all__", all)?;
    let class = Popen::PY.create(vm, target)?;
    bind(vm, target, "Popen", class)?;
    reorder(vm, target.namespace, ORDER)
}
