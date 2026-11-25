//! `select.epoll` (Linux).

use core::cell::Cell;
use core::ffi::c_int;

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, list, native, tuple, typeops,
};
use vm::{TypeKey, VmThread};

use super::super::clinic::{bind_keywords as bind, required_c_int as c_int_arg};
use super::super::socket::{errno, time_ns, u32_mask};
use super::{check_signals, deadline_after, file_descriptor, milliseconds, os_error, remaining};
use crate::stdlib::release;

/// Registry identity of `select.epoll`.
pub static EPOLL_TYPE: TypeKey = TypeKey::new("select.epoll");

/// An owned epoll descriptor, `-1` once closed.
struct Epoll {
    fd: Cell<c_int>,
}

impl Drop for Epoll {
    fn drop(&mut self) {
        let descriptor = self.fd.replace(-1);
        if descriptor >= 0 {
            // SAFETY: the object owns this descriptor; closing it runs no Python code.
            unsafe { libc::close(descriptor) };
        }
    }
}

// SAFETY: Epoll holds one integer; Drop closes only its own descriptor, without Python.
unsafe impl native::NativeObject for Epoll {}

/// Registers `epoll` once per interpreter.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&EPOLL_TYPE).is_some() {
        return Ok(());
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "epoll",
            module: "select",
            doc: Some(
                "select.epoll(sizehint=-1, flags=0)\n\nReturns an epolling object\n\n  sizehint\n    The expected number of events to be registered.  It must be positive,\n    or -1 to use the default.  It is only used on older systems where\n    epoll_create1() is not available; otherwise it has no effect (though its\n    value is still checked).\n  flags\n    Deprecated and completely ignored.  However, when supplied, its value\n    must be 0 or select.EPOLL_CLOEXEC, otherwise OSError is raised.",
            ),
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&EPOLL_TYPE, ty);
    Ok(())
}

fn state<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Epoll> {
    native::get::<Epoll>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "descriptor requires a 'select.epoll' object but received a '{}'",
                rt.type_name(*this)
            ),
        )
    })
}

fn open_descriptor(rt: &mut Rt, this: Value) -> PyResult<c_int> {
    let descriptor = state(rt, &this)?.fd.get();
    if descriptor < 0 {
        return Err(rt.raise(Exc::ValueError, "I/O operation on closed epoll object"));
    }
    Ok(descriptor)
}

fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [sizehint, flags] = bind(rt, "epoll", args, names, ["sizehint", "flags"], 0)?;
    let sizehint = if sizehint.is_missing() {
        -1
    } else {
        c_int_arg(rt, sizehint)?
    };
    let flags = if flags.is_missing() {
        0
    } else {
        c_int_arg(rt, flags)?
    };
    if sizehint != -1 && sizehint <= 0 {
        return Err(rt.raise(Exc::ValueError, "negative sizehint"));
    }
    if flags != 0 && flags != libc::EPOLL_CLOEXEC {
        return Err(os_error(rt, libc::EINVAL));
    }
    // SAFETY: epoll_create1 takes a scalar flag.
    let descriptor = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if descriptor < 0 {
        return Err(super::last_error(rt));
    }
    let class = Gc::<Type>::downcast(class).expect("epoll.__new__ class");
    native::alloc(
        rt,
        class,
        Epoll {
            fd: Cell::new(descriptor),
        },
    )
}

fn fromfd(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let descriptor = file_descriptor(rt, value)?;
    let class = Gc::<Type>::downcast(class).expect("epoll.fromfd class");
    native::alloc(
        rt,
        class,
        Epoll {
            fd: Cell::new(descriptor),
        },
    )
}

fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = state(rt, &this)?.fd.replace(-1);
    // SAFETY: the object owned this descriptor and has forgotten it.
    if descriptor >= 0 && unsafe { libc::close(descriptor) } < 0 {
        return Err(super::last_error(rt));
    }
    Ok(Value::NONE)
}

fn closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(state(rt, &this)?.fd.get() < 0))
}

fn fileno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = open_descriptor(rt, this)?;
    Ok(Value::int(i64::from(descriptor)).expect("descriptor fits"))
}

fn control(rt: &mut Rt, this: Value, operation: c_int, target: c_int, events: u32) -> PyResult<()> {
    let descriptor = open_descriptor(rt, this)?;
    let mut event = libc::epoll_event {
        events,
        u64: target as u32 as u64,
    };
    // SAFETY: event is a readable epoll_event; the kernel validates both descriptors.
    if unsafe { libc::epoll_ctl(descriptor, operation, target, &raw mut event) } < 0 {
        return Err(os_error(rt, errno()));
    }
    Ok(())
}

const DEFAULT_MASK: u32 = (libc::EPOLLIN | libc::EPOLLPRI | libc::EPOLLOUT) as u32;

fn register(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, mask] = bind(rt, "register", args, names, ["fd", "eventmask"], 1)?;
    let target = file_descriptor(rt, fd)?;
    let mask = if mask.is_missing() {
        DEFAULT_MASK
    } else {
        u32_mask(rt, mask)?
    };
    control(rt, this, libc::EPOLL_CTL_ADD, target, mask)?;
    Ok(Value::NONE)
}

fn modify(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd, mask] = bind(rt, "modify", args, names, ["fd", "eventmask"], 2)?;
    let target = file_descriptor(rt, fd)?;
    let mask = u32_mask(rt, mask)?;
    control(rt, this, libc::EPOLL_CTL_MOD, target, mask)?;
    Ok(Value::NONE)
}

fn unregister(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [fd] = bind(rt, "unregister", args, names, ["fd"], 1)?;
    let target = file_descriptor(rt, fd)?;
    control(rt, this, libc::EPOLL_CTL_DEL, target, 0)?;
    Ok(Value::NONE)
}

/// `poll(timeout=None, maxevents=-1)`: `epoll_wait` with the GIL released.
fn poll(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [timeout, maximum] = bind(rt, "poll", args, names, ["timeout", "maxevents"], 0)?;
    open_descriptor(rt, this)?;
    let timeout = if timeout.is_missing() || timeout.is_none() {
        None
    } else {
        let nanoseconds = match time_ns(rt, timeout, 1_000_000_000) {
            Ok(nanoseconds) => nanoseconds,
            Err(error) => {
                if rt.catch(Exc::TypeError) {
                    return Err(super::super::socket::timeout_type_error(rt, timeout));
                }
                return Err(error);
            }
        };
        if nanoseconds.saturating_add(999_999).div_euclid(1_000_000) > i64::from(c_int::MAX) {
            return Err(rt.raise(Exc::OverflowError, "timeout is too large"));
        }
        (nanoseconds >= 0).then_some(nanoseconds)
    };
    let maximum = if maximum.is_missing() {
        -1
    } else {
        c_int_arg(rt, maximum)?
    };
    let maximum = if maximum == -1 {
        libc::FD_SETSIZE as c_int - 1
    } else if maximum < 1 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("maxevents must be greater than 0, got {maximum}"),
        ));
    } else {
        maximum
    };
    let mut events = vec![libc::epoll_event { events: 0, u64: 0 }; maximum as usize];
    let deadline = timeout.and_then(deadline_after);
    let mut wait = timeout.map_or(-1, milliseconds);
    let signal = if wait == 0 {
        None
    } else {
        release::interrupt_signal(rt)
    };
    let count = if let Some(signal) = signal {
        loop {
            let descriptor = native::get::<Epoll>(&this).map_or(-1, |epoll| epoll.fd.get());
            match release::poll_fd_interruptible(rt, descriptor, libc::POLLIN, deadline, &signal)? {
                Ok(false) => break 0,
                Err(code) => return Err(os_error(rt, code)),
                Ok(true) => {}
            }
            let descriptor = native::get::<Epoll>(&this).map_or(-1, |epoll| epoll.fd.get());
            let result = release::released(rt, || {
                // SAFETY: events is writable for `maximum` records.
                release::check(unsafe {
                    libc::epoll_wait(descriptor, events.as_mut_ptr(), maximum, 0)
                })
            });
            match result {
                Ok(count) if count > 0 => break count as usize,
                Ok(_) => {
                    if deadline.is_some_and(|deadline| remaining(deadline).is_none()) {
                        break 0;
                    }
                }
                Err(libc::EINTR) => check_signals(rt)?,
                Err(code) => return Err(os_error(rt, code)),
            }
        }
    } else {
        loop {
            // Read afresh: another thread may close the object while this one waits.
            let descriptor = native::get::<Epoll>(&this).map_or(-1, |epoll| epoll.fd.get());
            let result = release::released(rt, || {
                // SAFETY: events is writable for `maximum` records.
                release::check(unsafe {
                    libc::epoll_wait(descriptor, events.as_mut_ptr(), maximum, wait)
                })
            });
            let code = match result {
                Ok(count) => break count as usize,
                Err(code) => code,
            };
            if code != libc::EINTR {
                return Err(os_error(rt, code));
            }
            check_signals(rt)?;
            if let Some(deadline) = deadline {
                match remaining(deadline) {
                    Some(left) => wait = milliseconds(left),
                    None => break 0,
                }
            }
        }
    };
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    for event in &events[..count] {
        let target = event.u64 as u32 as i32;
        let mask = event.events;
        let pair = tuple::from_slice(
            rt,
            &[
                Value::int(i64::from(target)).expect("descriptor fits"),
                Value::int(i64::from(mask)).expect("event mask fits"),
            ],
        )?;
        list::append(rt, items, pair)?;
    }
    Ok(result)
}

fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    open_descriptor(rt, this)?;
    Ok(this)
}

fn exit(rt: &mut Rt, this: Value, _args: &[Value]) -> PyResult<Value> {
    close(rt, this)
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("close", NativeFn::NoArgs(close)).with_doc(
        "close($self, /)\n--\n\nClose the epoll control file descriptor.\n\nFurther operations on the epoll object will raise an exception.",
    ),
    MethodDef::getter("closed", closed).with_doc("True if the epoll handler is closed"),
    MethodDef::method("fileno", NativeFn::NoArgs(fileno))
        .with_doc("fileno($self, /)\n--\n\nReturn the epoll control file descriptor."),
    MethodDef::class_method("fromfd", NativeFn::OneArg(fromfd))
        .with_doc("fromfd($type, fd, /)\n--\n\nCreate an epoll object from a given control fd."),
    MethodDef::method("register", NativeFn::Keywords(register)).with_doc(
        "register($self, /, fd,\n         eventmask=select.EPOLLIN | select.EPOLLPRI | select.EPOLLOUT)\n--\n\nRegisters a new fd or raises an OSError if the fd is already registered.",
    ),
    MethodDef::method("modify", NativeFn::Keywords(modify)).with_doc(
        "modify($self, /, fd, eventmask)\n--\n\nModify event mask for a registered file descriptor.",
    ),
    MethodDef::method("unregister", NativeFn::Keywords(unregister)).with_doc(
        "unregister($self, /, fd)\n--\n\nRemove a registered file descriptor from the epoll object.",
    ),
    MethodDef::method("poll", NativeFn::Keywords(poll)).with_doc(
        "poll($self, /, timeout=None, maxevents=-1)\n--\n\nWait for events on the epoll file descriptor.\n\nReturns a list containing any descriptors that have events to report,\nas a list of (fd, events) 2-tuples.",
    ),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)),
    MethodDef::method("__exit__", NativeFn::Positional { min: 0, max: 3, f: exit }),
];
