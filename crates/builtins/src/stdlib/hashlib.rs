//! Native `_hashlib`: the OpenSSL-style hash, HMAC, PBKDF2 and scrypt interface that
//! `hashlib` and `hmac` prefer, built on the shared digest engines.

use core::cell::RefCell;

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, LeafArg, MethodDef, NativeFn, PyResult, Raised, Rt, SigEffects, Type,
    TypeFlags, bytes, call, dict, int, intern, native, number, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};

use super::hash::hash_input;
use super::release::{self, HeldBytes, NativeMutex};

mod digest;
mod extra;

pub(crate) use digest::{Algorithm, Digest};

/// Registry identity of `_hashlib.HASH`.
pub static HASH_TYPE: TypeKey = TypeKey::new("_hashlib.HASH");
/// Registry identity of `_hashlib.HASHXOF`.
pub static HASHXOF_TYPE: TypeKey = TypeKey::new("_hashlib.HASHXOF");
/// Registry identity of `_hashlib.HMAC`.
pub static HMAC_TYPE: TypeKey = TypeKey::new("_hashlib.HMAC");
/// Registry identity of `_hashlib.UnsupportedDigestmodError`.
pub static UNSUPPORTED_TYPE: TypeKey = TypeKey::new("_hashlib.UnsupportedDigestmodError");

/// The `DeprecationWarning` of the `string` keyword of every hash constructor (3.15).
pub(crate) const STRING_DEPRECATED: &str = "the 'string' keyword parameter is deprecated since Python 3.15 and slated for removal in Python 3.19; use the 'data' keyword parameter or pass the data to hash as a positional argument instead";

/// An HMAC state over any non-XOF algorithm.
#[derive(Clone)]
pub(crate) struct Hmac {
    pub(crate) algorithm: Algorithm,
    inner: Digest,
    outer: Digest,
}

impl Hmac {
    pub(crate) fn new(algorithm: Algorithm, key: &[u8]) -> Self {
        let block = algorithm.block_size();
        let mut padded = if key.len() > block {
            let mut state = algorithm.start();
            state.update(key);
            state.finish(algorithm.digest_size())
        } else {
            key.to_vec()
        };
        padded.resize(block, 0);
        let mut inner = algorithm.start();
        let mut outer = algorithm.start();
        inner.update(&padded.iter().map(|byte| byte ^ 0x36).collect::<Vec<_>>());
        outer.update(&padded.iter().map(|byte| byte ^ 0x5c).collect::<Vec<_>>());
        Self {
            algorithm,
            inner,
            outer,
        }
    }

    pub(crate) fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub(crate) fn finish(&self) -> Vec<u8> {
        let size = self.algorithm.digest_size();
        let mut outer = self.outer.clone();
        outer.update(&self.inner.finish(size));
        outer.finish(size)
    }
}

/// A `HASH`/`HASHXOF` object.
struct Hash {
    algorithm: Algorithm,
    /// Held by every method that uses the state (CPython's per-object `mutex`); updates
    /// longer than `_GIL_MINSIZE` run with the GIL released.
    lock: NativeMutex,
    state: RefCell<Digest>,
}

// SAFETY: plain Rust hashing state; no Python values, no borrow held across Python code.
unsafe impl native::NativeObject for Hash {}

/// An `HMAC` object (shared with `_hmac`).
pub(crate) struct Mac {
    /// Held by every method that uses the state (CPython's per-object `mutex`); updates
    /// longer than `_GIL_MINSIZE` run with the GIL released.
    lock: NativeMutex,
    state: RefCell<Hmac>,
}

// SAFETY: plain Rust hashing state; no Python values, no borrow held across Python code.
unsafe impl native::NativeObject for Mac {}

fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("hash module initialized")
}

/// Bytes of a hash input: `str` is refused, anything else must export a buffer.
pub(crate) fn data_bytes(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    if rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "Strings must be encoded before hashing"));
    }
    match objects::buffer::to_vec(rt, value) {
        Ok(data) => Ok(data),
        Err(error) => {
            if rt.catch(Exc::TypeError) {
                return Err(rt.raise(Exc::TypeError, "object supporting the buffer API required"));
            }
            Err(error)
        }
    }
}

/// A hash input held for hashing without the GIL: `str` is refused, anything else must
/// export a buffer (the errors of [`data_bytes`]).
pub(crate) fn held_data(rt: &mut Rt, value: Value) -> PyResult<HeldBytes> {
    if rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "Strings must be encoded before hashing"));
    }
    match HeldBytes::new(rt, value) {
        Ok(held) => Ok(held),
        Err(error) => {
            if rt.catch(Exc::TypeError) {
                return Err(rt.raise(Exc::TypeError, "object supporting the buffer API required"));
            }
            Err(error)
        }
    }
}

/// Plain bytes-like data (`Py_buffer` without the `str` message).
fn buffer_bytes(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    objects::buffer::to_vec(rt, value)
}

fn unsupported(rt: &mut Rt, message: String) -> Raised {
    let class = registered(rt, &UNSUPPORTED_TYPE);
    rt.raise_class(class, message)
}

/// `UnsupportedDigestmodError` for a name the digest fetch rejected: the message carries
/// OpenSSL's library name (`HASHLIB_UNSUPPORTED_ALGORITHM` after `ERR_R_UNSUPPORTED`).
fn unsupported_name(rt: &mut Rt, name: &str) -> Raised {
    unsupported(
        rt,
        format!("[digital envelope routines] unsupported hash algorithm {name}"),
    )
}

/// `UnsupportedDigestmodError: unsupported hash algorithm str(digestmod)`, for a digestmod
/// refused before any fetch (an XOF, or an object that names no constructor).
fn unsupported_object(rt: &mut Rt, digestmod: Value) -> Raised {
    let text = match objects::repr::to_str(rt, digestmod) {
        Ok(text) => text,
        Err(raised) => return raised,
    };
    let text = Gc::<string::Str>::downcast(text).expect("str() returns a str");
    unsupported(rt, format!("unsupported hash algorithm {}", *text))
}

/// Creates a mutable `ValueError` subclass, as `PyErr_NewException` does.
pub(crate) fn error_class(
    vm: &mut VmThread,
    module: &'static str,
    name: &'static str,
) -> PyResult<Gc<Type>> {
    let base = vm.rt.ty(BuiltinType::ValueError).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[base])?;
    let namespace = dict::new(&mut vm.rt)?;
    let entries = Gc::<dict::Dict>::downcast(namespace).expect("namespace");
    let key = intern::intern_static(&mut vm.rt, "__module__")?;
    let module = intern::intern_static(&mut vm.rt, module)?;
    dict::setitem(&mut vm.rt, entries, key, module)?;
    let name = intern::intern_static(&mut vm.rt, name)?;
    let metaclass = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    let class = call::call(
        &mut vm.rt,
        metaclass,
        &[name, bases, namespace],
        Value::NONE,
    )?;
    Ok(Gc::<Type>::downcast(class).expect("exception class"))
}

fn new_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    module: &'static str,
    methods: &'static [MethodDef],
    bases: &[Gc<Type>],
) -> PyResult<Gc<Type>> {
    if let Some(ty) = vm.registered_type(key) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name,
            module,
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION.union(TypeFlags::BASE_TYPE),
            methods,
        },
        bases,
    )?;
    vm.register_type(key, ty);
    Ok(ty)
}

/// Registers the HMAC object type of `module` (`_hashlib` or `_hmac`).
pub(crate) fn hmac_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    module: &'static str,
) -> PyResult<Gc<Type>> {
    new_type(vm, key, "HMAC", module, HMAC_METHODS, &[])
}

const OPENSSL: [(&str, Algorithm); 12] = [
    ("openssl_md5", Algorithm::Md5),
    ("openssl_sha1", Algorithm::Sha1),
    ("openssl_sha224", Algorithm::Sha224),
    ("openssl_sha256", Algorithm::Sha256),
    ("openssl_sha384", Algorithm::Sha384),
    ("openssl_sha512", Algorithm::Sha512),
    ("openssl_sha3_224", Algorithm::Sha3_224),
    ("openssl_sha3_256", Algorithm::Sha3_256),
    ("openssl_sha3_384", Algorithm::Sha3_384),
    ("openssl_sha3_512", Algorithm::Sha3_512),
    ("openssl_shake_128", Algorithm::Shake128),
    ("openssl_shake_256", Algorithm::Shake256),
];

/// Creates `_hashlib`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&UNSUPPORTED_TYPE).is_none() {
        let class = error_class(vm, "_hashlib", "UnsupportedDigestmodError")?;
        vm.register_type(&UNSUPPORTED_TYPE, class);
    }
    let hash = new_type(vm, &HASH_TYPE, "HASH", "_hashlib", HASH_METHODS, &[])?;
    let xof = new_type(
        vm,
        &HASHXOF_TYPE,
        "HASHXOF",
        "_hashlib",
        XOF_METHODS,
        &[hash],
    )?;
    let hmac = hmac_type(vm, &HMAC_TYPE, "_hashlib")?;
    let module = crate::module::new(vm, "_hashlib")?;
    let doc = string::from_str(&mut vm.rt, "OpenSSL interface for hashlib module")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    crate::module::add(vm, module, "HASH", hash.value(&vm.rt))?;
    crate::module::add(vm, module, "HASHXOF", xof.value(&vm.rt))?;
    crate::module::add(vm, module, "HMAC", hmac.value(&vm.rt))?;
    let error = vm
        .registered_type(&UNSUPPORTED_TYPE)
        .expect("error")
        .value(&vm.rt);
    crate::module::add(vm, module, "UnsupportedDigestmodError", error)?;
    crate::module::add(vm, module, "_GIL_MINSIZE", Value::int(2048).expect("small"))?;
    let constructors = dict::new(&mut vm.rt)?;
    let constructor_entries = Gc::<dict::Dict>::downcast(constructors).expect("dict");
    for def in FUNCTIONS {
        let function = crate::module::native(&mut vm.rt, module, def)?;
        if let Some((_, algorithm)) = OPENSSL.iter().find(|entry| entry.0 == def.name) {
            let name = string::from_str(&mut vm.rt, algorithm.name())?;
            dict::setitem(&mut vm.rt, constructor_entries, function, name)?;
        }
    }
    let proxy_type = vm.rt.ty(BuiltinType::MappingProxy).value(&vm.rt);
    let proxy = call::call(&mut vm.rt, proxy_type, &[constructors], Value::NONE)?;
    crate::module::add(vm, module, "_constructors", proxy)?;
    let frozenset = vm.rt.ty(BuiltinType::FrozenSet).value(&vm.rt);
    let list = objects::list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<objects::list::List>::exact(list).expect("list");
    for algorithm in Algorithm::all() {
        let name = string::from_str(&mut vm.rt, algorithm.name())?;
        objects::list::append(&mut vm.rt, items, name)?;
    }
    let meth_names = call::call(&mut vm.rt, frozenset, &[list], Value::NONE)?;
    crate::module::add(vm, module, "openssl_md_meth_names", meth_names)?;
    Ok(module)
}

fn make_hash(rt: &mut Rt, algorithm: Algorithm, data: Option<HeldBytes>) -> PyResult<Value> {
    let key = if algorithm.is_xof() {
        &HASHXOF_TYPE
    } else {
        &HASH_TYPE
    };
    let ty = registered(rt, key);
    let mut state = algorithm.start();
    if let Some(data) = data {
        hash_input(rt, &mut state, data.as_slice(), Digest::update);
        data.release(rt);
    }
    native::alloc(
        rt,
        ty,
        Hash {
            algorithm,
            lock: NativeMutex::new(),
            state: RefCell::new(state),
        },
    )
}

/// The initial data of a constructor: `data` or the deprecated `string` (which warns).
fn initial(rt: &mut Rt, data: Value, string_arg: Value) -> PyResult<Option<HeldBytes>> {
    let data_given = !data.is_missing();
    let string_given = !string_arg.is_missing();
    let value = match (data_given, string_given) {
        (true, true) => {
            return Err(rt.raise(
                Exc::TypeError,
                "'data' and 'string' are mutually exclusive and support for 'string' keyword parameter is slated for removal in a future version.",
            ));
        }
        (true, false) => data,
        (false, true) => {
            rt.warn(Exc::DeprecationWarning, STRING_DEPRECATED, 1)?;
            string_arg
        }
        (false, false) => return Ok(None),
    };
    held_data(rt, value).map(Some)
}

fn hash_new(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [name, data, _security, string_arg] = super::clinic::bind_keywords(
        rt,
        "new",
        args,
        names,
        ["name", "data", "usedforsecurity", "string"],
        1,
    )?;
    let Some(text) = Gc::<string::Str>::downcast(name) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "new() argument 'name' must be str, not {}",
                rt.type_name(name)
            ),
        ));
    };
    let name = text.to_string();
    let Some(algorithm) = Algorithm::lookup(&name) else {
        return Err(unsupported_name(rt, &name));
    };
    let data = initial(rt, data, string_arg)?;
    make_hash(rt, algorithm, data)
}

macro_rules! constructor {
    ($function:ident, $name:literal, $algorithm:expr) => {
        fn $function(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            let [data, _security, string_arg] = super::clinic::bind_keywords(
                rt,
                $name,
                args,
                names,
                ["data", "usedforsecurity", "string"],
                0,
            )?;
            let data = initial(rt, data, string_arg)?;
            make_hash(rt, $algorithm, data)
        }
    };
}

constructor!(openssl_md5, "openssl_md5", Algorithm::Md5);
constructor!(openssl_sha1, "openssl_sha1", Algorithm::Sha1);
constructor!(openssl_sha224, "openssl_sha224", Algorithm::Sha224);
constructor!(openssl_sha256, "openssl_sha256", Algorithm::Sha256);
constructor!(openssl_sha384, "openssl_sha384", Algorithm::Sha384);
constructor!(openssl_sha512, "openssl_sha512", Algorithm::Sha512);
constructor!(openssl_sha3_224, "openssl_sha3_224", Algorithm::Sha3_224);
constructor!(openssl_sha3_256, "openssl_sha3_256", Algorithm::Sha3_256);
constructor!(openssl_sha3_384, "openssl_sha3_384", Algorithm::Sha3_384);
constructor!(openssl_sha3_512, "openssl_sha3_512", Algorithm::Sha3_512);
constructor!(openssl_shake_128, "openssl_shake_128", Algorithm::Shake128);
constructor!(openssl_shake_256, "openssl_shake_256", Algorithm::Shake256);

fn hash_object<'a>(rt: &mut Rt, this: &'a Value) -> PyResult<&'a Hash> {
    native::get::<Hash>(this).ok_or_else(|| rt.raise(Exc::TypeError, "invalid HASH object"))
}

/// The algorithm and a copy of the state, taken under the object's lock.
fn hash_state(rt: &mut Rt, this: Value) -> PyResult<(Algorithm, Digest)> {
    let hash = hash_object(rt, &this)?;
    let _guard = hash.lock.lock(rt);
    Ok((hash.algorithm, hash.state.borrow().clone()))
}

fn hex(data: &[u8]) -> String {
    use core::fmt::Write as _;
    let mut text = String::with_capacity(2 * data.len());
    for byte in data {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn hash_update(rt: &mut Rt, this: Value, data: Value) -> PyResult<Value> {
    let data = held_data(rt, data)?;
    let Some(hash) = native::get::<Hash>(&this) else {
        data.release(rt);
        return Err(rt.raise(Exc::TypeError, "invalid HASH object"));
    };
    let guard = hash.lock.lock(rt);
    hash_input(
        rt,
        &mut *hash.state.borrow_mut(),
        data.as_slice(),
        Digest::update,
    );
    drop(guard);
    data.release(rt);
    Ok(Value::NONE)
}

fn hash_digest(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (algorithm, state) = hash_state(rt, this)?;
    bytes::from_bytes(rt, &state.finish(algorithm.digest_size()))
}

fn hash_hexdigest(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (algorithm, state) = hash_state(rt, this)?;
    string::from_str(rt, &hex(&state.finish(algorithm.digest_size())))
}

fn xof_length(rt: &mut Rt, args: &[Value], names: Value, function: &str) -> PyResult<usize> {
    let [length] = super::clinic::bind_keywords(rt, function, args, names, ["length"], 1)?;
    let length = number::index(rt, length)?;
    let Some(length) = int::to_i64(length) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    };
    usize::try_from(length).map_err(|_| rt.raise(Exc::ValueError, "length cannot be negative"))
}

fn xof_digest(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let length = xof_length(rt, args, names, "digest")?;
    let (_, state) = hash_state(rt, this)?;
    bytes::from_bytes(rt, &state.finish(length))
}

fn xof_hexdigest(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let length = xof_length(rt, args, names, "hexdigest")?;
    let (_, state) = hash_state(rt, this)?;
    string::from_str(rt, &hex(&state.finish(length)))
}

fn hash_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let (algorithm, state) = hash_state(rt, this)?;
    let ty = rt.type_of(this);
    native::alloc(
        rt,
        ty,
        Hash {
            algorithm,
            lock: NativeMutex::new(),
            state: RefCell::new(state),
        },
    )
}

fn hash_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let algorithm = hash_object(rt, &this)?.algorithm;
    string::from_str(rt, algorithm.name())
}

fn hash_digest_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let algorithm = hash_object(rt, &this)?.algorithm;
    int::from_i64(rt, algorithm.digest_size() as i64)
}

fn hash_block_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let algorithm = hash_object(rt, &this)?.algorithm;
    int::from_i64(rt, algorithm.block_size() as i64)
}

fn hash_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let algorithm = hash_object(rt, &this)?.algorithm;
    let kind = if algorithm.is_xof() {
        "HASHXOF"
    } else {
        "HASH"
    };
    let text = format!(
        "<{} _hashlib.{kind} object @ {:#x}>",
        algorithm.name(),
        this.id()
    );
    string::from_str(rt, &text)
}

static HASH_METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(hash_repr)),
    MethodDef::method("update", NativeFn::OneArg(hash_update)).with_doc(
        "update($self, obj, /)\n--\n\nUpdate this hash object's state with the provided string.",
    ).as_leaf_when(LOCKED, SHORT_DATA),
    MethodDef::method("digest", NativeFn::NoArgs(hash_digest))
        .with_doc("digest($self, /)\n--\n\nReturn the digest value as a bytes object.")
        .as_leaf(LOCKED),
    MethodDef::method("hexdigest", NativeFn::NoArgs(hash_hexdigest)).with_doc(
        "hexdigest($self, /)\n--\n\nReturn the digest value as a string of hexadecimal digits.",
    ).as_leaf(LOCKED),
    MethodDef::method("copy", NativeFn::NoArgs(hash_copy))
        .with_doc("copy($self, /)\n--\n\nReturn a copy of the hash object.")
        .as_leaf(LOCKED),
    MethodDef::getter("name", hash_name),
    MethodDef::getter("digest_size", hash_digest_size),
    MethodDef::getter("block_size", hash_block_size),
];

static XOF_METHODS: &[MethodDef] = &[
    MethodDef::method("digest", NativeFn::Keywords(xof_digest))
        .with_doc("digest($self, /, length)\n--\n\nReturn the digest value as a bytes object."),
    MethodDef::method("hexdigest", NativeFn::Keywords(xof_hexdigest))
        .with_doc("hexdigest($self, /, length)\n--\n\nReturn the digest value as a string of hexadecimal digits."),
];

/// Resolves an HMAC `digestmod`: a name, or one of this module's constructors.
fn hmac_algorithm(rt: &mut Rt, digestmod: Value) -> PyResult<Algorithm> {
    if digestmod.is_missing() {
        return Err(rt.raise(Exc::TypeError, "Missing required parameter 'digestmod'."));
    }
    if let Some(text) = Gc::<string::Str>::downcast(digestmod) {
        let name = text.to_string();
        return match Algorithm::lookup(&name) {
            Some(algorithm) if algorithm.is_xof() => Err(unsupported_object(rt, digestmod)),
            Some(algorithm) => Ok(algorithm),
            None => Err(unsupported_name(rt, &name)),
        };
    }
    // CPython looks the object up in its constructor dict, so an unhashable digestmod fails
    // with the dict-key error.
    let table = dict::new(rt)?;
    let table = Gc::<dict::Dict>::exact(table).expect("new dict");
    dict::lookup(rt, table, digestmod)?;
    let algorithm = {
        let key = intern::intern_static(rt, "__name__")?;
        match objects::attribute::getattr_opt(rt, digestmod, key)? {
            Some(name) => Gc::<string::Str>::downcast(name).and_then(|name| {
                let name = name.to_string();
                OPENSSL
                    .iter()
                    .find(|entry| entry.0 == name)
                    .map(|entry| entry.1)
            }),
            None => None,
        }
    };
    match algorithm {
        Some(algorithm) if !algorithm.is_xof() => Ok(algorithm),
        _ => Err(unsupported_object(rt, digestmod)),
    }
}

/// Allocates an HMAC object of type `key`.
pub(crate) fn make_hmac(rt: &mut Rt, key: &'static TypeKey, hmac: Hmac) -> PyResult<Value> {
    let ty = registered(rt, key);
    native::alloc(
        rt,
        ty,
        Mac {
            lock: NativeMutex::new(),
            state: RefCell::new(hmac),
        },
    )
}

/// Feeds the optional constructor message `msg` to a new HMAC state (`None` or absent: no
/// message), with the GIL released for long messages.
pub(crate) fn initial_message(rt: &mut Rt, hmac: &mut Hmac, msg: Value) -> PyResult<()> {
    if !msg.is_missing() && !msg.is_none() {
        let msg = held_data(rt, msg)?;
        hash_input(rt, hmac, msg.as_slice(), Hmac::update);
        msg.release(rt);
    }
    Ok(())
}

fn hmac_new(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [key, msg, digestmod] =
        super::clinic::bind_keywords(rt, "hmac_new", args, names, ["key", "msg", "digestmod"], 1)?;
    let key = buffer_bytes(rt, key)?;
    let algorithm = hmac_algorithm(rt, digestmod)?;
    let mut hmac = Hmac::new(algorithm, &key);
    initial_message(rt, &mut hmac, msg)?;
    make_hmac(rt, &HMAC_TYPE, hmac)
}

fn hmac_digest_fn(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [key, msg, digest] =
        super::clinic::bind_keywords(rt, "hmac_digest", args, names, ["key", "msg", "digest"], 3)?;
    let key = buffer_bytes(rt, key)?;
    let msg = HeldBytes::new(rt, msg)?;
    let algorithm = match hmac_algorithm(rt, digest) {
        Ok(algorithm) => algorithm,
        Err(raised) => {
            msg.release(rt);
            return Err(raised);
        }
    };
    let input = msg.as_slice();
    let mac = release::released(rt, || {
        let mut hmac = Hmac::new(algorithm, &key);
        hmac.update(input);
        hmac.finish()
    });
    msg.release(rt);
    bytes::from_bytes(rt, &mac)
}

/// A copy of the HMAC state, taken under the object's lock.
fn mac_state(rt: &mut Rt, this: Value) -> PyResult<Hmac> {
    let Some(mac) = native::get::<Mac>(&this) else {
        return Err(rt.raise(Exc::TypeError, "invalid HMAC object"));
    };
    let _guard = mac.lock.lock(rt);
    Ok(mac.state.borrow().clone())
}

fn mac_update(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [msg] = super::clinic::bind_keywords(rt, "update", args, names, ["msg"], 1)?;
    let data = held_data(rt, msg)?;
    let Some(mac) = native::get::<Mac>(&this) else {
        data.release(rt);
        return Err(rt.raise(Exc::TypeError, "invalid HMAC object"));
    };
    let guard = mac.lock.lock(rt);
    hash_input(
        rt,
        &mut *mac.state.borrow_mut(),
        data.as_slice(),
        Hmac::update,
    );
    drop(guard);
    data.release(rt);
    Ok(Value::NONE)
}

fn mac_digest(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = mac_state(rt, this)?;
    bytes::from_bytes(rt, &state.finish())
}

fn mac_hexdigest(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = mac_state(rt, this)?;
    string::from_str(rt, &hex(&state.finish()))
}

fn mac_copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = mac_state(rt, this)?;
    let ty = rt.type_of(this);
    native::alloc(
        rt,
        ty,
        Mac {
            lock: NativeMutex::new(),
            state: RefCell::new(state),
        },
    )
}

fn mac_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = mac_state(rt, this)?;
    string::from_str(rt, &format!("hmac-{}", state.algorithm.name()))
}

fn mac_digest_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = mac_state(rt, this)?;
    int::from_i64(rt, state.algorithm.digest_size() as i64)
}

fn mac_block_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = mac_state(rt, this)?;
    int::from_i64(rt, state.algorithm.block_size() as i64)
}

fn mac_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let state = mac_state(rt, this)?;
    let text = format!(
        "<{} HMAC object @ {:#x}>",
        state.algorithm.name(),
        this.id()
    );
    string::from_str(rt, &text)
}

static HMAC_METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(mac_repr)),
    MethodDef::method("update", NativeFn::Keywords(mac_update))
        .with_doc("update($self, /, msg)\n--\n\nUpdate the HMAC object with msg."),
    MethodDef::method("digest", NativeFn::NoArgs(mac_digest))
        .with_doc("digest($self, /)\n--\n\nReturn the digest of the bytes passed to the update() method so far."),
    MethodDef::method("hexdigest", NativeFn::NoArgs(mac_hexdigest))
        .with_doc("hexdigest($self, /)\n--\n\nReturn hexadecimal digest of the bytes passed to the update() method so far.\n\nThis may be used to exchange the value safely in email or other non-binary\nenvironments."),
    MethodDef::method("copy", NativeFn::NoArgs(mac_copy))
        .with_doc("copy($self, /)\n--\n\nReturn a copy (\"clone\") of the HMAC object."),
    MethodDef::getter("name", mac_name),
    MethodDef::getter("digest_size", mac_digest_size),
    MethodDef::getter("block_size", mac_block_size),
];

/// PBKDF2-HMAC (RFC 8018).
fn pbkdf2(
    algorithm: Algorithm,
    password: &[u8],
    salt: &[u8],
    iterations: u64,
    length: usize,
) -> Vec<u8> {
    let base = Hmac::new(algorithm, password);
    let size = algorithm.digest_size();
    let mut output = Vec::with_capacity(length);
    let mut block: u32 = 1;
    while output.len() < length {
        let mut mac = base.clone();
        mac.update(salt);
        mac.update(&block.to_be_bytes());
        let mut u = mac.finish();
        let mut t = u.clone();
        for _ in 1..iterations {
            let mut mac = base.clone();
            mac.update(&u);
            u = mac.finish();
            for (a, b) in t.iter_mut().zip(&u) {
                *a ^= b;
            }
        }
        let take = size.min(length - output.len());
        output.extend_from_slice(&t[..take]);
        block += 1;
    }
    output
}

fn pbkdf2_hmac(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [hash_name, password, salt, iterations, dklen] = super::clinic::bind_keywords(
        rt,
        "pbkdf2_hmac",
        args,
        names,
        ["hash_name", "password", "salt", "iterations", "dklen"],
        4,
    )?;
    let Some(name) = Gc::<string::Str>::downcast(hash_name) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "pbkdf2_hmac() argument 'hash_name' must be str, not {}",
                rt.type_name(hash_name)
            ),
        ));
    };
    let name = name.to_string();
    let password = buffer_bytes(rt, password)?;
    let salt = buffer_bytes(rt, salt)?;
    let iterations = number::index(rt, iterations)?;
    let iterations = int::to_i64(iterations).unwrap_or(i64::MAX);
    // The digest is fetched before the iteration and length checks.
    let Some(algorithm) = Algorithm::lookup(&name) else {
        return Err(unsupported_name(rt, &name));
    };
    if iterations < 1 {
        return Err(rt.raise(Exc::ValueError, "iteration value must be greater than 0."));
    }
    if iterations > i64::from(i32::MAX) {
        return Err(rt.raise(Exc::OverflowError, "iteration value is too great."));
    }
    // An XOF reports digest size 0, so only an explicit length reaches OpenSSL's refusal.
    let length = if dklen.is_missing() || dklen.is_none() {
        if algorithm.is_xof() {
            0
        } else {
            algorithm.digest_size() as i64
        }
    } else {
        let value = number::index(rt, dklen)?;
        int::to_i64(value).unwrap_or(i64::MAX)
    };
    if length < 1 {
        return Err(rt.raise(Exc::ValueError, "key length must be greater than 0."));
    }
    if length > i64::from(i32::MAX) {
        return Err(rt.raise(Exc::OverflowError, "key length is too great."));
    }
    if algorithm.is_xof() {
        return Err(rt.raise(
            Exc::ValueError,
            "[Provider routines] xof digests not allowed",
        ));
    }
    let key = release::released(rt, || {
        pbkdf2(
            algorithm,
            &password,
            &salt,
            iterations as u64,
            length as usize,
        )
    });
    bytes::from_bytes(rt, &key)
}

fn salsa20_8(block: &mut [u32; 16]) {
    let mut x = *block;
    for _ in 0..4 {
        for &(a, b, c, d) in &[
            (4, 0, 12, 7),
            (8, 4, 0, 9),
            (12, 8, 4, 13),
            (0, 12, 8, 18),
            (9, 5, 1, 7),
            (13, 9, 5, 9),
            (1, 13, 9, 13),
            (5, 1, 13, 18),
            (14, 10, 6, 7),
            (2, 14, 10, 9),
            (6, 2, 14, 13),
            (10, 6, 2, 18),
            (3, 15, 11, 7),
            (7, 3, 15, 9),
            (11, 7, 3, 13),
            (15, 11, 7, 18),
            (1, 0, 3, 7),
            (2, 1, 0, 9),
            (3, 2, 1, 13),
            (0, 3, 2, 18),
            (6, 5, 4, 7),
            (7, 6, 5, 9),
            (4, 7, 6, 13),
            (5, 4, 7, 18),
            (11, 10, 9, 7),
            (8, 11, 10, 9),
            (9, 8, 11, 13),
            (10, 9, 8, 18),
            (12, 15, 14, 7),
            (13, 12, 15, 9),
            (14, 13, 12, 13),
            (15, 14, 13, 18),
        ] {
            x[a] ^= x[b].wrapping_add(x[c]).rotate_left(d);
        }
    }
    for (word, mixed) in block.iter_mut().zip(x) {
        *word = word.wrapping_add(mixed);
    }
}

/// scrypt's `BlockMix` over `2 * r` 64-byte blocks of 16 words.
fn block_mix(input: &[u32], output: &mut [u32], r: usize) {
    let mut x = [0_u32; 16];
    x.copy_from_slice(&input[(2 * r - 1) * 16..2 * r * 16]);
    for i in 0..2 * r {
        for (word, value) in x.iter_mut().zip(&input[i * 16..(i + 1) * 16]) {
            *word ^= value;
        }
        salsa20_8(&mut x);
        let target = if i % 2 == 0 { i / 2 } else { r + i / 2 };
        output[target * 16..(target + 1) * 16].copy_from_slice(&x);
    }
}

fn ro_mix(block: &mut [u8], n: usize, r: usize) {
    let words = 32 * r;
    let mut x: Vec<u32> = block
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| u32::from_le_bytes(*bytes))
        .collect();
    let mut v = vec![0_u32; n * words];
    let mut y = vec![0_u32; words];
    for i in 0..n {
        v[i * words..(i + 1) * words].copy_from_slice(&x);
        block_mix(&x, &mut y, r);
        core::mem::swap(&mut x, &mut y);
    }
    for _ in 0..n {
        let j = (x[(2 * r - 1) * 16] as usize) & (n - 1);
        for (a, b) in x.iter_mut().zip(&v[j * words..(j + 1) * words]) {
            *a ^= b;
        }
        block_mix(&x, &mut y, r);
        core::mem::swap(&mut x, &mut y);
    }
    for (bytes, word) in block.as_chunks_mut::<4>().0.iter_mut().zip(x) {
        *bytes = word.to_le_bytes();
    }
}

fn scrypt(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [password, salt, n, r, p, maxmem, dklen] = super::clinic::bind_keywords(
        rt,
        "scrypt",
        args,
        names,
        ["password", "salt", "n", "r", "p", "maxmem", "dklen"],
        5,
    )?;
    let password = buffer_bytes(rt, password)?;
    let salt = buffer_bytes(rt, salt)?;
    // `n`, `r` and `p` convert as C `unsigned long`, `maxmem` and `dklen` as C `long`, as the
    // clinic converters of CPython's `Modules/_hashopenssl.c` do.
    let mut unsigned = [0_u64; 3];
    for (slot, value) in unsigned.iter_mut().zip([n, r, p]) {
        let value = number::index(rt, value)?;
        if int::is_negative(value) {
            return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
        }
        let Some(converted) = int::small(value).and_then(|value| u64::try_from(value).ok()) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large for C unsigned long",
            ));
        };
        *slot = converted;
    }
    let mut signed = [0_i64, 64];
    for (slot, value) in signed.iter_mut().zip([maxmem, dklen]) {
        if value.is_missing() {
            continue;
        }
        let value = number::index(rt, value)?;
        let Some(converted) = int::to_i64(value) else {
            return Err(rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C long",
            ));
        };
        *slot = converted;
    }
    let [n, r, p] = unsigned;
    let [maxmem, dklen] = signed;
    if n < 2 || (n & (n - 1)) != 0 {
        return Err(rt.raise(Exc::ValueError, "n must be a power of 2"));
    }
    if !(0..=i64::from(i32::MAX)).contains(&maxmem) {
        return Err(rt.raise(
            Exc::ValueError,
            "maxmem must be positive and at most 2147483647",
        ));
    }
    if dklen < 1 || dklen > i64::from(i32::MAX) {
        return Err(rt.raise(
            Exc::ValueError,
            "dklen must be at least 1 and at most 2147483647",
        ));
    }
    if r < 1 || p < 1 {
        return Err(rt.raise(
            Exc::ValueError,
            "invalid parameter combination for n, r, p, and maxmem",
        ));
    }
    let limit = if maxmem == 0 {
        32 * 1024 * 1024
    } else {
        maxmem.cast_unsigned()
    };
    // OpenSSL's `scrypt_alg` checks, in its order: p * r below 2**30 - 1, N below 2**(16 r),
    // the B buffer within `INT_MAX`, then B plus V (`128 r (N + 2)` bytes) within maxmem.
    let pr_max: u64 = (1 << 30) - 1;
    let exceeded = p > pr_max / r
        || (16 * r <= 63 && n >= 1 << (16 * r))
        || 128 * r * p > u64::from(i32::MAX.cast_unsigned())
        || n + 2 > u64::MAX / 128 / r
        || (128 * r * p)
            .checked_add(128 * r * (n + 2))
            .is_none_or(|total| total > limit);
    if exceeded {
        return Err(rt.raise(
            Exc::ValueError,
            "[digital envelope routines] memory limit exceeded",
        ));
    }
    let (n, r, p) = (n as usize, r as usize, p as usize);
    let key = release::released(rt, || {
        let mut blocks = pbkdf2(Algorithm::Sha256, &password, &salt, 1, p * 128 * r);
        for block in blocks.chunks_mut(128 * r) {
            ro_mix(block, n, r);
        }
        pbkdf2(Algorithm::Sha256, &password, &blocks, 1, dklen as usize)
    });
    bytes::from_bytes(rt, &key)
}

/// Constant-time comparison of two ASCII strings or two bytes-like objects.
pub(crate) fn compare_digest(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (a, b) = (args[0], args[1]);
    let (left, right) = match (
        Gc::<string::Str>::downcast(a),
        Gc::<string::Str>::downcast(b),
    ) {
        (Some(left), Some(right)) => {
            if !string::is_ascii(left) || !string::is_ascii(right) {
                return Err(rt.raise(
                    Exc::TypeError,
                    "comparing strings with non-ASCII characters is not supported",
                ));
            }
            (
                left.to_string().into_bytes(),
                right.to_string().into_bytes(),
            )
        }
        (None, None) if bytes_like(rt, a) && bytes_like(rt, b) => {
            (buffer_bytes(rt, a)?, buffer_bytes(rt, b)?)
        }
        (None, None) => {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "unsupported operand types(s) or combination of types: '{}' and '{}'",
                    rt.type_name(a),
                    rt.type_name(b)
                ),
            ));
        }
        (Some(_), None) => {
            return Err(rt.raise(
                Exc::TypeError,
                format!("a bytes-like object is required, not '{}'", rt.type_name(a)),
            ));
        }
        (None, Some(_)) => {
            return Err(rt.raise(
                Exc::TypeError,
                format!("a bytes-like object is required, not '{}'", rt.type_name(b)),
            ));
        }
    };
    let mut difference = u8::from(left.len() != right.len());
    for (index, byte) in right.iter().enumerate() {
        difference |= byte ^ left.get(index).copied().unwrap_or(!byte);
    }
    Ok(Value::from_bool(difference == 0))
}

fn bytes_like(rt: &Rt, value: Value) -> bool {
    rt.type_of(value).buffer_ops().is_some() || bytes::len(value).is_some()
}

const fn get_fips_mode(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::int(0).expect("zero"))
}

// Leaf declarations (`MethodDef::as_leaf_when`, ADR 0223). Input of at most `_GIL_MINSIZE`
// (2048 bytes) is hashed with the GIL held (`hash_input`); an exact `bytes` exports without
// Python. A new object's lock is free; an existing object's lock may be held by a thread
// hashing a long buffer, and waiting for it releases the GIL (`SigEffects::YIELDS`).

/// A constructor's or `update`'s data for which nothing releases the GIL.
const SHORT_DATA: &[LeafArg] = &[LeafArg::Bytes { max_len: super::hash::GIL_MINSIZE as u32 }];
/// A constructor allocates its object and raises (`MemoryError`).
const CONSTRUCTOR: SigEffects = SigEffects::ALLOCATES.union(SigEffects::THROWS);
/// A method takes the object's lock, which may wait with the GIL released.
const LOCKED: SigEffects = CONSTRUCTOR.union(SigEffects::YIELDS);

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("new", NativeFn::Keywords(hash_new)),
    MethodDef::method("openssl_md5", NativeFn::Keywords(openssl_md5)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha1", NativeFn::Keywords(openssl_sha1)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha224", NativeFn::Keywords(openssl_sha224)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha256", NativeFn::Keywords(openssl_sha256)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha384", NativeFn::Keywords(openssl_sha384)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha512", NativeFn::Keywords(openssl_sha512)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha3_224", NativeFn::Keywords(openssl_sha3_224)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha3_256", NativeFn::Keywords(openssl_sha3_256)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha3_384", NativeFn::Keywords(openssl_sha3_384)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_sha3_512", NativeFn::Keywords(openssl_sha3_512)).as_leaf_when(CONSTRUCTOR, SHORT_DATA),
    MethodDef::method("openssl_shake_128", NativeFn::Keywords(openssl_shake_128)),
    MethodDef::method("openssl_shake_256", NativeFn::Keywords(openssl_shake_256)),
    MethodDef::method("hmac_new", NativeFn::Keywords(hmac_new)),
    MethodDef::method("hmac_digest", NativeFn::Keywords(hmac_digest_fn)),
    MethodDef::method("pbkdf2_hmac", NativeFn::Keywords(pbkdf2_hmac)),
    MethodDef::method("scrypt", NativeFn::Keywords(scrypt)),
    MethodDef::method(
        "compare_digest",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: compare_digest,
        },
    ),
    MethodDef::method("get_fips_mode", NativeFn::NoArgs(get_fips_mode)),
];
