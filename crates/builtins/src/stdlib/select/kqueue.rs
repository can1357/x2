//! `select.kqueue` and `select.kevent` (macOS).

use core::cell::Cell;
use core::cmp::Ordering;
use core::ffi::c_int;
use core::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use abi::Value;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, int, list, native, number, string,
    tuple, typeops,
};
use vm::{TypeKey, VmThread};

use super::{check_signals, deadline_after, file_descriptor, os_error, remaining, sequence};
use crate::stdlib::release;

/// Registry identity of `select.kqueue`.
pub static KQUEUE_TYPE: TypeKey = TypeKey::new("select.kqueue");
/// Registry identity of `select.kevent`.
pub static KEVENT_TYPE: TypeKey = TypeKey::new("select.kevent");

const KQUEUE_DOC: &str = "Kqueue syscall wrapper.\n\nFor example, to start watching a socket for input:\n>>> kq = kqueue()\n>>> sock = socket()\n>>> sock.connect((host, port))\n>>> kq.control([kevent(sock, KQ_FILTER_WRITE, KQ_EV_ADD)], 0)\n\nTo wait one second for it to become writeable:\n>>> kq.control(None, 1, 1000)\n\nTo stop listening:\n>>> kq.control([kevent(sock, KQ_FILTER_WRITE, KQ_EV_DELETE)], 0)";
const KEVENT_DOC: &str = "kevent(ident, filter=KQ_FILTER_READ, flags=KQ_EV_ADD, fflags=0, data=0, udata=0)\n\nThis object is the equivalent of the struct kevent for the C API.\n\nSee the kqueue manpage for more detailed information about the meaning\nof the arguments.\n\nOne minor note: while you might hope that udata could store a\nreference to a python object, it cannot, because it is impossible to\nkeep a proper reference count of the object once it's passed into the\nkernel. Therefore, I have restricted it to only storing an integer.  I\nrecommend ignoring it and simply using the 'ident' field to key off\nof. You could also set up a dictionary on the python side to store a\nudata->object mapping.";

/// Forks this process has gone through as a child: a kqueue is not inherited across
/// `fork(2)`, so a queue created in an earlier generation is closed in this one.
static FORK_GENERATION: AtomicU64 = AtomicU64::new(0);

/// CPython's `kqueue_tracking_after_fork`: invalidates every open `select.kqueue` in a
/// forked child, without closing the (uninherited) descriptor numbers.
pub fn after_fork_child() {
    FORK_GENERATION.fetch_add(1, AtomicOrdering::Relaxed);
}

/// An owned kqueue descriptor, `-1` once closed.
struct Kqueue {
    fd: Cell<c_int>,
    /// The [`FORK_GENERATION`] the descriptor belongs to.
    generation: u64,
}

impl Kqueue {
    fn new(descriptor: c_int) -> Self {
        Self {
            fd: Cell::new(descriptor),
            generation: FORK_GENERATION.load(AtomicOrdering::Relaxed),
        }
    }

    /// The open descriptor, or `-1` once closed or after a fork.
    fn descriptor(&self) -> c_int {
        if self.generation == FORK_GENERATION.load(AtomicOrdering::Relaxed) {
            self.fd.get()
        } else {
            -1
        }
    }

    /// Forgets the descriptor, returning it if this process still owns it.
    fn take(&self) -> c_int {
        let descriptor = self.descriptor();
        self.fd.set(-1);
        descriptor
    }
}

impl Drop for Kqueue {
    fn drop(&mut self) {
        let descriptor = self.take();
        if descriptor >= 0 {
            // SAFETY: the object owns this descriptor; closing it runs no Python code.
            unsafe { libc::close(descriptor) };
        }
    }
}

// SAFETY: Kqueue holds one integer; Drop closes only its own descriptor, without Python.
unsafe impl native::NativeObject for Kqueue {}

/// The fields of a `struct kevent`.
struct Event {
    ident: Cell<u64>,
    filter: Cell<i16>,
    flags: Cell<u16>,
    fflags: Cell<u32>,
    data: Cell<i64>,
    udata: Cell<u64>,
}

// SAFETY: Event holds integers only; no GC edges and nothing to release.
unsafe impl native::NativeObject for Event {}

impl Event {
    const fn new() -> Self {
        Self {
            ident: Cell::new(0),
            filter: Cell::new(libc::EVFILT_READ),
            flags: Cell::new(libc::EV_ADD),
            fflags: Cell::new(0),
            data: Cell::new(0),
            udata: Cell::new(0),
        }
    }

    const fn to_c(&self) -> libc::kevent {
        libc::kevent {
            ident: self.ident.get() as libc::uintptr_t,
            filter: self.filter.get(),
            flags: self.flags.get(),
            fflags: self.fflags.get(),
            data: self.data.get() as libc::intptr_t,
            udata: self.udata.get() as usize as *mut libc::c_void,
        }
    }

    const fn key(&self) -> (u64, i16, u16, u32, i64, u64) {
        (
            self.ident.get(),
            self.filter.get(),
            self.flags.get(),
            self.fflags.get(),
            self.data.get(),
            self.udata.get(),
        )
    }
}

/// Registers `kqueue` and `kevent` once per interpreter.
pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&KQUEUE_TYPE).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "kqueue",
                module: "select",
                doc: Some(KQUEUE_DOC),
                layout: native::layout(0),
                flags: TypeFlags::BASE_TYPE,
                methods: KQUEUE_METHODS,
            },
            &[],
        )?;
        vm.register_type(&KQUEUE_TYPE, ty);
    }
    if vm.registered_type(&KEVENT_TYPE).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "kevent",
                module: "select",
                doc: Some(KEVENT_DOC),
                layout: native::layout(0),
                flags: TypeFlags::BASE_TYPE,
                methods: KEVENT_METHODS,
            },
            &[],
        )?;
        vm.register_type(&KEVENT_TYPE, ty);
    }
    Ok(())
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native functions run only in a VmThread, whose Rt is its first field.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("select initialized")
}

fn queue<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Kqueue> {
    native::get::<Kqueue>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "descriptor requires a 'select.kqueue' object but received a '{}'",
                rt.type_name(*this)
            ),
        )
    })
}

fn open_descriptor(rt: &mut Rt, this: Value) -> PyResult<c_int> {
    let descriptor = queue(rt, &this)?.descriptor();
    if descriptor < 0 {
        return Err(rt.raise(Exc::ValueError, "I/O operation on closed kqueue object"));
    }
    Ok(descriptor)
}

fn kqueue_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if args.len() > keywords {
        return Err(rt.raise(Exc::TypeError, "kqueue() takes no positional arguments"));
    }
    if keywords != 0 {
        return Err(rt.raise(Exc::TypeError, "kqueue() takes no keyword arguments"));
    }
    // SAFETY: kqueue has no preconditions.
    let descriptor = unsafe { libc::kqueue() };
    if descriptor < 0 {
        return Err(super::last_error(rt));
    }
    if let Err(code) = super::super::socket::set_cloexec(descriptor) {
        // SAFETY: the descriptor was created above and is not shared yet.
        unsafe { libc::close(descriptor) };
        return Err(os_error(rt, code));
    }
    let class = Gc::<Type>::downcast(class).expect("kqueue.__new__ class");
    native::alloc(rt, class, Kqueue::new(descriptor))
}

fn fromfd(rt: &mut Rt, class: Value, value: Value) -> PyResult<Value> {
    let descriptor = file_descriptor(rt, value)?;
    let class = Gc::<Type>::downcast(class).expect("kqueue.fromfd class");
    native::alloc(rt, class, Kqueue::new(descriptor))
}

fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = queue(rt, &this)?.take();
    // SAFETY: the object owned this descriptor and has forgotten it.
    if descriptor >= 0 && unsafe { libc::close(descriptor) } < 0 {
        return Err(super::last_error(rt));
    }
    Ok(Value::NONE)
}

fn closed(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(queue(rt, &this)?.descriptor() < 0))
}

fn fileno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let descriptor = open_descriptor(rt, this)?;
    Ok(Value::int(i64::from(descriptor)).expect("descriptor fits"))
}

/// `control(changelist, maxevents[, timeout])`: `kevent` with the GIL released.
fn control(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    open_descriptor(rt, this)?;
    let maximum = super::super::clinic::required_c_int(rt, args[1])?;
    if maximum < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("Length of eventlist must be 0 or positive, got {maximum}"),
        ));
    }
    let timeout = match args.get(2) {
        Some(&value) if !value.is_none() => {
            let nanoseconds = match super::super::socket::time_ns(rt, value, 1_000_000_000) {
                Ok(nanoseconds) => nanoseconds,
                Err(error) => {
                    if rt.catch(Exc::TypeError) {
                        return Err(super::super::socket::timeout_type_error(rt, value));
                    }
                    return Err(error);
                }
            };
            if nanoseconds < 0 {
                return Err(rt.raise(Exc::ValueError, "timeout must be positive or None"));
            }
            Some(nanoseconds)
        }
        _ => None,
    };
    let mut changes = Vec::new();
    if !args[0].is_none() {
        let items = sequence(rt, args[0], "changelist is not iterable")?;
        for index in 0..tuple::len(items) {
            let item = tuple::item(items, index);
            let Some(event) = native::get::<Event>(&item) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    "changelist must be an iterable of select.kevent objects",
                ));
            };
            changes.push(event.to_c());
        }
    }
    let Ok(change_count) = c_int::try_from(changes.len()) else {
        return Err(rt.raise(Exc::OverflowError, "too many changes"));
    };
    // SAFETY: kevent is plain integers and a nullable pointer, valid when zeroed.
    let mut events: Vec<libc::kevent> = vec![unsafe { core::mem::zeroed() }; maximum as usize];
    let deadline = timeout.and_then(deadline_after);
    let mut wait = timeout;
    let signal = if maximum > 0 && wait != Some(0) {
        release::interrupt_signal(rt)
    } else {
        None
    };
    let count = if let Some(signal) = signal {
        check_signals(rt)?;
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut applied = change_count == 0;
        loop {
            // Read afresh: another thread may close the queue while this one waits.
            let descriptor = native::get::<Kqueue>(&this).map_or(-1, Kqueue::descriptor);
            if !applied {
                // SAFETY: both lists are Rust-owned plain C records.
                let lists =
                    unsafe { release::Detached::new((changes.as_slice(), events.as_mut_slice())) };
                let result = release::released(rt, || {
                    let (changes, events) = lists.into_inner();
                    // SAFETY: changes, events and zero are valid for the call.
                    release::check(unsafe {
                        libc::kevent(
                            descriptor,
                            changes.as_ptr(),
                            change_count,
                            events.as_mut_ptr(),
                            maximum,
                            &raw const zero,
                        )
                    })
                });
                match result {
                    Ok(count) if count > 0 => break count as usize,
                    Ok(_) => applied = true,
                    Err(libc::EINTR) => {
                        check_signals(rt)?;
                        continue;
                    }
                    Err(code) => return Err(os_error(rt, code)),
                }
            }
            match release::poll_fd_interruptible(rt, descriptor, libc::POLLIN, deadline, &signal)? {
                Ok(false) => break 0,
                Err(code) => return Err(os_error(rt, code)),
                Ok(true) => {}
            }
            let descriptor = native::get::<Kqueue>(&this).map_or(-1, Kqueue::descriptor);
            // SAFETY: `events` is Rust-owned writable kevent storage.
            let out = unsafe { release::Detached::new(events.as_mut_slice()) };
            let result = release::released(rt, || {
                let events = out.into_inner();
                // SAFETY: `events` and `zero` are valid for the non-blocking harvest.
                release::check(unsafe {
                    libc::kevent(
                        descriptor,
                        core::ptr::null(),
                        0,
                        events.as_mut_ptr(),
                        maximum,
                        &raw const zero,
                    )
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
            let interval = wait.map(|nanoseconds| libc::timespec {
                tv_sec: (nanoseconds / 1_000_000_000) as libc::time_t,
                tv_nsec: (nanoseconds % 1_000_000_000) as libc::c_long,
            });
            // Read afresh: another thread may close the queue while this one waits.
            let descriptor = native::get::<Kqueue>(&this).map_or(-1, Kqueue::descriptor);
            // SAFETY: both lists are Rust-owned and used by nothing else until the call returns;
            // `udata` holds an integer the kernel copies, never a heap reference.
            let lists =
                unsafe { release::Detached::new((changes.as_slice(), events.as_mut_slice())) };
            let result = release::released(rt, || {
                let (changes, events) = lists.into_inner();
                // SAFETY: changes and events are arrays of the given lengths; the timespec is
                // readable for the call when present.
                release::check(unsafe {
                    libc::kevent(
                        descriptor,
                        changes.as_ptr(),
                        change_count,
                        events.as_mut_ptr(),
                        maximum,
                        interval
                            .as_ref()
                            .map_or(core::ptr::null(), core::ptr::from_ref),
                    )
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
                    Some(left) => wait = Some(left),
                    None => break 0,
                }
            }
        }
    };
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).expect("list");
    let class = registered(rt, &KEVENT_TYPE);
    for raw in &events[..count] {
        let event = Event {
            ident: Cell::new(raw.ident as u64),
            filter: Cell::new(raw.filter),
            flags: Cell::new(raw.flags),
            fflags: Cell::new(raw.fflags),
            data: Cell::new(raw.data as i64),
            udata: Cell::new(raw.udata as usize as u64),
        };
        let object = native::alloc(rt, class, event)?;
        list::append(rt, items, object)?;
    }
    Ok(result)
}

fn event<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Event> {
    native::get::<Event>(this).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "descriptor requires a 'select.kevent' object but received a '{}'",
                rt.type_name(*this)
            ),
        )
    })
}

fn kevent_new(rt: &mut Rt, class: Value, _args: &[Value], _names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("kevent.__new__ class");
    native::alloc(rt, class, Event::new())
}

/// The low 64 bits of an integer (`PyArg` `K`/`I`/`H` masking formats).
fn masked(rt: &mut Rt, value: Value) -> PyResult<u64> {
    let integer = number::index(rt, value)?;
    Ok(match int::to_i64(integer) {
        Some(number) => number as u64,
        None => int::with_big(integer, |big| {
            let (sign, digits) = big.to_u64_digits();
            let low = digits.first().copied().unwrap_or(0);
            if sign == num_bigint::Sign::Minus {
                low.wrapping_neg()
            } else {
                low
            }
        }),
    })
}

fn short(rt: &mut Rt, value: Value) -> PyResult<i16> {
    let number = super::super::clinic::required_c_int(rt, value)?;
    i16::try_from(number).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            if number > 0 {
                "signed short integer is greater than maximum"
            } else {
                "signed short integer is less than minimum"
            },
        )
    })
}

fn long_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let integer = number::index(rt, value)?;
    int::to_i64(integer).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long long",
        )
    })
}

fn identifier(rt: &mut Rt, value: Value) -> PyResult<u64> {
    if value.is_int_or_bool() || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        let integer = number::index(rt, value)?;
        if int::is_negative(integer) {
            return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
        }
        return int::to_i64(integer)
            .map(|number| number as u64)
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "Python int too large to convert to C size_t",
                )
            });
    }
    Ok(file_descriptor(rt, value)? as u64)
}

fn kevent_init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    event(rt, &this)?;
    let [ident, filter, flags, fflags, data, udata] = super::super::clinic::bind_keywords(
        rt,
        "kevent",
        args,
        names,
        ["ident", "filter", "flags", "fflags", "data", "udata"],
        1,
    )?;
    let ident = identifier(rt, ident)?;
    let filter = if filter.is_missing() {
        libc::EVFILT_READ
    } else {
        short(rt, filter)?
    };
    let flags = if flags.is_missing() {
        libc::EV_ADD
    } else {
        masked(rt, flags)? as u16
    };
    let fflags = if fflags.is_missing() {
        0
    } else {
        masked(rt, fflags)? as u32
    };
    let data = if data.is_missing() {
        0
    } else {
        long_long(rt, data)?
    };
    let udata = if udata.is_missing() {
        0
    } else {
        masked(rt, udata)?
    };
    let event = event(rt, &this)?;
    event.ident.set(ident);
    event.filter.set(filter);
    event.flags.set(flags);
    event.fflags.set(fflags);
    event.data.set(data);
    event.udata.set(udata);
    Ok(Value::NONE)
}

fn kevent_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let event = event(rt, &this)?;
    let text = format!(
        "<select.kevent ident={} filter={} flags=0x{:x} fflags=0x{:x} data=0x{:x} udata={:#x}>",
        event.ident.get(),
        event.filter.get(),
        event.flags.get(),
        event.fflags.get(),
        event.data.get() as u64,
        event.udata.get(),
    );
    string::from_str(rt, &text)
}

fn compare(rt: &mut Rt, this: Value, other: Value, test: fn(Ordering) -> bool) -> PyResult<Value> {
    let left = event(rt, &this)?.key();
    let Some(right) = native::get::<Event>(&other) else {
        return Ok(Value::NOT_IMPLEMENTED);
    };
    Ok(Value::from_bool(test(left.cmp(&right.key()))))
}

fn eq(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, Ordering::is_eq)
}

fn ne(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, Ordering::is_ne)
}

fn lt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, Ordering::is_lt)
}

fn le(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, Ordering::is_le)
}

fn gt(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, Ordering::is_gt)
}

fn ge(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    compare(rt, this, other, Ordering::is_ge)
}

fn unsigned_value(rt: &mut Rt, value: u64) -> PyResult<Value> {
    match i64::try_from(value) {
        Ok(value) => int::from_i64(rt, value),
        Err(_) => int::from_big(rt, num_bigint::BigInt::from(value)),
    }
}

fn get_ident(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = event(rt, &this)?.ident.get();
    unsigned_value(rt, value)
}

fn get_filter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::int(i64::from(event(rt, &this)?.filter.get())).expect("short fits"))
}

fn get_flags(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::int(i64::from(event(rt, &this)?.flags.get())).expect("short fits"))
}

fn get_fflags(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::int(i64::from(event(rt, &this)?.fflags.get())).expect("int fits"))
}

fn get_data(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = event(rt, &this)?.data.get();
    int::from_i64(rt, value)
}

fn get_udata(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = event(rt, &this)?.udata.get();
    unsigned_value(rt, value)
}

fn required(rt: &mut Rt, value: Option<Value>) -> PyResult<Value> {
    value.ok_or_else(|| rt.raise(Exc::TypeError, "can't delete numeric/char attribute"))
}

fn set_ident(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value)?;
    let number = masked(rt, value)?;
    event(rt, &this)?.ident.set(number);
    Ok(())
}

fn set_filter(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value)?;
    let number = short(rt, value)?;
    event(rt, &this)?.filter.set(number);
    Ok(())
}

fn set_flags(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value)?;
    let number = masked(rt, value)? as u16;
    event(rt, &this)?.flags.set(number);
    Ok(())
}

fn set_fflags(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value)?;
    let number = masked(rt, value)? as u32;
    event(rt, &this)?.fflags.set(number);
    Ok(())
}

fn set_data(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value)?;
    let number = long_long(rt, value)?;
    event(rt, &this)?.data.set(number);
    Ok(())
}

fn set_udata(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let value = required(rt, value)?;
    let number = masked(rt, value)?;
    event(rt, &this)?.udata.set(number);
    Ok(())
}

static KQUEUE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(kqueue_new)),
    MethodDef::method("close", NativeFn::NoArgs(close)).with_doc(
        "close($self, /)\n--\n\nClose the kqueue control file descriptor.\n\nFurther operations on the kqueue object will raise an exception.",
    ),
    MethodDef::getter("closed", closed).with_doc("True if the kqueue handler is closed"),
    MethodDef::method("fileno", NativeFn::NoArgs(fileno))
        .with_doc("fileno($self, /)\n--\n\nReturn the kqueue control file descriptor."),
    MethodDef::class_method("fromfd", NativeFn::OneArg(fromfd)).with_doc(
        "fromfd($type, fd, /)\n--\n\nCreate a kqueue object from a given control fd.",
    ),
    MethodDef::method("control", NativeFn::Positional { min: 2, max: 3, f: control }).with_doc(
        "control($self, changelist, maxevents, timeout=None, /)\n--\n\nCalls the kernel kevent function.\n\n  changelist\n    Must be an iterable of kevent objects describing the changes to be made\n    to the kernel's watch list or None.\n  maxevents\n    The maximum number of events that the kernel will return.\n  timeout\n    The maximum time to wait in seconds, or else None to wait forever.\n    This accepts floats for smaller timeouts, too.",
    ),
];

static KEVENT_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(kevent_new)),
    MethodDef::method("__init__", NativeFn::Keywords(kevent_init)),
    MethodDef::method("__repr__", NativeFn::NoArgs(kevent_repr)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt)),
    MethodDef::method("__le__", NativeFn::OneArg(le)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge)),
    MethodDef::none("__hash__"),
    MethodDef::getset("ident", get_ident, set_ident),
    MethodDef::getset("filter", get_filter, set_filter),
    MethodDef::getset("flags", get_flags, set_flags),
    MethodDef::getset("fflags", get_fflags, set_fflags),
    MethodDef::getset("data", get_data, set_data),
    MethodDef::getset("udata", get_udata, set_udata),
];
