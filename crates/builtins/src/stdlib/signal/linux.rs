//! Linux-only `_signal` entry points and the `signal.struct_siginfo` record.

use std::mem;
use std::time::{Duration, Instant};

use abi::Value;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::{Exc, MethodDef, NativeFn, PyResult, Rt, int};
use vm::{TypeKey, VmThread};

use super::{c_int, convert_mask, errno, error, seconds_nanos};
use crate::stdlib::release::{self, Detached};

/// Registry identity of Linux's `signal.struct_siginfo` result type.
pub static SIGINFO_TYPE: TypeKey = TypeKey::new("signal.struct_siginfo");

static FIELDS: &[StructSeqField] = &[
    StructSeqField::named("si_signo", Some("signal number")),
    StructSeqField::named("si_code", Some("signal code")),
    StructSeqField::named("si_errno", Some("errno associated with this signal")),
    StructSeqField::named("si_pid", Some("sending process ID")),
    StructSeqField::named("si_uid", Some("real user ID of sending process")),
    StructSeqField::named("si_status", Some("exit value or signal")),
    StructSeqField::named("si_band", Some("band event for SIGPOLL")),
];

/// Adds the functions, real-time bounds and record absent on macOS.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let ty = if let Some(ty) = vm.registered_type(&SIGINFO_TYPE) {
        ty
    } else {
        let ty = structseq::new_type(
            &mut vm.rt,
            &StructSeqSpec {
                name: "struct_siginfo",
                module: "signal",
                doc: Some(
                    "struct_siginfo: Result from sigwaitinfo or sigtimedwait.\n\nThis object may be accessed either as a tuple of\n(si_signo, si_code, si_errno, si_pid, si_uid, si_status, si_band),\nor via the attributes si_signo, si_code, and so on.",
                ),
                fields: FIELDS,
                n_in_sequence: 7,
                constructible: true,
            },
        )?;
        vm.register_type(&SIGINFO_TYPE, ty);
        ty
    };
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "struct_siginfo", value)?;
    for (name, number) in [
        ("SIGRTMIN", libc::SIGRTMIN()),
        ("SIGRTMAX", libc::SIGRTMAX()),
    ] {
        crate::module::add(
            vm,
            module,
            name,
            Value::int(i64::from(number)).expect("signal"),
        )?;
    }
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

fn siginfo(rt: &mut Rt, info: &libc::siginfo_t) -> PyResult<Value> {
    let mut values = [Value::NONE; 7];
    values[0] = Value::int(i64::from(info.si_signo)).expect("signal");
    values[1] = Value::int(i64::from(info.si_code)).expect("signal code");
    values[2] = Value::int(i64::from(info.si_errno)).expect("signal errno");
    // SAFETY: sigwaitinfo/sigtimedwait initialised the entire zeroed record. CPython
    // exposes these integer union views for all signal kinds, including SI_USER.
    let (pid, uid, status, band) = unsafe {
        (
            info.si_pid(),
            info.si_uid(),
            info.si_status(),
            info.si_band(),
        )
    };
    values[3] = int::from_i64(rt, i64::from(pid))?;
    values[4] = int::from_i64(rt, i64::from(uid))?;
    values[5] = int::from_i64(rt, i64::from(status))?;
    values[6] = int::from_i64(rt, band)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&SIGINFO_TYPE)
        .expect("signal record installed");
    structseq::new(&mut vm.rt, ty, &values)
}

fn sigwaitinfo(rt: &mut Rt, _module: Value, value: Value) -> PyResult<Value> {
    let mask = convert_mask(rt, value)?;
    // The wait runs with the GIL released; an interrupted one runs the signal handlers and
    // resumes (PEP 475).
    let waited = release::syscall(rt, || {
        // SAFETY: zero initialises unused union bytes as well as the public C fields.
        let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
        // SAFETY: mask is an initialised signal set and info is writable storage.
        let result = unsafe { libc::sigwaitinfo(&raw const mask, &raw mut info) };
        if result < 0 {
            return Err(release::errno());
        }
        // SAFETY: the record is plain data owned by this call.
        Ok(unsafe { Detached::new(info) })
    })?;
    match waited {
        Ok(info) => siginfo(rt, &info.into_inner()),
        Err(code) => Err(error(rt, code, None)),
    }
}

fn sigtimedwait(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let mask = convert_mask(rt, args[0])?;
    let timeout = seconds_nanos(rt, args[1])?;
    if timeout < 0 {
        return Err(rt.raise(Exc::ValueError, "timeout must be non-negative"));
    }
    let timeout = Duration::from_nanos(timeout as u64);
    let started = Instant::now();
    let mut remaining = timeout;
    loop {
        let delay = libc::timespec {
            tv_sec: remaining.as_secs() as libc::time_t,
            tv_nsec: libc::c_long::from(remaining.subsec_nanos()),
        };
        // The wait runs with the GIL released; an interrupted one runs the signal handlers
        // and resumes with the remaining time (PEP 475).
        let waited = release::released(rt, || {
            // SAFETY: zero initialises all C fields and any unused signal union bytes.
            let mut info: libc::siginfo_t = unsafe { mem::zeroed() };
            // SAFETY: both pointers describe initialised input or writable output storage.
            let result =
                unsafe { libc::sigtimedwait(&raw const mask, &raw mut info, &raw const delay) };
            if result < 0 {
                return Err(release::errno());
            }
            // SAFETY: the record is plain data owned by this call.
            Ok(unsafe { Detached::new(info) })
        });
        match waited {
            Ok(info) => return siginfo(rt, &info.into_inner()),
            Err(libc::EAGAIN) => return Ok(Value::NONE),
            Err(libc::EINTR) => {}
            Err(code) => return Err(error(rt, code, None)),
        }
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
        let Some(rest) = timeout
            .checked_sub(started.elapsed())
            .filter(|rest| !rest.is_zero())
        else {
            return Ok(Value::NONE);
        };
        remaining = rest;
    }
}

fn pidfd_send_signal(rt: &mut Rt, _module: Value, args: &[Value]) -> PyResult<Value> {
    let fd = c_int(rt, args[0])?;
    let number = c_int(rt, args[1])?;
    let info = args.get(2).copied().unwrap_or(Value::NONE);
    // Clinic converts flags before the implementation validates siginfo.
    let flags = match args.get(3) {
        Some(&value) => c_int(rt, value)?,
        None => 0,
    };
    if !info.is_none() {
        return Err(rt.raise(Exc::TypeError, "siginfo must be None"));
    }
    // SAFETY: pidfd_send_signal validates the scalar descriptor/flags in the kernel;
    // a null siginfo pointer selects the documented simple-signal form.
    let result = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            libc::c_long::from(fd),
            libc::c_long::from(number),
            std::ptr::null::<libc::siginfo_t>(),
            libc::c_long::from(flags),
        )
    };
    if result < 0 {
        return Err(error(rt, errno(), None));
    }
    // A signal sent to this process runs its handler before the next statement, as with
    // `raise_signal` and `pthread_kill` (CPython's eval breaker trips at the call's return).
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.service_poll()?;
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("sigwaitinfo", NativeFn::OneArg(sigwaitinfo))
        .with_doc("Wait synchronously until one of the signals in *sigset* is delivered.\n\nReturns a struct_siginfo containing information about the signal."),
    MethodDef::method("sigtimedwait", NativeFn::Positional { min: 2, max: 2, f: sigtimedwait })
        .with_doc("Like sigwaitinfo(), but with a timeout.\n\nThe timeout is specified in seconds, with floating-point numbers allowed."),
    MethodDef::method("pidfd_send_signal", NativeFn::Positional { min: 2, max: 4, f: pidfd_send_signal })
        .with_doc("Send a signal to a process referred to by a pid file descriptor."),
];
