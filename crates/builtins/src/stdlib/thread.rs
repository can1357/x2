//! Single-mutator threading primitives.
//!
//! Creating OS threads is unavailable. A blocking infinite acquisition of an already
//! held non-reentrant lock raises `RuntimeError` rather than deadlocking the interpreter.
//! Finite acquisitions still wait for their deadline and service VM signal polls.

use std::ffi::{CStr, CString, c_char, c_int};
use std::time::{Duration, Instant};

use abi::Value;
use objects::structseq::StructSeqField;
use objects::typeops::StaticTypeSpec;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, attribute,
    call, dict, float, instance, int, intern, mro, number, string, structseq, tuple, typeops,
};
use vm::{StateKey, TypeKey, VmThread};

/// Registry identity of the primitive mutex type.
pub static LOCK_TYPE: TypeKey = TypeKey::new("_thread.lock");
/// Registry identity of the reentrant mutex type.
pub static RLOCK_TYPE: TypeKey = TypeKey::new("_thread.RLock");
/// Registry identity of the single-thread local-storage type.
pub static LOCAL_TYPE: TypeKey = TypeKey::new("_thread._local");
/// Registry identity of joinable thread handles.
pub static HANDLE_TYPE: TypeKey = TypeKey::new("_thread._ThreadHandle");
/// Registry identity of the exception-hook argument record.
pub static EXCEPT_ARGS_TYPE: TypeKey = TypeKey::new("_thread._ExceptHookArgs");

/// Interpreter-local bookkeeping for the default stack size.
pub static THREAD_STATE: StateKey = StateKey::new("_thread.state");

const TIMEOUT_MAX: f64 = 9_223_372_036.0;
const COUNT: usize = 0;
const OWNER: usize = 1;

unsafe extern "C" {
    fn pthread_self() -> usize;
    #[cfg(target_os = "macos")]
    fn pthread_threadid_np(thread: *mut std::ffi::c_void, id: *mut u64) -> c_int;
    #[cfg(target_os = "macos")]
    fn pthread_setname_np(name: *const c_char) -> c_int;
    fn pthread_getname_np(thread: usize, name: *mut c_char, len: usize) -> c_int;
    #[cfg(not(target_os = "macos"))]
    fn gettid() -> c_int;
    #[cfg(not(target_os = "macos"))]
    fn pthread_setname_np(thread: usize, name: *const c_char) -> c_int;
}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: all native functions in this crate run in a VmThread.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_thread initialized")
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("_thread native instance").get(index)
}

fn set(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("_thread native instance")
        .set(rt, index, value);
}

fn integer(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

fn count(rt: &Rt, this: Value) -> i64 {
    int::to_i64(field(rt, this, COUNT)).expect("native lock count")
}

fn ident() -> i64 {
    // SAFETY: pthread_self is valid on every host thread.
    unsafe { pthread_self() as i64 }
}

fn owned(rt: &Rt, this: Value) -> bool {
    count(rt, this) > 0 && int::to_i64(field(rt, this, OWNER)) == Some(ident())
}

fn reentrant(rt: &mut Rt, this: Value) -> bool {
    let ty = registered(rt, &RLOCK_TYPE);
    mro::is_subtype(rt.type_of(this), ty)
}

fn lock_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("native constructor class");
    if class == registered(rt, &LOCK_TYPE) {
        let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
        if keywords != 0 {
            return Err(rt.raise(Exc::TypeError, "lock() takes no keyword arguments"));
        }
        if !args.is_empty() {
            return Err(rt.raise(
                Exc::TypeError,
                format!("lock expected 0 arguments, got {}", args.len()),
            ));
        }
    }
    let result = instance::new(rt, class)?;
    set(rt, result, COUNT, Value::int(0).expect("zero"));
    set(rt, result, OWNER, Value::int(0).expect("zero"));
    Ok(result)
}

fn allocate_lock(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let class = registered(rt, &LOCK_TYPE).value(rt);
    lock_new(rt, class, &[], Value::NONE)
}

fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
) -> PyResult<[Value; N]> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let keyword_count = keywords.map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if positional > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut result = [Value::MISSING; N];
    result[..positional].copy_from_slice(&args[..positional]);
    if let Some(keywords) = keywords {
        for index in 0..keyword_count {
            let key = tuple::item(keywords, index);
            let text = Gc::<string::Str>::downcast(key)
                .expect("keyword name")
                .to_string();
            let Some(parameter) = parameters.iter().position(|name| *name == text) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}() got an unexpected keyword argument '{text}'"),
                ));
            };
            if !result[parameter].is_missing() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "argument for {name}() given by name ('{text}') and position ({})",
                        parameter + 1
                    ),
                ));
            }
            result[parameter] = args[positional + index];
        }
    }
    for index in 0..required {
        if result[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
    }
    Ok(result)
}

fn timeout(rt: &mut Rt, value: Value) -> PyResult<f64> {
    let seconds = if let Some(value) = float::value(rt, value) {
        value
    } else {
        if !value.is_int_or_bool()
            && !value.is_bigint()
            && rt.type_of(value).slot(Slot::Index).is_none()
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "'{}' object cannot be interpreted as an integer or float",
                    rt.type_name(value)
                ),
            ));
        }
        integer(rt, value)? as f64
    };
    if seconds.is_nan() {
        return Err(rt.raise(Exc::ValueError, "Invalid value NaN (not a number)"));
    }
    if !seconds.is_finite() || seconds.abs() > 9_223_372_036.854_775 {
        return Err(rt.raise(
            Exc::OverflowError,
            "timestamp out of range for platform time_t",
        ));
    }
    Ok(seconds)
}

fn acquire(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [blocking, duration] = bind(rt, "acquire", args, names, ["blocking", "timeout"], 0)?;
    let blocking = blocking.is_missing() || number::truthy(rt, blocking)?;
    let duration = if duration.is_missing() {
        -1.0
    } else {
        timeout(rt, duration)?
    };
    if !blocking && duration != -1.0 {
        return Err(rt.raise(
            Exc::ValueError,
            "can't specify a timeout for a non-blocking call",
        ));
    }
    if duration < 0.0 && duration != -1.0 {
        return Err(rt.raise(
            Exc::ValueError,
            "timeout value must be a non-negative number",
        ));
    }
    let recursive = reentrant(rt, this);
    let deadline = if duration >= 0.0 {
        Some(Instant::now() + Duration::from_secs_f64(duration))
    } else {
        None
    };
    loop {
        let current = count(rt, this);
        if current == 0 || (recursive && owned(rt, this)) {
            let next = current
                .checked_add(1)
                .ok_or_else(|| rt.raise(Exc::OverflowError, "Internal lock count overflowed"))?;
            let next = int::from_i64(rt, next)?;
            let owner = int::from_i64(rt, ident())?;
            set(rt, this, COUNT, next);
            set(rt, this, OWNER, owner);
            return Ok(Value::TRUE);
        }
        if !blocking {
            return Ok(Value::FALSE);
        }
        let Some(deadline) = deadline else {
            return Err(rt.raise(
                Exc::RuntimeError,
                "blocking acquire would deadlock the single-threaded interpreter",
            ));
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Value::FALSE);
        }
        // Polling permits an installed signal handler to release the lock.
        super::time::sleep_seconds(rt, remaining.min(Duration::from_millis(10)).as_secs_f64())?;
    }
}

fn release(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let recursive = reentrant(rt, this);
    let current = count(rt, this);
    if current == 0 || (recursive && !owned(rt, this)) {
        let message = if recursive {
            "cannot release un-acquired lock"
        } else {
            "release unlocked lock"
        };
        return Err(rt.raise(Exc::RuntimeError, message));
    }
    let next = if recursive { current - 1 } else { 0 };
    let next_value = int::from_i64(rt, next)?;
    set(rt, this, COUNT, next_value);
    if next == 0 {
        set(rt, this, OWNER, Value::int(0).expect("zero"));
    }
    Ok(Value::NONE)
}

fn locked(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(count(rt, this) != 0))
}

fn lock_exit(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    release(rt, this)
}

fn lock_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let status = if count(rt, this) == 0 {
        "unlocked"
    } else {
        "locked"
    };
    let address = objects::object_of(this).expect("lock object").as_ptr() as usize;
    let text = if reentrant(rt, this) {
        format!(
            "<{status} _thread.RLock object owner={} count={} at 0x{address:x}>",
            int::to_i64(field(rt, this, OWNER)).expect("owner"),
            count(rt, this)
        )
    } else {
        format!("<{status} _thread.lock object at 0x{address:x}>")
    };
    string::from_str(rt, &text)
}

fn at_fork_reinit(rt: &mut Rt, this: Value) -> PyResult<Value> {
    set(rt, this, COUNT, Value::int(0).expect("zero"));
    set(rt, this, OWNER, Value::int(0).expect("zero"));
    Ok(Value::NONE)
}

fn is_owned(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(owned(rt, this)))
}

fn recursion_count(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if owned(rt, this) {
        Ok(field(rt, this, COUNT))
    } else {
        Ok(Value::int(0).expect("zero"))
    }
}

fn release_save(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if count(rt, this) == 0 {
        return Err(rt.raise(Exc::RuntimeError, "cannot release un-acquired lock"));
    }
    let state = tuple::from_slice(rt, &[field(rt, this, COUNT), field(rt, this, OWNER)])?;
    at_fork_reinit(rt, this)?;
    Ok(state)
}

fn acquire_restore(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    let value = call::call(rt, tuple_type, &[value], Value::NONE)?;
    let state = Gc::<tuple::Tuple>::downcast(value).expect("tuple conversion");
    if tuple::len(state) != 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "_acquire_restore() argument 1 must be tuple of length 2, not {}",
                tuple::len(state)
            ),
        ));
    }
    let saved_count = integer(rt, tuple::item(state, 0))?;
    let saved_owner = integer(rt, tuple::item(state, 1))?;
    if saved_count < 0 || saved_owner < 0 {
        return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
    }
    if count(rt, this) > 0 {
        return Err(rt.raise(
            Exc::RuntimeError,
            "blocking acquire would deadlock the single-threaded interpreter",
        ));
    }
    let saved_count = int::from_i64(rt, saved_count)?;
    let saved_owner = int::from_i64(rt, saved_owner)?;
    set(rt, this, COUNT, saved_count);
    set(rt, this, OWNER, saved_owner);
    Ok(Value::NONE)
}

fn local_new(rt: &mut Rt, class: Value, args: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("native constructor class");
    let local = registered(rt, &LOCAL_TYPE);
    if class.slot(Slot::Init) == local.slot(Slot::Init) && !args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "Initialization arguments are not supported"));
    }
    let result = instance::new(rt, class)?;
    let namespace = dict::new(rt)?;
    set(rt, result, 0, namespace);
    Ok(result)
}

fn local_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, 0))
}

fn get_ident(rt: &mut Rt, _: Value) -> PyResult<Value> {
    int::from_i64(rt, ident())
}

fn get_native_id(rt: &mut Rt, _: Value) -> PyResult<Value> {
    #[cfg(target_os = "macos")]
    let id = {
        let mut id = 0_u64;
        // SAFETY: null means the current pthread; id points to writable storage.
        unsafe { pthread_threadid_np(std::ptr::null_mut(), &raw mut id) };
        id as i64
    };
    #[cfg(not(target_os = "macos"))]
    // SAFETY: gettid has no arguments and reports the current kernel thread id.
    let id = unsafe { gettid() as i64 };
    int::from_i64(rt, id)
}

const fn thread_count(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::int(0).expect("no spawned threads"))
}

const fn true_value(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::TRUE)
}

const fn shutdown(_: &mut Rt, _: Value) -> PyResult<Value> {
    // There are no started non-daemon threads to join in this runtime.
    Ok(Value::NONE)
}

fn state(rt: &mut Rt) -> Value {
    // SAFETY: native functions receive the Rt embedded in their VmThread.
    let state = unsafe { VmThread::from_rt(rt) }.state(&THREAD_STATE);
    assert!(!state.is_unbound(), "_thread initialized");
    state
}

fn stack_size(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let old = state(rt);
    let value = args
        .first()
        .copied()
        .unwrap_or(Value::int(0).expect("default size"));
    let value = number::index(rt, value)?;
    let size = int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        )
    })?;
    // CPython 3.14's minimum includes its own reserved interpreter stack space.
    let minimum = if cfg!(target_os = "macos") {
        53_248
    } else {
        32_768
    };
    if size != 0 && size < minimum {
        return Err(rt.raise(
            Exc::ValueError,
            format!("size must be at least {minimum} bytes"),
        ));
    }
    if cfg!(target_os = "macos") && size % 4096 != 0 {
        return Err(rt.raise(Exc::ValueError, format!("size not valid: {size} bytes")));
    }
    // SAFETY: native _thread functions execute inside VmThread.
    unsafe { VmThread::from_rt(rt) }.set_state(&THREAD_STATE, value);
    Ok(old)
}

fn set_name(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let Some(name) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "set_name() argument 1 must be str, not {}",
                rt.type_name(value)
            ),
        ));
    };
    let mut text = name.to_string();
    let limit = if cfg!(target_os = "macos") { 63 } else { 15 };
    let mut length = text.len().min(limit);
    while !text.is_char_boundary(length) {
        length -= 1;
    }
    text.truncate(length);
    let c_name = CString::new(text.as_str())
        .map_err(|_| rt.raise(Exc::ValueError, "embedded null character"))?;
    // SAFETY: the CString is valid throughout the pthread name update.
    #[cfg(target_os = "macos")]
    let result = unsafe { pthread_setname_np(c_name.as_ptr()) };
    // SAFETY: pthread_self returns a live thread, and c_name is null-terminated.
    #[cfg(not(target_os = "macos"))]
    let result = unsafe { pthread_setname_np(pthread_self(), c_name.as_ptr()) };
    if result != 0 {
        return Err(rt.raise(
            Exc::OSError,
            std::io::Error::from_raw_os_error(result).to_string(),
        ));
    }
    Ok(Value::NONE)
}

fn get_name(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut name = [0_u8; 64];
    // SAFETY: pthread_self returns a live thread; name is writable for its full length.
    let result =
        unsafe { pthread_getname_np(pthread_self(), name.as_mut_ptr().cast(), name.len()) };
    if result != 0 {
        return Err(rt.raise(
            Exc::OSError,
            std::io::Error::from_raw_os_error(result).to_string(),
        ));
    }
    // SAFETY: pthread_getname_np writes a terminated string on success.
    let text = unsafe { CStr::from_ptr(name.as_ptr().cast()) }.to_string_lossy();
    string::from_str(rt, &text)
}

fn interrupt_main(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let signal = if let Some(&value) = args.first() {
        integer(rt, value)?
    } else {
        2
    };
    let signal = i32::try_from(signal).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        )
    })?;
    // SAFETY: native _thread functions execute inside VmThread.
    super::signal::interrupt_main(unsafe { VmThread::from_rt(rt) }, signal)?;
    Ok(Value::NONE)
}

fn exit_thread(rt: &mut Rt, _: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::SystemExit, objects::ErrArg::Empty))
}

fn callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(Slot::Call).is_some()
}

fn start_new_thread(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if !callable(rt, args[0]) {
        return Err(rt.raise(Exc::TypeError, "first arg must be callable"));
    }
    if Gc::<tuple::Tuple>::downcast(args[1]).is_none() {
        return Err(rt.raise(Exc::TypeError, "2nd arg must be a tuple"));
    }
    if args.len() == 3 && Gc::<dict::Dict>::downcast(args[2]).is_none() {
        return Err(rt.raise(Exc::TypeError, "optional 3rd arg must be a dictionary"));
    }
    Err(rt.raise(Exc::RuntimeError, "can't start new thread"))
}

fn start_joinable_thread(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [function, handle, daemon] = bind(
        rt,
        "start_joinable_thread",
        args,
        names,
        ["function", "handle", "daemon"],
        1,
    )?;
    if !callable(rt, function) {
        return Err(rt.raise(Exc::TypeError, "thread function must be callable"));
    }
    if !handle.is_missing() && !handle.is_none() {
        let ty = registered(rt, &HANDLE_TYPE);
        if rt.type_of(handle) != ty {
            return Err(rt.raise(Exc::TypeError, "'handle' must be a _ThreadHandle"));
        }
        if !field(rt, handle, COUNT).is_none() {
            return Err(rt.raise(Exc::RuntimeError, "thread already started"));
        }
    }
    if !daemon.is_missing() {
        number::truthy(rt, daemon)?;
    }
    Err(rt.raise(Exc::RuntimeError, "can't start new thread"))
}

fn handle_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("native constructor class");
    let result = instance::new(rt, class)?;
    set(rt, result, COUNT, Value::NONE);
    set(rt, result, OWNER, Value::FALSE);
    Ok(result)
}

fn make_thread_handle(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "ident must be an integer"));
    }
    let id = integer(rt, value)?;
    if id < 0 {
        return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
    }
    let class = registered(rt, &HANDLE_TYPE).value(rt);
    let handle = handle_new(rt, class, &[], Value::NONE)?;
    let id = int::from_i64(rt, id)?;
    set(rt, handle, COUNT, id);
    Ok(handle)
}

fn handle_ident(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let id = field(rt, this, COUNT);
    Ok(if id.is_none() {
        Value::int(0).expect("zero")
    } else {
        id
    })
}

fn handle_is_done(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, OWNER))
}

fn handle_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let id = handle_ident(rt, this)?;
    let id = int::to_i64(id).expect("handle identifier");
    string::from_str(rt, &format!("<_thread._ThreadHandle object: ident={id}>"))
}

fn handle_set_done(rt: &mut Rt, this: Value) -> PyResult<Value> {
    if field(rt, this, COUNT).is_none() {
        return Err(rt.raise(Exc::RuntimeError, "thread not started"));
    }
    set(rt, this, OWNER, Value::TRUE);
    Ok(Value::NONE)
}

fn handle_join(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [duration] = bind(rt, "join", args, names, ["timeout"], 0)?;
    let duration = if duration.is_missing() || duration.is_none() {
        -1.0
    } else {
        timeout(rt, duration)?
    };
    if field(rt, this, COUNT).is_none() {
        return Err(rt.raise(Exc::RuntimeError, "thread not started"));
    }
    if field(rt, this, OWNER) == Value::TRUE {
        return Ok(Value::NONE);
    }
    if int::to_i64(field(rt, this, COUNT)) == Some(ident()) {
        return Err(rt.raise(Exc::RuntimeError, "Cannot join current thread"));
    }
    // External handles do not represent interpreter-created threads. Only explicit
    // _set_done marks them complete; finite joins wait interruptibly for that mark.
    if duration < 0.0 {
        return Err(rt.raise(
            Exc::RuntimeError,
            "blocking join would deadlock the single-threaded interpreter",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs_f64(duration);
    while field(rt, this, OWNER) != Value::TRUE {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        super::time::sleep_seconds(rt, remaining.min(Duration::from_millis(10)).as_secs_f64())?;
    }
    Ok(Value::NONE)
}

fn excepthook(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let ty = registered(rt, &EXCEPT_ARGS_TYPE);
    if rt.type_of(value) != ty {
        return Err(rt.raise(
            Exc::TypeError,
            "_thread.excepthook argument type must be ExceptHookArgs",
        ));
    }
    let args = Gc::<tuple::Tuple>::downcast(value).expect("exception hook tuple");
    if tuple::item(args, 0) == rt.ty(BuiltinType::SystemExit).value(rt) {
        return Ok(Value::NONE);
    }
    let thread = tuple::item(args, 3);
    let mut file = crate::sys::get(rt, "stderr")?.unwrap_or(Value::NONE);
    if file.is_none() {
        if thread.is_none() {
            return Ok(Value::NONE);
        }
        let key = intern::intern_static(rt, "_stderr")?;
        file = attribute::getattr(rt, thread, key)?;
        if file.is_none() {
            return Ok(Value::NONE);
        }
    }
    let label = if thread.is_none() {
        int::from_i64(rt, ident())?
    } else {
        let key = intern::intern_static(rt, "name")?;
        match attribute::getattr_opt(rt, thread, key)? {
            Some(name) => name,
            None => int::from_i64(rt, ident())?,
        }
    };
    let text = objects::repr::to_str(rt, label)?;
    let text = Gc::<string::Str>::downcast(text).expect("thread label");
    let text = string::from_str(rt, &format!("Exception in thread {}:\n", *text))?;
    let key = intern::intern_static(rt, "write")?;
    let write = attribute::getattr(rt, file, key)?;
    call::call(rt, write, &[text], Value::NONE)?;
    let name = intern::intern_static(rt, "traceback")?;
    // SAFETY: import requires the enclosing VmThread.
    let module = vm::import::import_name(
        unsafe { VmThread::from_rt(rt) },
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    let key = intern::intern_static(rt, "print_exception")?;
    let print = attribute::getattr(rt, module, key)?;
    let key = intern::intern_static(rt, "file")?;
    let names = tuple::from_slice(rt, &[key])?;
    call::call(
        rt,
        print,
        &[
            tuple::item(args, 0),
            tuple::item(args, 1),
            tuple::item(args, 2),
            file,
        ],
        names,
    )?;
    let key = intern::intern_static(rt, "flush")?;
    let flush = attribute::getattr(rt, file, key)?;
    call::call(rt, flush, &[], Value::NONE)?;
    Ok(Value::NONE)
}

static LOCK_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(lock_new)),
    MethodDef::method("acquire", NativeFn::Keywords(acquire)).with_doc(
        "Acquire the lock. Nonblocking calls return False when held; finite timeouts wait interruptibly. In x2's single-mutator runtime, infinite self-deadlock raises RuntimeError.",
    ),
    MethodDef::method("acquire_lock", NativeFn::Keywords(acquire)),
    MethodDef::method("release", NativeFn::NoArgs(release)),
    MethodDef::method("release_lock", NativeFn::NoArgs(release)),
    MethodDef::method("locked", NativeFn::NoArgs(locked)),
    MethodDef::method("locked_lock", NativeFn::NoArgs(locked)),
    MethodDef::method("__enter__", NativeFn::Keywords(acquire)),
    MethodDef::method("__exit__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: lock_exit }),
    MethodDef::method("__repr__", NativeFn::NoArgs(lock_repr)),
    MethodDef::method("_at_fork_reinit", NativeFn::NoArgs(at_fork_reinit)),
];

static RLOCK_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(lock_new)),
    MethodDef::method("acquire", NativeFn::Keywords(acquire)),
    MethodDef::method("release", NativeFn::NoArgs(release)),
    MethodDef::method("locked", NativeFn::NoArgs(locked)),
    MethodDef::method("__enter__", NativeFn::Keywords(acquire)),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: lock_exit,
        },
    ),
    MethodDef::method("__repr__", NativeFn::NoArgs(lock_repr)),
    MethodDef::method("_is_owned", NativeFn::NoArgs(is_owned)),
    MethodDef::method("_recursion_count", NativeFn::NoArgs(recursion_count)),
    MethodDef::method("_release_save", NativeFn::NoArgs(release_save)),
    MethodDef::method("_acquire_restore", NativeFn::OneArg(acquire_restore)),
    MethodDef::method("_at_fork_reinit", NativeFn::NoArgs(at_fork_reinit)),
];

static LOCAL_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(local_new)),
    MethodDef::getter("__dict__", local_dict),
];

static HANDLE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(handle_new)),
    MethodDef::getter("ident", handle_ident),
    MethodDef::method("is_done", NativeFn::NoArgs(handle_is_done)),
    MethodDef::method("_set_done", NativeFn::NoArgs(handle_set_done)),
    MethodDef::method("join", NativeFn::Keywords(handle_join)),
    MethodDef::method("__repr__", NativeFn::NoArgs(handle_repr)),
];

static METHODS: &[MethodDef] = &[
    MethodDef::method("allocate_lock", NativeFn::NoArgs(allocate_lock)),
    MethodDef::method("allocate", NativeFn::NoArgs(allocate_lock)),
    MethodDef::method("get_ident", NativeFn::NoArgs(get_ident)),
    MethodDef::method("get_native_id", NativeFn::NoArgs(get_native_id)),
    MethodDef::method("_get_main_thread_ident", NativeFn::NoArgs(get_ident)),
    MethodDef::method("_count", NativeFn::NoArgs(thread_count)),
    MethodDef::method("daemon_threads_allowed", NativeFn::NoArgs(true_value)),
    MethodDef::method("_is_main_interpreter", NativeFn::NoArgs(true_value)),
    MethodDef::method("_shutdown", NativeFn::NoArgs(shutdown)),
    MethodDef::method(
        "stack_size",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: stack_size,
        },
    ),
    MethodDef::method(
        "interrupt_main",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: interrupt_main,
        },
    ),
    MethodDef::method("exit", NativeFn::NoArgs(exit_thread)),
    MethodDef::method("exit_thread", NativeFn::NoArgs(exit_thread)),
    MethodDef::method(
        "start_new_thread",
        NativeFn::Positional {
            min: 2,
            max: 3,
            f: start_new_thread,
        },
    ),
    MethodDef::method(
        "start_new",
        NativeFn::Positional {
            min: 2,
            max: 3,
            f: start_new_thread,
        },
    ),
    MethodDef::method(
        "start_joinable_thread",
        NativeFn::Keywords(start_joinable_thread),
    ),
    MethodDef::method("_make_thread_handle", NativeFn::OneArg(make_thread_handle)),
    MethodDef::method("_excepthook", NativeFn::OneArg(excepthook)),
    MethodDef::method("set_name", NativeFn::OneArg(set_name)),
    MethodDef::method("_get_name", NativeFn::NoArgs(get_name)),
];

static EXCEPT_ARGS_FIELDS: [StructSeqField; 4] = [
    StructSeqField::named("exc_type", Some("Exception type")),
    StructSeqField::named("exc_value", Some("Exception value")),
    StructSeqField::named("exc_traceback", Some("Exception traceback")),
    StructSeqField::named("thread", Some("Thread")),
];

fn exception_args_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    structseq::new_type(
        rt,
        &structseq::StructSeqSpec {
            name: "_ExceptHookArgs",
            module: "_thread",
            doc: Some("Arguments passed to threading.excepthook."),
            fields: &EXCEPT_ARGS_FIELDS,
            n_in_sequence: 4,
            constructible: true,
        },
    )
}

/// Creates the native `_thread` module for the single Python mutator.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_thread")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides primitive operations to write multi-threaded programs.\nThe 'threading' module provides a more convenient interface.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for (key, name, fields, methods, flags) in [
        (&LOCK_TYPE, "lock", 2, LOCK_METHODS, TypeFlags::NONE),
        (&RLOCK_TYPE, "RLock", 2, RLOCK_METHODS, TypeFlags::BASE_TYPE),
        (
            &LOCAL_TYPE,
            "_local",
            1,
            LOCAL_METHODS,
            TypeFlags::BASE_TYPE,
        ),
        (
            &HANDLE_TYPE,
            "_ThreadHandle",
            2,
            HANDLE_METHODS,
            TypeFlags::NONE,
        ),
    ] {
        let mut layout = instance::layout(fields);
        if name == "_local" {
            layout.dict_field = 0;
        }
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name,
                module: "_thread",
                doc: None,
                layout,
                flags,
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, name, value)?;
        if name == "lock" {
            crate::module::add(vm, module, "LockType", value)?;
        }
    }
    let ty = exception_args_type(&mut vm.rt)?;
    vm.register_type(&EXCEPT_ARGS_TYPE, ty);
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "_ExceptHookArgs", value)?;
    vm.set_state(&THREAD_STATE, Value::int(0).expect("default stack size"));
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    let error = vm.rt.ty(BuiltinType::RuntimeError).value(&vm.rt);
    crate::module::add(vm, module, "error", error)?;
    crate::module::add(vm, module, "TIMEOUT_MAX", Value::from_f64(TIMEOUT_MAX))?;
    let name_max = if cfg!(target_os = "macos") { 63 } else { 15 };
    crate::module::add(
        vm,
        module,
        "_NAME_MAXLEN",
        Value::int(name_max).expect("thread name limit"),
    )?;
    Ok(module)
}
