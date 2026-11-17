//! Native `_hmac`: CPython 3.14's built-in HMAC module (HACL* in CPython), over the shared
//! digest engines.

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, bytes, repr, string};
use vm::{TypeKey, VmThread};

use super::hashlib::{Algorithm, Hmac, data_bytes, make_hmac};

/// Registry identity of `_hmac.HMAC`.
pub static HMAC_TYPE: TypeKey = TypeKey::new("_hmac.HMAC");
/// Registry identity of `_hmac.UnknownHashError`.
pub static UNKNOWN_TYPE: TypeKey = TypeKey::new("_hmac.UnknownHashError");

/// Creates `_hmac`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&UNKNOWN_TYPE).is_none() {
        let class = super::hashlib::error_class(vm, "_hmac", "UnknownHashError")?;
        vm.register_type(&UNKNOWN_TYPE, class);
    }
    let ty = super::hashlib::hmac_type(vm, &HMAC_TYPE, "_hmac")?;
    let module = crate::module::new(vm, "_hmac")?;
    crate::module::add(vm, module, "HMAC", ty.value(&vm.rt))?;
    let error = vm
        .registered_type(&UNKNOWN_TYPE)
        .expect("error")
        .value(&vm.rt);
    crate::module::add(vm, module, "UnknownHashError", error)?;
    crate::module::add(vm, module, "_GIL_MINSIZE", Value::int(2048).expect("small"))?;
    for function in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, function)?;
    }
    Ok(module)
}

fn unknown(rt: &mut Rt, digestmod: Value) -> Raised {
    let rendered = match repr::to_str(rt, digestmod) {
        Ok(rendered) => rendered,
        Err(error) => return error,
    };
    let rendered = Gc::<string::Str>::downcast(rendered).expect("str() returns a str");
    // SAFETY: `_hmac` entry points run only inside a VmThread, whose Rt is its first field.
    let class = unsafe { VmThread::from_rt(rt) }
        .registered_type(&UNKNOWN_TYPE)
        .expect("_hmac initialized");
    rt.raise_class(class, format!("unsupported hash algorithm {}", *rendered))
}

/// The algorithms `_hmac` supports, by (case-insensitive) name.
fn algorithm(rt: &mut Rt, digestmod: Value) -> PyResult<Algorithm> {
    let found = Gc::<string::Str>::downcast(digestmod).and_then(|name| {
        match name.to_string().to_ascii_lowercase().as_str() {
            "md5" => Some(Algorithm::Md5),
            "sha1" => Some(Algorithm::Sha1),
            "sha224" => Some(Algorithm::Sha224),
            "sha256" => Some(Algorithm::Sha256),
            "sha384" => Some(Algorithm::Sha384),
            "sha512" => Some(Algorithm::Sha512),
            "sha3_224" => Some(Algorithm::Sha3_224),
            "sha3_256" => Some(Algorithm::Sha3_256),
            "sha3_384" => Some(Algorithm::Sha3_384),
            "sha3_512" => Some(Algorithm::Sha3_512),
            "blake2b" | "blake2b_32" => Some(Algorithm::Blake2b),
            "blake2s" | "blake2s_32" => Some(Algorithm::Blake2s),
            _ => None,
        }
    });
    found.ok_or_else(|| unknown(rt, digestmod))
}

fn compute(rt: &mut Rt, algorithm: Algorithm, key: Value, msg: Value) -> PyResult<Value> {
    let key = data_bytes(rt, key)?;
    let msg = data_bytes(rt, msg)?;
    let mut hmac = Hmac::new(algorithm, &key);
    hmac.update(&msg);
    bytes::from_bytes(rt, &hmac.finish())
}

fn new(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [key, msg, digestmod] =
        super::socket::bind(rt, "new", args, names, ["key", "msg", "digestmod"], 1)?;
    if digestmod.is_missing() {
        return Err(rt.raise(
            Exc::TypeError,
            "new() missing 1 required argument 'digestmod'",
        ));
    }
    let algorithm = algorithm(rt, digestmod)?;
    let key = data_bytes(rt, key)?;
    let mut hmac = Hmac::new(algorithm, &key);
    if !msg.is_missing() && !msg.is_none() {
        hmac.update(&data_bytes(rt, msg)?);
    }
    make_hmac(rt, &HMAC_TYPE, hmac)
}

fn compute_digest(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [key, msg, digest] = super::socket::bind(
        rt,
        "compute_digest",
        args,
        names,
        ["key", "msg", "digest"],
        3,
    )?;
    let algorithm = algorithm(rt, digest)?;
    compute(rt, algorithm, key, msg)
}

macro_rules! computer {
    ($function:ident, $algorithm:expr) => {
        fn $function(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
            compute(rt, $algorithm, args[0], args[1])
        }
    };
}

computer!(compute_md5, Algorithm::Md5);
computer!(compute_sha1, Algorithm::Sha1);
computer!(compute_sha224, Algorithm::Sha224);
computer!(compute_sha256, Algorithm::Sha256);
computer!(compute_sha384, Algorithm::Sha384);
computer!(compute_sha512, Algorithm::Sha512);
computer!(compute_sha3_224, Algorithm::Sha3_224);
computer!(compute_sha3_256, Algorithm::Sha3_256);
computer!(compute_sha3_384, Algorithm::Sha3_384);
computer!(compute_sha3_512, Algorithm::Sha3_512);
computer!(compute_blake2b_32, Algorithm::Blake2b);
computer!(compute_blake2s_32, Algorithm::Blake2s);

const fn two(f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> NativeFn {
    NativeFn::Positional { min: 2, max: 2, f }
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("new", NativeFn::Keywords(new)).with_doc(
        "new($module, /, key, msg=None, digestmod=None)\n--\n\nReturn a new HMAC object.",
    ),
    MethodDef::method("compute_digest", NativeFn::Keywords(compute_digest)),
    MethodDef::method("compute_md5", two(compute_md5)),
    MethodDef::method("compute_sha1", two(compute_sha1)),
    MethodDef::method("compute_sha224", two(compute_sha224)),
    MethodDef::method("compute_sha256", two(compute_sha256)),
    MethodDef::method("compute_sha384", two(compute_sha384)),
    MethodDef::method("compute_sha512", two(compute_sha512)),
    MethodDef::method("compute_sha3_224", two(compute_sha3_224)),
    MethodDef::method("compute_sha3_256", two(compute_sha3_256)),
    MethodDef::method("compute_sha3_384", two(compute_sha3_384)),
    MethodDef::method("compute_sha3_512", two(compute_sha3_512)),
    MethodDef::method("compute_blake2b_32", two(compute_blake2b_32)),
    MethodDef::method("compute_blake2s_32", two(compute_blake2s_32)),
];
