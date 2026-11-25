//! `select.poll` objects: a registration table polled with `poll(2)`.

use core::cell::{Cell, RefCell};
use core::ffi::c_int;

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, list, native, tuple, typeops,
};
use vm::{TypeKey, VmThread};

use super::{
    check_signals, deadline_after, file_descriptor, milliseconds, os_error, remaining, time_ns,
};
use crate::stdlib::release;

/// Registry identity of `select.poll`.
pub static POLL_TYPE: TypeKey = TypeKey::new("select.poll");

/// Registered descriptors in insertion order, with their event masks.
struct Poll {
    registrations: RefCell<Vec<(c_int, i16)>>,
    running: Cell<bool>,
}

// SAFETY: Poll holds integers only; no GC edges and nothing to release beyond Rust memory.
// RefCell borrows are never held across allocation or Python code.
unsafe impl native::NativeObject for Poll {
    fn external_bytes(&self) -> usize {
        self.registrations.borrow().capacity() * size_of::<(c_int, i16)>()
    }
}

/// Registers the `poll` type, which only `select.poll()` instantiates.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&POLL_TYPE).is_some() {
        return Ok(());
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "poll",
            module: "select",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: METHODS,
        },
        &[],
    )?;
    vm.register_type(&POLL_TYPE, ty);
    Ok(())
}

/// `select.poll()`: a new, empty polling object.
pub(super) fn new_poll(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native functions run only in a VmThread, whose Rt is its first field.
    let ty = unsafe { VmThread::from_rt(rt) }
        .registered_type(&POLL_TYPE)
        .expect("select initialized");
    native::alloc(
        rt,
        ty,
        Poll {
            registrations: RefCell::new(Vec::new()),
            running: Cell::new(false),
        },
    )
}

fn state<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Poll> {
    native::get::<Poll>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "descriptor requires a 'select.poll' object but received a '{}'",
                rt.type_name(*this)
            ),
        )
    })
}

fn event_mask(rt: &mut Rt, value: Value) -> PyResult<i16> {
    let mask = super::super::clinic::bounded_unsigned(rt, value, u64::from(u16::MAX), "unsigned short")?;
    Ok(mask as u16 as i16)
}

fn store(rt: &mut Rt, this: Value, descriptor: c_int, mask: i16) -> PyResult<()> {
    let poll = state(rt, &this)?;
    {
        let mut registrations = poll.registrations.borrow_mut();
        match registrations.iter_mut().find(|entry| entry.0 == descriptor) {
            Some(entry) => entry.1 = mask,
            None => registrations.push((descriptor, mask)),
        }
    }
    native::sync_external::<Poll>(rt, &this);
    Ok(())
}

fn register(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    state(rt, &this)?;
    let descriptor = file_descriptor(rt, args[0])?;
    let mask = match args.get(1) {
        Some(&value) => event_mask(rt, value)?,
        None => libc::POLLIN | libc::POLLPRI | libc::POLLOUT,
    };
    store(rt, this, descriptor, mask)?;
    Ok(Value::NONE)
}

fn modify(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let poll = state(rt, &this)?;
    let descriptor = file_descriptor(rt, args[0])?;
    let mask = event_mask(rt, args[1])?;
    let known = poll
        .registrations
        .borrow()
        .iter()
        .any(|entry| entry.0 == descriptor);
    if !known {
        return Err(os_error(rt, libc::ENOENT));
    }
    store(rt, this, descriptor, mask)?;
    Ok(Value::NONE)
}

fn unregister(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let poll = state(rt, &this)?;
    let descriptor = file_descriptor(rt, value)?;
    let removed = {
        let mut registrations = poll.registrations.borrow_mut();
        let position = registrations.iter().position(|entry| entry.0 == descriptor);
        position.map(|position| registrations.remove(position))
    };
    if removed.is_none() {
        let key = Value::int(i64::from(descriptor)).expect("descriptor fits");
        return Err(rt.raise(Exc::KeyError, objects::ErrArg::Value(key)));
    }
    native::sync_external::<Poll>(rt, &this);
    Ok(Value::NONE)
}

/// Converts the `poll()` timeout (milliseconds); `None` or negative means infinite.
fn timeout(rt: &mut Rt, args: &[Value]) -> PyResult<Option<i64>> {
    let Some(&value) = args.first() else {
        return Ok(None);
    };
    if value.is_none() {
        return Ok(None);
    }
    let nanoseconds = match time_ns(rt, value, 1_000_000) {
        Ok(nanoseconds) => nanoseconds,
        Err(error) => {
            if rt.catch(Exc::TypeError) {
                return Err(super::super::socket::timeout_type_error(rt, value));
            }
            return Err(error);
        }
    };
    if nanoseconds < 0 {
        return Ok(None);
    }
    if nanoseconds
        .saturating_add(1_000_000 - 1)
        .div_euclid(1_000_000)
        > i64::from(c_int::MAX)
    {
        return Err(rt.raise(Exc::OverflowError, "Timeout value too large"));
    }
    Ok(Some(nanoseconds))
}

/// `poll([timeout])`: releases the GIL when waiting; `running` makes a concurrent call from
/// another thread raise `RuntimeError`, as in CPython.
fn poll(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let poll = state(rt, &this)?;
    let timeout = timeout(rt, args)?;
    if poll.running.get() {
        return Err(rt.raise(Exc::RuntimeError, "concurrent poll() invocation"));
    }
    let deadline = timeout.and_then(deadline_after);
    let mut wait = timeout.map_or(-1, milliseconds);
    let signal = if wait == 0 {
        None
    } else {
        let signal = release::interrupt_signal(rt);
        if signal.is_some() {
            check_signals(rt)?;
        }
        signal
    };
    let wake_fd = signal.as_deref().and_then(|signal| signal.wake_fd());
    let slice_fallback = signal.is_some() && wake_fd.is_none();
    let mut inline = [libc::pollfd {
        fd: 0,
        events: 0,
        revents: 0,
    }; 9];
    let mut heap;
    let (entries, user_len) = {
        let registrations = poll.registrations.borrow();
        let user_len = registrations.len();
        let total = user_len + usize::from(wake_fd.is_some());
        let to_entry = |&(fd, events)| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let entries = if total <= inline.len() {
            let entries = &mut inline[..total];
            for (entry, registration) in entries[..user_len].iter_mut().zip(registrations.iter()) {
                *entry = to_entry(registration);
            }
            entries
        } else {
            heap = Vec::with_capacity(total);
            heap.extend(registrations.iter().map(to_entry));
            if wake_fd.is_some() {
                heap.push(libc::pollfd {
                    fd: 0,
                    events: 0,
                    revents: 0,
                });
            }
            heap.as_mut_slice()
        };
        if let Some(fd) = wake_fd {
            entries[user_len] = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
        }
        (entries, user_len)
    };
    poll.running.set(true);
    let outcome = loop {
        let step = if slice_fallback {
            if wait < 0 {
                release::FALLBACK_SLICE_MS
            } else {
                wait.min(release::FALLBACK_SLICE_MS)
            }
        } else {
            wait
        };
        let mut syscall = || {
            // SAFETY: entries is a writable array of entries.len() pollfd records.
            release::check(unsafe {
                libc::poll(entries.as_mut_ptr(), entries.len() as libc::nfds_t, step)
            })
        };
        let result = if step == 0 {
            syscall()
        } else {
            release::released(rt, syscall)
        };
        match result {
            Ok(count) => {
                if wake_fd.is_some() && entries[user_len].revents != 0 {
                    if let Err(error) = check_signals(rt) {
                        poll.running.set(false);
                        return Err(error);
                    }
                    if let Some(signal) = signal.as_deref() {
                        signal.drain_if_idle();
                    }
                    entries[user_len].revents = 0;
                    if count > 1 {
                        break Ok(());
                    }
                } else if count == 0 && slice_fallback {
                    if let Err(error) = check_signals(rt) {
                        poll.running.set(false);
                        return Err(error);
                    }
                } else {
                    break Ok(());
                }
            }
            Err(libc::EINTR) => {
                if let Err(error) = check_signals(rt) {
                    poll.running.set(false);
                    return Err(error);
                }
            }
            Err(code) => break Err(code),
        }
        if let Some(deadline) = deadline {
            if let Some(left) = remaining(deadline) {
                wait = milliseconds(left);
            } else {
                for entry in &mut entries[..user_len] {
                    entry.revents = 0;
                }
                break Ok(());
            }
        }
    };
    poll.running.set(false);
    if let Err(code) = outcome {
        return Err(os_error(rt, code));
    }
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    for entry in entries[..user_len]
        .iter()
        .filter(|entry| entry.revents != 0)
    {
        let pair = tuple::from_slice(
            rt,
            &[
                Value::int(i64::from(entry.fd)).expect("descriptor fits"),
                Value::int(i64::from(entry.revents as u16)).expect("event mask fits"),
            ],
        )?;
        list::append(rt, items, pair)?;
    }
    Ok(result)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("register", NativeFn::Positional { min: 1, max: 2, f: register }).with_doc(
        "register($self, fd,\n         eventmask=select.POLLIN | select.POLLPRI | select.POLLOUT, /)\n--\n\nRegister a file descriptor with the polling object.\n\n  fd\n    either an integer, or an object with a fileno() method returning an int\n  eventmask\n    an optional bitmask describing the type of events to check for",
    ),
    MethodDef::method("modify", NativeFn::Positional { min: 2, max: 2, f: modify }).with_doc(
        "modify($self, fd, eventmask, /)\n--\n\nModify an already registered file descriptor.\n\n  fd\n    either an integer, or an object with a fileno() method returning\n    an int\n  eventmask\n    a bitmask describing the type of events to check for",
    ),
    MethodDef::method("unregister", NativeFn::OneArg(unregister)).with_doc(
        "unregister($self, fd, /)\n--\n\nRemove a file descriptor being tracked by the polling object.",
    ),
    MethodDef::method("poll", NativeFn::Positional { min: 0, max: 1, f: poll }).with_doc(
        "poll($self, timeout=None, /)\n--\n\nPolls the set of registered file descriptors.\n\n  timeout\n    The maximum time to wait in milliseconds, or else None (or a negative\n    value) to wait indefinitely.\n\nReturns a list containing any descriptors that have events or errors to\nreport, as a list of (fd, event) tuples.",
    ),
];
