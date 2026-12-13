//! `internal:crypto/native`: the hash and HMAC states behind `node:crypto`'s `Hash`, `Hmac`
//! and `hash()`, over the digest engines `_hashlib` uses. Each operation is one native call
//! on a JS string or `ArrayBufferView`; the TypeScript front end validates arguments,
//! tracks finalization and raises Node's errors, and takes its general path whenever a
//! function here answers `undefined` (or `false`).
//!
//! | Function | Result |
//! |---|---|
//! | `hashNew(name)` | a hash state for a Python digest name, or `undefined` when unknown |
//! | `hmacNew(name, key)` | an HMAC state keyed with the bytes of the view `key`, or `undefined` |
//! | `hashCopy(state)` | an independent copy of a state |
//! | `hashUpdate(state, data, encoding)` | `true` once a string (UTF-8) or view is absorbed; `false` for other data or string encodings |
//! | `hashDigest(state, encoding, length)` | the digest (`length` bytes for an XOF) as a string in a Node encoding, else as a `Buffer` |
//! | `digestSize(name)` | the digest size of a Python digest name (0 for an XOF), or `undefined` |
//! | `randomFill(target, offset, length)` | fills `length` bytes of a buffer, typed array or `DataView` from `offset` with random bytes |
//! | `randomBytes(size)` | a `Buffer` of `size` random bytes |
//! | `randomUuid()` | an RFC 9562 version 4 UUID string |
//! | `getRandomValues(data)` | `data` filled with random bytes when it is an integer typed array of at most 65536 bytes, else `undefined` |
//! | `timingSafeEqual(a, b)` | whether two equally long byte sources are equal, in time independent of their contents; `undefined` for other values or lengths |
//!
//! Random bytes come from a per-thread pool of the kernel's generator, refilled with one
//! system call, as OpenSSL's generator serves Node; a fork discards the pool in the child.

use core::cell::RefCell;
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(target_os = "emscripten"))]
use std::sync::Once;

use abi::{Value, rooted};
use objects::native::{self, NativeObject};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, dict, typeops};
use vm::js_runtime::add_natives;
use vm::js_runtime::buffers::{self, NodeEncoding};
use vm::{TypeKey, VmThread};

use super::hashlib::{Algorithm, Digest, Hmac};

/// Registry identity of the state type.
static STATE_TYPE: TypeKey = TypeKey::new("node:crypto.HashState");

/// A hash or HMAC in progress.
#[derive(Clone)]
enum State {
    Hash(Algorithm, Digest),
    Hmac(Hmac),
}

/// The payload of a state object.
struct HashState(RefCell<State>);

// SAFETY: plain Rust hashing state; no GC values, no borrow held across guest code.
unsafe impl NativeObject for HashState {}

const fn function(name: &'static str, arity: u16, f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> MethodDef {
    MethodDef::method(name, NativeFn::Positional { min: arity, max: arity, f })
}

static FUNCTIONS: &[MethodDef] = &[
    function("hashNew", 1, hash_new),
    function("hmacNew", 2, hmac_new),
    function("hashCopy", 1, hash_copy),
    function("hashUpdate", 3, hash_update),
    function("hashDigest", 3, hash_digest),
    function("digestSize", 1, digest_size),
    function("randomFill", 3, random_fill),
    function("randomBytes", 1, random_bytes),
    function("randomUuid", 0, random_uuid),
    function("getRandomValues", 1, get_random_values),
    function("timingSafeEqual", 2, timing_safe_equal),
];

/// Builds the module namespace and registers the state type.
pub(super) fn module(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&STATE_TYPE).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: "HashState",
                module: "node:crypto",
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::DISALLOW_INSTANTIATION,
                methods: &[],
            },
            &[],
        )?;
        vm.register_type(&STATE_TYPE, ty);
    }
    rooted(&mut vm.rt, 1, |rt, roots| {
        let namespace = dict::new(rt)?;
        roots.set(0, namespace);
        add_natives(rt, Gc::<dict::Dict>::exact(namespace).expect("a dict"), FUNCTIONS)?;
        Ok(namespace)
    })
}

fn state_type(rt: &mut Rt) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.registered_type(&STATE_TYPE).expect("internal:crypto/native initialized")
}

fn new_state(rt: &mut Rt, state: State) -> PyResult<Value> {
    let ty = state_type(rt);
    native::alloc(rt, ty, HashState(RefCell::new(state)))
}

fn state<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a HashState> {
    native::get::<HashState>(value).ok_or_else(|| rt.raise(Exc::TypeError, "a hash state is required"))
}

/// The algorithm a Python digest name denotes.
fn algorithm(value: Value) -> Option<Algorithm> {
    let name = Gc::<Str>::exact(value)?;
    Algorithm::lookup(core::str::from_utf8(string::narrow_units(&name)?).ok()?)
}

fn hash_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(algorithm) = algorithm(args[0]) else { return Ok(Value::UNDEFINED) };
    new_state(rt, State::Hash(algorithm, algorithm.start()))
}

fn hmac_new(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(algorithm) = algorithm(args[0]).filter(|algorithm| !algorithm.is_xof()) else {
        return Ok(Value::UNDEFINED);
    };
    let hmac = buffers::with_stable_byte_source(rt, args[1], |key| Hmac::new(algorithm, key))?;
    new_state(rt, State::Hmac(hmac))
}

fn hash_copy(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let copy = state(rt, &args[0])?.0.borrow().clone();
    new_state(rt, copy)
}

/// Absorbs `bytes` into the state.
fn absorb(state: &HashState, bytes: &[u8]) {
    match &mut *state.0.borrow_mut() {
        State::Hash(_, digest) => digest.update(bytes),
        State::Hmac(hmac) => hmac.update(bytes),
    }
}

fn hash_update(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let data = args[1];
    if let Some(text) = Gc::<Str>::exact(data) {
        let encoding = args[2];
        let utf8 = encoding.is_undefined()
            || Gc::<Str>::exact(encoding).is_some_and(|name| NodeEncoding::of(name) == Some(NodeEncoding::Utf8));
        if !utf8 {
            return Ok(Value::FALSE);
        }
        let state = state(rt, &args[0])?;
        match string::narrow_units(&text).filter(|units| units.is_ascii()) {
            Some(ascii) => absorb(state, ascii),
            None => {
                let mut bytes = Vec::new();
                string::utf8_lossy_into(text, &mut bytes).map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
                absorb(state, &bytes);
            }
        }
        return Ok(Value::TRUE);
    }
    if buffers::typed_array(&data).is_none() && buffers::data_view(&data).is_none() {
        return Ok(Value::FALSE);
    }
    let state = state(rt, &args[0])?;
    buffers::with_stable_byte_source(rt, data, |bytes| absorb(state, bytes))?;
    Ok(Value::TRUE)
}

fn hash_digest(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let length = args[2];
    let bytes = match &*state(rt, &args[0])?.0.borrow() {
        State::Hash(algorithm, digest) => {
            let size = if algorithm.is_xof() && length.is_int() {
                usize::try_from(length.as_int()).unwrap_or(0)
            } else {
                algorithm.digest_size()
            };
            digest.finish(size)
        }
        State::Hmac(hmac) => hmac.finish(),
    };
    if let Some(encoding) = Gc::<Str>::exact(args[1]).and_then(NodeEncoding::of) {
        return encoding.decode(rt, &bytes);
    }
    match buffers::node_buffer_from_vec(rt, bytes)? {
        Some(buffer) => Ok(buffer),
        None => Err(rt.raise(Exc::SystemError, "node:buffer is not loaded")),
    }
}

fn digest_size(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    Ok(algorithm(args[0]).map_or(Value::UNDEFINED, |algorithm| {
        Value::int(algorithm.digest_size() as i64).expect("small digest size")
    }))
}

// ---------------------------------------------------------------------------------------
// Randomness.
// ---------------------------------------------------------------------------------------

/// The bytes one refill of a thread's pool draws.
const POOL_BYTES: usize = 4096;

/// Requests at least this long are drawn from the kernel directly.
const DIRECT_BYTES: usize = 1024;

/// Forks seen in this process (counted in the child), so a child refills inherited pools.
static FORKS: AtomicU64 = AtomicU64::new(0);

/// Registers [`forked`] once.
#[cfg(not(target_os = "emscripten"))]
static WATCH_FORKS: Once = Once::new();

/// `pthread_atfork` child handler.
#[cfg(not(target_os = "emscripten"))]
extern "C" fn forked() {
    FORKS.fetch_add(1, Ordering::Relaxed);
}

/// A thread's unserved random bytes: `bytes[next..]`, drawn after fork `forks`.
struct Pool {
    bytes: [u8; POOL_BYTES],
    next: usize,
    forks: u64,
}

thread_local! {
    static POOL: RefCell<Pool> = const { RefCell::new(Pool { bytes: [0; POOL_BYTES], next: POOL_BYTES, forks: 0 }) };
}

/// Fills `out` from the kernel's generator.
#[cfg(target_vendor = "apple")]
fn os_random(out: &mut [u8]) -> Result<(), i32> {
    // SAFETY: `out` is writable for its length; arc4random_buf fills all of it and cannot fail.
    unsafe { libc::arc4random_buf(out.as_mut_ptr().cast(), out.len()) };
    Ok(())
}

/// Fills `out` from the kernel's generator.
#[cfg(target_os = "linux")]
fn os_random(out: &mut [u8]) -> Result<(), i32> {
    let mut filled = 0;
    while filled < out.len() {
        let rest = &mut out[filled..];
        // SAFETY: `rest` is writable for its length; getrandom initializes the prefix it reports.
        let count = unsafe { libc::getrandom(rest.as_mut_ptr().cast(), rest.len(), 0) };
        if count >= 0 {
            filled += count.cast_unsigned();
        } else {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
            if errno != libc::EINTR {
                return Err(errno);
            }
        }
    }
    Ok(())
}

/// Fills `out` from the kernel's generator.
#[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
fn os_random(out: &mut [u8]) -> Result<(), i32> {
    for chunk in out.chunks_mut(256) {
        loop {
            // SAFETY: `chunk` is writable for its length (at most 256 bytes, getentropy's
            // limit), and getentropy initializes all of it on success.
            if unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) } == 0 {
                break;
            }
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
            if errno != libc::EINTR {
                return Err(errno);
            }
        }
    }
    Ok(())
}

/// Fills `out` with random bytes: from the thread's pool, refilled (or replaced after a
/// fork) with one draw from the kernel, or from the kernel directly for long requests.
/// Served bytes are erased from the pool.
fn fill_random(out: &mut [u8]) -> Result<(), i32> {
    if out.len() >= DIRECT_BYTES {
        return os_random(out);
    }
    #[cfg(not(target_os = "emscripten"))]
    WATCH_FORKS.call_once(|| {
        // SAFETY: `forked` only bumps an atomic counter, which is async-signal-safe.
        unsafe { libc::pthread_atfork(None, None, Some(forked)) };
    });
    POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        let forks = FORKS.load(Ordering::Relaxed);
        if pool.forks != forks || POOL_BYTES - pool.next < out.len() {
            os_random(&mut pool.bytes)?;
            pool.next = 0;
            pool.forks = forks;
        }
        let range = pool.next..pool.next + out.len();
        out.copy_from_slice(&pool.bytes[range.clone()]);
        pool.bytes[range.clone()].fill(0);
        pool.next = range.end;
        Ok(())
    })
}

/// The `OSError` for a refusal of the kernel's generator.
fn random_error(rt: &mut Rt, errno: i32) -> objects::Raised {
    rt.raise(Exc::OSError, std::io::Error::from_raw_os_error(errno).to_string())
}

/// [`fill_random`], raising `OSError` when the kernel refuses.
fn fill_random_rt(rt: &mut Rt, out: &mut [u8]) -> PyResult<()> {
    fill_random(out).map_err(|errno| random_error(rt, errno))
}

/// `randomFill(target, offset, length)`: the caller validated the range against the target.
fn random_fill(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (Some(offset), Some(length)) = (index(args[1]), index(args[2])) else {
        return Err(rt.raise(Exc::TypeError, "randomFill needs integer offset and length"));
    };
    let result = buffers::with_target(rt, args[0], |bytes| match bytes.get_mut(offset..offset.saturating_add(length)) {
        Some(range) => fill_random(range).map_err(Some),
        None => Err(None),
    })?;
    match result {
        Ok(()) => Ok(Value::UNDEFINED),
        Err(Some(errno)) => Err(random_error(rt, errno)),
        Err(None) => Err(rt.raise(Exc::ValueError, "randomFill range is outside the buffer")),
    }
}

/// A non-negative integer argument.
fn index(value: Value) -> Option<usize> {
    if value.is_int() {
        usize::try_from(value.as_int()).ok()
    } else if value.is_float() && value.as_f64() >= 0.0 && value.as_f64().fract() == 0.0 {
        Some(value.as_f64() as usize)
    } else {
        None
    }
}

/// `randomBytes(size)`: the caller validated `size`.
fn random_bytes(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(size) = index(args[0]) else {
        return Err(rt.raise(Exc::TypeError, "randomBytes needs an integer size"));
    };
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size).map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    bytes.resize(size, 0);
    fill_random_rt(rt, &mut bytes)?;
    match buffers::node_buffer_from_vec(rt, bytes)? {
        Some(buffer) => Ok(buffer),
        None => Err(rt.raise(Exc::SystemError, "node:buffer is not loaded")),
    }
}

/// `randomUuid()`: 16 random bytes with the version (4) and variant (10) bits set, as
/// lowercase hex in groups of 8-4-4-4-12.
fn random_uuid(rt: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    let mut bytes = [0u8; 16];
    fill_random_rt(rt, &mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    string::from_ascii_fn(rt, 36, |out| {
        let mut at = 0;
        for (index, group) in [&bytes[..4], &bytes[4..6], &bytes[6..8], &bytes[8..10], &bytes[10..]].into_iter().enumerate() {
            if index != 0 {
                out[at] = b'-';
                at += 1;
            }
            objects::hex::encode_lower(group, &mut out[at..at + group.len() * 2]);
            at += group.len() * 2;
        }
    })
}

/// `getRandomValues(data)`: Web Crypto's fill of an integer typed array (any class) of at
/// most 65536 bytes; `undefined` for anything else, which the caller rejects.
fn get_random_values(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let data = args[0];
    let Some(array) = buffers::typed_array(&data).filter(|array| !array.kind().is_float()) else {
        return Ok(Value::UNDEFINED);
    };
    // Nothing to fill (a detached array included).
    if array.length() == 0 {
        return Ok(data);
    }
    let filled = buffers::with_target(rt, data, |bytes| (bytes.len() <= 65_536).then(|| fill_random(bytes)))?;
    match filled {
        Some(Ok(())) => Ok(data),
        Some(Err(errno)) => Err(random_error(rt, errno)),
        None => Ok(Value::UNDEFINED),
    }
}

/// `timingSafeEqual(a, b)`: a comparison whose time depends only on the length.
fn timing_safe_equal(_: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let equal = buffers::with_byte_sources(args[0], args[1], |left, right| {
        (left.len() == right.len()).then(|| {
            let difference = left.iter().zip(right).fold(0u8, |acc, (a, b)| acc | (a ^ b));
            core::hint::black_box(difference) == 0
        })
    });
    Ok(match equal.flatten() {
        Some(equal) => Value::from_bool(equal),
        None => Value::UNDEFINED,
    })
}
