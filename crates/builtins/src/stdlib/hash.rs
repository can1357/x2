//! Shared streaming hash objects for the standard-library modules without OpenSSL.
//!
//! BLAKE2 snapshots key/salt/person before numeric conversions: unlike CPython, a later
//! custom `__index__`/`__bool__` mutation of those buffers does not change this constructor.
//! The SHA3 `implementation` metadata is `Rust`, reflecting this backend rather than HACL.

use core::cell::RefCell;

use abi::Value;
use objects::buffer::{self, BufferFlags};
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, bytes, int, intern, number,
    string, tuple,
};
use vm::{TypeKey, VmThread};

use super::release::{self, NativeMutex};

pub(crate) mod blake2;
pub(crate) mod md5;
pub(crate) mod sha1;
pub(crate) mod sha2;
pub(crate) mod sha3;

/// Message length above which hashing runs with the GIL released (CPython's
/// `HASHLIB_GIL_MINSIZE`, exported as `_GIL_MINSIZE`).
pub(crate) const GIL_MINSIZE: usize = 2048;

/// Runs `update` over `data`, with the GIL released when the message is longer than
/// [`GIL_MINSIZE`] (CPython's `HASHLIB_EXTERNAL_INSTRUCTIONS_*`); a hash object's state is
/// passed with the object's lock held.
pub(crate) fn hash_input<S: Send>(
    rt: &mut Rt,
    state: &mut S,
    data: &[u8],
    update: fn(&mut S, &[u8]),
) {
    if data.len() > GIL_MINSIZE {
        release::released(rt, || update(state, data));
    } else {
        update(state, data);
    }
}

macro_rules! hash_keys {
    ($(($key:ident, $name:literal)),+ $(,)?) => {
        $(#[doc = concat!("Registry identity of the native `", $name, "` hash type.")]
        pub static $key: TypeKey = TypeKey::new($name);)+
    };
}

hash_keys! {
    (MD5_TYPE, "md5"),
    (SHA1_TYPE, "sha1"),
    (SHA224_TYPE, "SHA224Type"),
    (SHA256_TYPE, "SHA256Type"),
    (SHA384_TYPE, "SHA384Type"),
    (SHA512_TYPE, "SHA512Type"),
    (SHA3_224_TYPE, "sha3_224"),
    (SHA3_256_TYPE, "sha3_256"),
    (SHA3_384_TYPE, "sha3_384"),
    (SHA3_512_TYPE, "sha3_512"),
    (SHAKE128_TYPE, "shake_128"),
    (SHAKE256_TYPE, "shake_256"),
    (BLAKE2B_TYPE, "blake2b"),
    (BLAKE2S_TYPE, "blake2s"),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Algorithm {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Sha3_224,
    Sha3_256,
    Sha3_384,
    Sha3_512,
    Shake128,
    Shake256,
    Blake2b,
    Blake2s,
}

struct Specification {
    algorithm: Algorithm,
    key: &'static TypeKey,
    name: &'static str,
    type_name: &'static str,
    module: &'static str,
    exported_type: Option<&'static str>,
    digest_size: usize,
    block_size: usize,
}

static SPECS: &[Specification] = &[
    Specification {
        algorithm: Algorithm::Md5,
        key: &MD5_TYPE,
        name: "md5",
        type_name: "md5",
        module: "_md5",
        exported_type: Some("MD5Type"),
        digest_size: 16,
        block_size: 64,
    },
    Specification {
        algorithm: Algorithm::Sha1,
        key: &SHA1_TYPE,
        name: "sha1",
        type_name: "sha1",
        module: "_sha1",
        exported_type: Some("SHA1Type"),
        digest_size: 20,
        block_size: 64,
    },
    Specification {
        algorithm: Algorithm::Sha224,
        key: &SHA224_TYPE,
        name: "sha224",
        type_name: "SHA224Type",
        module: "_sha2",
        exported_type: Some("SHA224Type"),
        digest_size: 28,
        block_size: 64,
    },
    Specification {
        algorithm: Algorithm::Sha256,
        key: &SHA256_TYPE,
        name: "sha256",
        type_name: "SHA256Type",
        module: "_sha2",
        exported_type: Some("SHA256Type"),
        digest_size: 32,
        block_size: 64,
    },
    Specification {
        algorithm: Algorithm::Sha384,
        key: &SHA384_TYPE,
        name: "sha384",
        type_name: "SHA384Type",
        module: "_sha2",
        exported_type: Some("SHA384Type"),
        digest_size: 48,
        block_size: 128,
    },
    Specification {
        algorithm: Algorithm::Sha512,
        key: &SHA512_TYPE,
        name: "sha512",
        type_name: "SHA512Type",
        module: "_sha2",
        exported_type: Some("SHA512Type"),
        digest_size: 64,
        block_size: 128,
    },
    Specification {
        algorithm: Algorithm::Sha3_224,
        key: &SHA3_224_TYPE,
        name: "sha3_224",
        type_name: "sha3_224",
        module: "_sha3",
        exported_type: None,
        digest_size: 28,
        block_size: 144,
    },
    Specification {
        algorithm: Algorithm::Sha3_256,
        key: &SHA3_256_TYPE,
        name: "sha3_256",
        type_name: "sha3_256",
        module: "_sha3",
        exported_type: None,
        digest_size: 32,
        block_size: 136,
    },
    Specification {
        algorithm: Algorithm::Sha3_384,
        key: &SHA3_384_TYPE,
        name: "sha3_384",
        type_name: "sha3_384",
        module: "_sha3",
        exported_type: None,
        digest_size: 48,
        block_size: 104,
    },
    Specification {
        algorithm: Algorithm::Sha3_512,
        key: &SHA3_512_TYPE,
        name: "sha3_512",
        type_name: "sha3_512",
        module: "_sha3",
        exported_type: None,
        digest_size: 64,
        block_size: 72,
    },
    Specification {
        algorithm: Algorithm::Shake128,
        key: &SHAKE128_TYPE,
        name: "shake_128",
        type_name: "shake_128",
        module: "_sha3",
        exported_type: None,
        digest_size: 0,
        block_size: 168,
    },
    Specification {
        algorithm: Algorithm::Shake256,
        key: &SHAKE256_TYPE,
        name: "shake_256",
        type_name: "shake_256",
        module: "_sha3",
        exported_type: None,
        digest_size: 0,
        block_size: 136,
    },
    Specification {
        algorithm: Algorithm::Blake2b,
        key: &BLAKE2B_TYPE,
        name: "blake2b",
        type_name: "blake2b",
        module: "_blake2",
        exported_type: None,
        digest_size: 64,
        block_size: 128,
    },
    Specification {
        algorithm: Algorithm::Blake2s,
        key: &BLAKE2S_TYPE,
        name: "blake2s",
        type_name: "blake2s",
        module: "_blake2",
        exported_type: None,
        digest_size: 32,
        block_size: 64,
    },
];

impl Specification {
    const fn shake(&self) -> bool {
        matches!(self.algorithm, Algorithm::Shake128 | Algorithm::Shake256)
    }

    const fn blake(&self) -> bool {
        matches!(self.algorithm, Algorithm::Blake2b | Algorithm::Blake2s)
    }

    const fn legacy(&self) -> bool {
        self.exported_type.is_some()
    }

    fn constructor_name(&self) -> &'static str {
        // CPython deliberately shares the sha3_224 argument parser across all six types.
        if self.module == "_sha3" {
            "sha3_224"
        } else {
            self.name
        }
    }
}

#[derive(Clone)]
enum Engine {
    Md5(md5::Md5),
    Sha1(sha1::Sha1),
    Sha2(sha2::Sha2),
    Sha3(sha3::Sha3),
    Blake2(blake2::Blake2),
}

impl Engine {
    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Md5(state) => state.update(data),
            Self::Sha1(state) => state.update(data),
            Self::Sha2(state) => state.update(data),
            Self::Sha3(state) => state.update(data),
            Self::Blake2(state) => state.update(data),
        }
    }

    fn finish(&self, output: &mut [u8]) {
        match self {
            Self::Md5(state) => state.finish(output),
            Self::Sha1(state) => state.finish(output),
            Self::Sha2(state) => state.finish(output),
            Self::Sha3(state) => state.finish(output),
            Self::Blake2(state) => state.finish(output),
        }
    }
}

struct Hash {
    specification: &'static Specification,
    digest_size: usize,
    /// Held by every method that uses the state (CPython's per-object `mutex`); updates
    /// longer than [`GIL_MINSIZE`] run with the GIL released.
    lock: NativeMutex,
    state: RefCell<Engine>,
}

// SAFETY: the payload owns only fixed Rust arrays and references to immutable static specs;
// there are no GC references, external buffers, or destructor callbacks.
unsafe impl NativeObject for Hash {}

fn payload(value: &Value) -> &Hash {
    native::get::<Hash>(value).expect("hash descriptor validates receiver")
}

fn registered(rt: &mut Rt, spec: &'static Specification) -> Gc<Type> {
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(spec.key)
        .expect("hash module initialized")
}

fn specification(rt: &mut Rt, class: Value) -> &'static Specification {
    let ty = Gc::<Type>::downcast(class).expect("__new__ validates class");
    // SAFETY: native module constructors receive their enclosing VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    SPECS
        .iter()
        .find(|spec| vm.registered_type(spec.key) == Some(ty))
        .expect("registered hash class")
}

fn keyword_count(names: Value) -> usize {
    Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len)
}

fn keyword_name(value: Value) -> String {
    Gc::<string::Str>::downcast(value)
        .expect("keyword string")
        .to_string()
}

fn parameters<const N: usize>(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    name: &str,
    keywords: [&str; N],
) -> PyResult<[Value; N]> {
    let count = keyword_count(names);
    let positional = args.len() - count;
    if args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most 1 positional argument ({positional} given)"),
        ));
    }
    let mut values = [Value::MISSING; N];
    if positional == 1 {
        values[0] = args[0];
    }
    if let Some(names) = Gc::<tuple::Tuple>::downcast(names) {
        for index in 0..count {
            let key = keyword_name(tuple::item(names, index));
            let Some(slot) = keywords.iter().position(|candidate| *candidate == key) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}() got an unexpected keyword argument '{key}'"),
                ));
            };
            if !values[slot].is_missing() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format!(
                        "argument for {name}() given by name ('{}') and position (1)",
                        keywords[slot]
                    ),
                ));
            }
            values[slot] = args[positional + index];
        }
    }
    Ok(values)
}

/// The initial data: `data` or the deprecated `string` keyword, which warns (3.15).
fn initial_data(rt: &mut Rt, data: Value, old_string: Value) -> PyResult<Option<Value>> {
    match (data.is_missing(), old_string.is_missing()) {
        (false, false) => Err(rt.raise(Exc::TypeError, "'data' and 'string' are mutually exclusive and support for 'string' keyword parameter is slated for removal in a future version.")),
        (false, true) => Ok(Some(data)),
        (true, false) => {
            rt.warn(
                Exc::DeprecationWarning,
                super::hashlib::STRING_DEPRECATED,
                1,
            )?;
            Ok(Some(old_string))
        }
        (true, true) => Ok(None),
    }
}

fn hash_buffer(rt: &mut Rt, data: Value) -> PyResult<()> {
    if rt.has_type_flags(data, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "Strings must be encoded before hashing"));
    }
    let ty = rt.type_of(data);
    if ty.buffer_ops().is_none() {
        let key = intern::intern_static(rt, "__buffer__")?;
        let key = Gc::<string::Str>::downcast(key).expect("interned string");
        if objects::mro::lookup(ty, key).is_none() {
            return Err(rt.raise(Exc::TypeError, "object supporting the buffer API required"));
        }
    }
    Ok(())
}

fn feed(rt: &mut Rt, value: Value, data: Value) -> PyResult<()> {
    hash_buffer(rt, data)?;
    // Acquire before locking the object: a Python exporter may re-enter update().
    let pinned = buffer::get(rt, data, BufferFlags::SIMPLE)?.detach();
    let raw = pinned.as_raw().expect("SIMPLE is contiguous");
    let hash = payload(&value);
    let guard = hash.lock.lock(rt);
    // SAFETY: the view stays pinned until it is released below.
    let input = unsafe { raw.as_slice() };
    hash_input(rt, &mut *hash.state.borrow_mut(), input, Engine::update);
    drop(guard);
    pinned.release(rt);
    Ok(())
}

fn construct(
    rt: &mut Rt,
    spec: &'static Specification,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    if spec.blake() {
        return construct_blake(rt, spec, args, names);
    }
    let [data, security, old_string] = parameters(
        rt,
        args,
        names,
        spec.constructor_name(),
        ["data", "usedforsecurity", "string"],
    )?;
    if !security.is_missing() {
        number::truthy(rt, security)?;
    }
    let data = initial_data(rt, data, old_string)?;
    let engine = match spec.algorithm {
        Algorithm::Md5 => Engine::Md5(md5::Md5::new()),
        Algorithm::Sha1 => Engine::Sha1(sha1::Sha1::new()),
        Algorithm::Sha224 => Engine::Sha2(sha2::Sha2::new(224)),
        Algorithm::Sha256 => Engine::Sha2(sha2::Sha2::new(256)),
        Algorithm::Sha384 => Engine::Sha2(sha2::Sha2::new(384)),
        Algorithm::Sha512 => Engine::Sha2(sha2::Sha2::new(512)),
        Algorithm::Sha3_224 => Engine::Sha3(sha3::Sha3::new(224)),
        Algorithm::Sha3_256 => Engine::Sha3(sha3::Sha3::new(256)),
        Algorithm::Sha3_384 => Engine::Sha3(sha3::Sha3::new(384)),
        Algorithm::Sha3_512 => Engine::Sha3(sha3::Sha3::new(512)),
        Algorithm::Shake128 => Engine::Sha3(sha3::Sha3::new_shake(128)),
        Algorithm::Shake256 => Engine::Sha3(sha3::Sha3::new_shake(256)),
        Algorithm::Blake2b | Algorithm::Blake2s => unreachable!("BLAKE constructors handled above"),
    };
    let ty = registered(rt, spec);
    let value = native::alloc(
        rt,
        ty,
        Hash {
            specification: spec,
            digest_size: spec.digest_size,
            lock: NativeMutex::new(),
            state: RefCell::new(engine),
        },
    )?;
    if let Some(data) = data {
        feed(rt, value, data)?;
    }
    Ok(value)
}

fn integer(rt: &mut Rt, value: Value, default: i32) -> PyResult<i32> {
    if value.is_missing() {
        return Ok(default);
    }
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

fn unsigned(rt: &mut Rt, value: Value, overflow: &'static str) -> PyResult<u64> {
    if value.is_missing() {
        return Ok(0);
    }
    let value = number::index(rt, value)?;
    if int::is_negative(value) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    if let Some(value) = int::to_i64(value) {
        return Ok(value as u64);
    }
    int::with_big(value, |integer| {
        let mut digits = integer.iter_u64_digits();
        let first = digits.next().unwrap_or(0);
        if digits.next().is_none() {
            Some(first)
        } else {
            None
        }
    })
    .ok_or_else(|| rt.raise(Exc::OverflowError, overflow))
}

fn parameter_bytes<const N: usize>(rt: &mut Rt, value: Value) -> PyResult<([u8; N], usize)> {
    let mut output = [0; N];
    if value.is_missing() {
        return Ok((output, 0));
    }
    let view = buffer::get(rt, value, BufferFlags::SIMPLE)?;
    let data = view.as_slice().expect("SIMPLE contiguous buffer");
    let size = data.len();
    if size <= N {
        output[..size].copy_from_slice(data);
    }
    Ok((output, size))
}

fn construct_blake(
    rt: &mut Rt,
    spec: &'static Specification,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [
        data,
        digest_size,
        key,
        salt,
        person,
        fanout,
        depth,
        leaf_size,
        node_offset,
        node_depth,
        inner_size,
        last_node,
        security,
        old_string,
    ] = parameters(
        rt,
        args,
        names,
        spec.name,
        [
            "data",
            "digest_size",
            "key",
            "salt",
            "person",
            "fanout",
            "depth",
            "leaf_size",
            "node_offset",
            "node_depth",
            "inner_size",
            "last_node",
            "usedforsecurity",
            "string",
        ],
    )?;
    // Argument Clinic performs converters in declaration order before range validation.
    let digest_size = integer(rt, digest_size, spec.digest_size as i32)?;
    let (key, key_len) = parameter_bytes::<64>(rt, key)?;
    let (salt, salt_len) = parameter_bytes::<16>(rt, salt)?;
    let (person, person_len) = parameter_bytes::<16>(rt, person)?;
    let fanout = integer(rt, fanout, 1)?;
    let depth = integer(rt, depth, 1)?;
    let leaf_size = unsigned(rt, leaf_size, "Python int too large for C unsigned long")?;
    let node_offset = unsigned(
        rt,
        node_offset,
        "Python int too large for C unsigned long long",
    )?;
    let node_depth = integer(rt, node_depth, 0)?;
    let inner_size = integer(rt, inner_size, 0)?;
    let last_node = !last_node.is_missing() && number::truthy(rt, last_node)?;
    if !security.is_missing() {
        number::truthy(rt, security)?;
    }
    let data = initial_data(rt, data, old_string)?;
    let maximum = spec.digest_size;
    let parameter_size = if spec.algorithm == Algorithm::Blake2b {
        16
    } else {
        8
    };
    if digest_size <= 0 || digest_size as usize > maximum {
        return Err(rt.raise(
            Exc::ValueError,
            format!(
                "digest_size for {} must be between 1 and {maximum} bytes, got {digest_size}",
                spec.name
            ),
        ));
    }
    if key_len > maximum {
        return Err(rt.raise(
            Exc::ValueError,
            format!("maximum key length is {maximum} bytes, got {key_len}"),
        ));
    }
    for (name, size) in [("salt", salt_len), ("person", person_len)] {
        if size > parameter_size {
            return Err(rt.raise(
                Exc::ValueError,
                format!("maximum {name} length is {parameter_size} bytes, got {size}"),
            ));
        }
    }
    for (name, value, minimum) in [
        ("fanout", fanout, 0),
        ("depth", depth, 1),
        ("node_depth", node_depth, 0),
    ] {
        if !(minimum..=255).contains(&value) {
            return Err(rt.raise(
                Exc::ValueError,
                format!("'{name}' must be between {minimum} and 255"),
            ));
        }
    }
    if inner_size < 0 || inner_size as usize > maximum {
        return Err(rt.raise(
            Exc::ValueError,
            format!("'inner_size' must be between 0 and {maximum}"),
        ));
    }
    if leaf_size > u64::from(u32::MAX) {
        return Err(rt.raise(Exc::OverflowError, "'leaf_size' is too large"));
    }
    if spec.algorithm == Algorithm::Blake2s && node_offset > 0xffff_ffff_ffff {
        return Err(rt.raise(Exc::OverflowError, "'node_offset' is too large"));
    }
    let params = blake2::Parameters {
        digest_size: digest_size as usize,
        salt,
        person,
        fanout: fanout as u8,
        depth: depth as u8,
        leaf_size: leaf_size as u32,
        node_offset,
        node_depth: node_depth as u8,
        inner_size: inner_size as u8,
        last_node,
    };
    let bits = if spec.algorithm == Algorithm::Blake2b {
        512
    } else {
        256
    };
    let engine = Engine::Blake2(blake2::Blake2::new(bits, &params, &key[..key_len]));
    let ty = registered(rt, spec);
    let value = native::alloc(
        rt,
        ty,
        Hash {
            specification: spec,
            digest_size: digest_size as usize,
            lock: NativeMutex::new(),
            state: RefCell::new(engine),
        },
    )?;
    if let Some(data) = data {
        feed(rt, value, data)?;
    }
    Ok(value)
}

fn hash_new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let spec = specification(rt, class);
    construct(rt, spec, args, names)
}

fn no_new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("__new__ class");
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot create '{}' instances", ty.display_name()),
    ))
}

fn update(rt: &mut Rt, this: Value, data: Value) -> PyResult<Value> {
    feed(rt, this, data)?;
    Ok(Value::NONE)
}

fn digest(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let hash = payload(&this);
    let _guard = hash.lock.lock(rt);
    bytes::from_fn(rt, hash.digest_size, |output| {
        hash.state.borrow().finish(output);
    })
}

fn hex_output(rt: &mut Rt, this: Value, size: usize) -> PyResult<Value> {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let hash = payload(&this);
    let _guard = hash.lock.lock(rt);
    string::from_ascii_fn(rt, size * 2, |output| {
        hash.state.borrow().finish(&mut output[..size]);
        // Expanding backward keeps the unread binary prefix intact, including SHAKE.
        for index in (0..size).rev() {
            let byte = output[index];
            output[index * 2] = DIGITS[(byte >> 4) as usize];
            output[index * 2 + 1] = DIGITS[(byte & 15) as usize];
        }
    })
}

fn hexdigest(rt: &mut Rt, this: Value) -> PyResult<Value> {
    hex_output(rt, this, payload(&this).digest_size)
}

fn xof_length(rt: &mut Rt, args: &[Value], names: Value, name: &str) -> PyResult<usize> {
    if args.len() > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most 1 argument ({} given)", args.len()),
        ));
    }
    let count = keyword_count(names);
    let value = if count == 0 {
        args.first().copied()
    } else {
        let names = Gc::<tuple::Tuple>::downcast(names).expect("keyword tuple");
        (keyword_name(tuple::item(names, 0)) == "length").then(|| args[0])
    };
    let value = value.ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!("{name}() missing required argument 'length' (pos 1)"),
        )
    })?;
    let value = number::index(rt, value)?;
    let Some(length) = int::to_i64(value) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    };
    if length < 0 {
        return Err(rt.raise(Exc::ValueError, "length cannot be negative"));
    }
    if length >= 1 << 29 {
        return Err(rt.raise(Exc::OverflowError, "digest length is too large"));
    }
    Ok(length as usize)
}

fn shake_digest(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let size = xof_length(rt, args, names, "digest")?;
    let hash = payload(&this);
    let _guard = hash.lock.lock(rt);
    bytes::from_fn(rt, size, |output| {
        hash.state.borrow().finish(output);
    })
}

fn shake_hexdigest(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let size = xof_length(rt, args, names, "hexdigest")?;
    hex_output(rt, this, size)
}

fn copy(rt: &mut Rt, this: Value, args: &[Value], _: Value) -> PyResult<Value> {
    let hash = payload(&this);
    if !args.is_empty() {
        return Err(rt.raise(Exc::TypeError, "copy() takes no arguments"));
    }
    copy_state(rt, this, hash)
}

fn copy_modern(rt: &mut Rt, this: Value) -> PyResult<Value> {
    copy_state(rt, this, payload(&this))
}

fn copy_state(rt: &mut Rt, this: Value, hash: &Hash) -> PyResult<Value> {
    let state = {
        let _guard = hash.lock.lock(rt);
        hash.state.borrow().clone()
    };
    let ty = rt.type_of(this);
    native::alloc(
        rt,
        ty,
        Hash {
            specification: hash.specification,
            digest_size: hash.digest_size,
            lock: NativeMutex::new(),
            state: RefCell::new(state),
        },
    )
}

fn name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    intern::intern_static(rt, payload(&this).specification.name)
}

fn digest_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i128(rt, payload(&this).digest_size as i128)
}

fn block_size(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i128(rt, payload(&this).specification.block_size as i128)
}

fn rate_bits(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i128(rt, (payload(&this).specification.block_size * 8) as i128)
}

fn capacity_bits(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i128(
        rt,
        (1600 - payload(&this).specification.block_size * 8) as i128,
    )
}

fn suffix(rt: &mut Rt, this: Value) -> PyResult<Value> {
    bytes::from_bytes(
        rt,
        &[if payload(&this).specification.shake() {
            0x1f
        } else {
            0x06
        }],
    )
}

fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "cannot pickle '{}' object",
            payload(&this).specification.type_name
        ),
    ))
}

fn reduce_ex(rt: &mut Rt, this: Value, _: Value) -> PyResult<Value> {
    let spec = payload(&this).specification;
    Err(rt.raise(
        Exc::TypeError,
        format!("cannot pickle '{}.{}' object", spec.module, spec.type_name),
    ))
}

macro_rules! constructor {
    ($function:ident, $index:literal) => {
        fn $function(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
            construct(rt, &SPECS[$index], args, names)
        }
    };
}

constructor!(md5_constructor, 0);
constructor!(sha1_constructor, 1);
constructor!(sha224_constructor, 2);
constructor!(sha256_constructor, 3);
constructor!(sha384_constructor, 4);
constructor!(sha512_constructor, 5);

static LEGACY_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("md5", NativeFn::Keywords(md5_constructor)),
    MethodDef::method("sha1", NativeFn::Keywords(sha1_constructor)),
    MethodDef::method("sha224", NativeFn::Keywords(sha224_constructor)),
    MethodDef::method("sha256", NativeFn::Keywords(sha256_constructor)),
    MethodDef::method("sha384", NativeFn::Keywords(sha384_constructor)),
    MethodDef::method("sha512", NativeFn::Keywords(sha512_constructor)),
];

static COMMON_METHODS: &[MethodDef] = &[
    MethodDef::method("update", NativeFn::OneArg(update)),
    MethodDef::getter("name", name),
    MethodDef::getter("digest_size", digest_size),
    MethodDef::getter("block_size", block_size),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
    MethodDef::method("__reduce_ex__", NativeFn::OneArg(reduce_ex)),
];

static LEGACY_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(no_new)),
    MethodDef::method("copy", NativeFn::Keywords(copy)),
    MethodDef::method("digest", NativeFn::NoArgs(digest)),
    MethodDef::method("hexdigest", NativeFn::NoArgs(hexdigest)),
];

static MODERN_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(hash_new)),
    MethodDef::method("copy", NativeFn::NoArgs(copy_modern)),
    MethodDef::method("digest", NativeFn::NoArgs(digest)),
    MethodDef::method("hexdigest", NativeFn::NoArgs(hexdigest)),
];

static SHA3_PROPERTIES: &[MethodDef] = &[
    MethodDef::getter("_rate_bits", rate_bits),
    MethodDef::getter("_capacity_bits", capacity_bits),
    MethodDef::getter("_suffix", suffix),
];

static SHAKE_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(hash_new)),
    MethodDef::method("copy", NativeFn::NoArgs(copy_modern)),
    MethodDef::method("digest", NativeFn::Keywords(shake_digest)),
    MethodDef::method("hexdigest", NativeFn::Keywords(shake_hexdigest)),
];

/// Builds one native hash module with only the algorithms belonging to that module.
pub(crate) fn init(vm: &mut VmThread, module_name: &'static str) -> PyResult<Value> {
    let module = crate::module::new(vm, module_name)?;
    crate::module::add(
        vm,
        module,
        "_GIL_MINSIZE",
        Value::int(2048).expect("constant"),
    )?;
    for spec in SPECS.iter().filter(|spec| spec.module == module_name) {
        let methods = if spec.legacy() {
            LEGACY_METHODS
        } else if spec.shake() {
            SHAKE_METHODS
        } else {
            MODERN_METHODS
        };
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: spec.type_name,
                module: spec.module,
                doc: None,
                layout: native::layout(0),
                flags: TypeFlags::NONE,
                methods,
            },
            &[],
        )?;
        vm.register_type(spec.key, ty);
        let namespace = Gc::<objects::dict::Dict>::downcast(ty.dict.get()).expect("type dict");
        for def in COMMON_METHODS.iter().chain(if spec.module == "_sha3" {
            SHA3_PROPERTIES
        } else {
            &[]
        }) {
            let descriptor = objects::descr::from_method_def(&mut vm.rt, ty, def)?;
            let key = intern::intern_static(&mut vm.rt, def.name)?;
            objects::dict::setitem(&mut vm.rt, namespace, key, descriptor)?;
        }
        objects::slots::type_modified(&mut vm.rt, ty, objects::slots::Change::Attribute)?;
        let value = ty.value(&vm.rt);
        if let Some(exported_type) = spec.exported_type {
            crate::module::add(vm, module, exported_type, value)?;
            crate::module::native(
                &mut vm.rt,
                module,
                &LEGACY_FUNCTIONS[spec.algorithm as usize],
            )?;
        } else {
            crate::module::add(vm, module, spec.name, value)?;
        }
        if spec.blake() {
            let prefix = if spec.algorithm == Algorithm::Blake2b {
                "BLAKE2B"
            } else {
                "BLAKE2S"
            };
            for (suffix, value) in [
                ("MAX_DIGEST_SIZE", spec.digest_size),
                ("MAX_KEY_SIZE", spec.digest_size),
                ("SALT_SIZE", spec.digest_size / 4),
                ("PERSON_SIZE", spec.digest_size / 4),
            ] {
                let key = string::from_str(&mut vm.rt, suffix)?;
                let value = int::from_i128(&mut vm.rt, value as i128)?;
                objects::dict::setitem(&mut vm.rt, namespace, key, value)?;
                let key = string::from_str(&mut vm.rt, &format!("{prefix}_{suffix}"))?;
                let namespace = vm::module::namespace(
                    Gc::<vm::module::Module>::downcast(module).expect("module"),
                );
                objects::dict::setitem(&mut vm.rt, namespace, key, value)?;
            }
        }
    }
    if module_name == "_sha3" {
        let implementation = string::from_str(&mut vm.rt, "Rust")?;
        crate::module::add(vm, module, "implementation", implementation)?;
    }
    if module_name == "_blake2" {
        let doc = string::from_str(
            &mut vm.rt,
            "_blake2 provides BLAKE2b and BLAKE2s for hashlib\n",
        )?;
        crate::module::add(vm, module, "__doc__", doc)?;
    }
    Ok(module)
}
