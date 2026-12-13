//! `base64`, ported (docs/roadmap/stdlib-in-rust.md, P3 item 3.25; ADR 0217).
//!
//! Every function but the file helpers is a native following the 3.15.2 source line by line:
//! arguments bind as the Python function's (`vm::binding::bind`, the upstream signature in
//! `__text_signature__`), and each read of a module global (`binascii`, `bytes_types`,
//! `_NOT_SPECIFIED`, `MAXLINESIZE`, `_urlsafe_decode_translation`, the module's own
//! `_bytes_from_decode_data`, `b64encode`, `b64decode`, `_input_type_check`) and of a
//! `binascii` attribute happens at call time, so patching either takes effect. A call of one
//! of the module's own functions found unpatched runs its Rust body directly. The warnings of
//! `b64decode` and `urlsafe_b64decode` name the caller's line, as the source's `stacklevel=2`
//! does. `encode`, `decode` and `main` (file and command-line helpers) stay Python in
//! `base64_/members.py`.
//!
//! None of the natives is JIT-visible: each calls `binascii` (or a patched global) through
//! the call protocol, which may run Python.

use objects::descr;
use objects::string::{self, Str};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, bytes, compare, container, number, repr, tuple,
    typeops,
};
use vm::binding::{Name, Signature, Value, bind, protocol};
use vm::import::{LibraryPort, PortModule};
use vm::{StateKey, VmThread};

use super::port::{bind as bind_global, global, import, members, reserve, str_list};

/// The `base64` port.
pub static PORT: LibraryPort = LibraryPort {
    name: "base64",
    doc: Some("Base16, Base32, Base64 (RFC 4648), Base85 and Ascii85 data encodings"),
    imports: &[],
    natives: &[],
    exec,
};

/// The module's names in the order the source binds them.
const ORDER: [&str; 35] = [
    "binascii",
    "__all__",
    "_NOT_SPECIFIED",
    "bytes_types",
    "_bytes_from_decode_data",
    "b64encode",
    "b64decode",
    "standard_b64encode",
    "standard_b64decode",
    "_urlsafe_decode_translation",
    "urlsafe_b64encode",
    "urlsafe_b64decode",
    "_B32_ENCODE_DOCSTRING",
    "_B32_DECODE_DOCSTRING",
    "_B32_DECODE_MAP01_DOCSTRING",
    "b32encode",
    "b32decode",
    "b32hexencode",
    "b32hexdecode",
    "b16encode",
    "b16decode",
    "a85encode",
    "a85decode",
    "b85encode",
    "b85decode",
    "z85encode",
    "z85decode",
    "MAXLINESIZE",
    "MAXBINSIZE",
    "encode",
    "decode",
    "_input_type_check",
    "encodebytes",
    "decodebytes",
    "main",
];

/// `__all__`.
const ALL: [&str; 22] = [
    "encode",
    "decode",
    "encodebytes",
    "decodebytes",
    "b64encode",
    "b64decode",
    "b32encode",
    "b32decode",
    "b32hexencode",
    "b32hexdecode",
    "b16encode",
    "b16decode",
    "b85encode",
    "b85decode",
    "a85encode",
    "a85decode",
    "z85encode",
    "z85decode",
    "standard_b64encode",
    "standard_b64decode",
    "urlsafe_b64encode",
    "urlsafe_b64decode",
];

/// `MAXLINESIZE` (excluding the CRLF).
const MAXLINESIZE: i64 = 76;

/// Declares the `Name`s the natives look up.
macro_rules! names {
    ($($id:ident = $text:literal;)*) => {
        $(
            #[doc = concat!("`", $text, "`.")]
            static $id: Name = Name::new($text);
        )*
    };
}

names! {
    BINASCII = "binascii";
    NOT_SPECIFIED = "_NOT_SPECIFIED";
    BYTES_TYPES = "bytes_types";
    BYTES_FROM_DECODE_DATA = "_bytes_from_decode_data";
    B64ENCODE = "b64encode";
    B64DECODE = "b64decode";
    URLSAFE_DECODE_TRANSLATION = "_urlsafe_decode_translation";
    INPUT_TYPE_CHECK = "_input_type_check";
    MAXLINESIZE_NAME = "MAXLINESIZE";
    B2A_BASE64 = "b2a_base64";
    A2B_BASE64 = "a2b_base64";
    BASE64_ALPHABET = "BASE64_ALPHABET";
    URLSAFE_BASE64_ALPHABET = "URLSAFE_BASE64_ALPHABET";
    B2A_BASE32 = "b2a_base32";
    A2B_BASE32 = "a2b_base32";
    BASE32HEX_ALPHABET = "BASE32HEX_ALPHABET";
    HEXLIFY = "hexlify";
    UNHEXLIFY = "unhexlify";
    ERROR = "Error";
    B2A_ASCII85 = "b2a_ascii85";
    A2B_ASCII85 = "a2b_ascii85";
    B2A_BASE85 = "b2a_base85";
    A2B_BASE85 = "a2b_base85";
    Z85_ALPHABET = "Z85_ALPHABET";
    ENCODE = "encode";
    TRANSLATE = "translate";
    UPPER = "upper";
    TOBYTES = "tobytes";
    MAKETRANS = "maketrans";
    FORMAT = "format";
    NDIM = "ndim";
    CLASS = "__class__";
    DUNDER_NAME = "__name__";
}

/// A keyword-name tuple, made once per interpreter.
struct Keywords {
    state: StateKey,
    names: &'static [&'static str],
}

impl Keywords {
    const fn new(key: &'static str, names: &'static [&'static str]) -> Self {
        Self { state: StateKey::new(key), names }
    }

    /// The tuple of the names.
    fn get(&'static self, rt: &mut Rt) -> PyResult<Value> {
        let vm = vm_of(rt);
        let held = vm.state(&self.state);
        if !held.is_unbound() {
            return Ok(held);
        }
        let mut names = Vec::with_capacity(self.names.len());
        for &name in self.names {
            names.push(objects::intern::intern_static(rt, name)?);
        }
        let made = tuple::from_slice(rt, &names)?;
        vm_of(rt).set_state(&self.state, made);
        Ok(made)
    }
}

static KW_B64ENCODE: Keywords = Keywords::new("base64.kw.b64encode", &["padded", "wrapcol", "newline"]);
static KW_B64ENCODE_ALPHABET: Keywords =
    Keywords::new("base64.kw.b64encode_alphabet", &["padded", "wrapcol", "newline", "alphabet"]);
static KW_B64DECODE: Keywords =
    Keywords::new("base64.kw.b64decode", &["strict_mode", "padded", "ignorechars", "canonical"]);
static KW_B64DECODE_ALPHABET: Keywords = Keywords::new(
    "base64.kw.b64decode_alphabet",
    &["strict_mode", "alphabet", "padded", "ignorechars", "canonical"],
);
static KW_URLSAFE_ENCODE: Keywords =
    Keywords::new("base64.kw.urlsafe_encode", &["padded", "newline", "alphabet"]);
static KW_URLSAFE_DECODE: Keywords = Keywords::new("base64.kw.urlsafe_decode", &["strict_mode", "padded"]);
static KW_B32ENCODE: Keywords = Keywords::new("base64.kw.b32encode", &["padded", "wrapcol"]);
static KW_B32HEXENCODE: Keywords = Keywords::new("base64.kw.b32hexencode", &["padded", "wrapcol", "alphabet"]);
static KW_B32DECODE: Keywords = Keywords::new("base64.kw.b32decode", &["padded", "ignorechars", "canonical"]);
static KW_B32HEXDECODE: Keywords =
    Keywords::new("base64.kw.b32hexdecode", &["alphabet", "padded", "ignorechars", "canonical"]);
static KW_HEXLIFY_SEP: Keywords = Keywords::new("base64.kw.hexlify", &["bytes_per_sep", "sep"]);
static KW_IGNORECHARS: Keywords = Keywords::new("base64.kw.ignorechars", &["ignorechars"]);
static KW_DELETE: Keywords = Keywords::new("base64.kw.delete", &["delete"]);
static KW_A85ENCODE: Keywords = Keywords::new("base64.kw.a85encode", &["foldspaces", "adobe", "wrapcol", "pad"]);
static KW_A85DECODE: Keywords =
    Keywords::new("base64.kw.a85decode", &["foldspaces", "adobe", "ignorechars", "canonical"]);
static KW_B85ENCODE: Keywords = Keywords::new("base64.kw.b85encode", &["wrapcol", "pad"]);
static KW_B85DECODE: Keywords = Keywords::new("base64.kw.b85decode", &["ignorechars", "canonical"]);
static KW_Z85ENCODE: Keywords = Keywords::new("base64.kw.z85encode", &["wrapcol", "pad", "alphabet"]);
static KW_Z85DECODE: Keywords = Keywords::new("base64.kw.z85decode", &["alphabet", "ignorechars", "canonical"]);
static KW_WRAPCOL: Keywords = Keywords::new("base64.kw.wrapcol", &["wrapcol"]);

/// The executing `VmThread`.
fn vm_of(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: natives run in the VmThread whose runtime they receive.
    unsafe { VmThread::from_rt(rt) }
}

/// Builds `base64` in `target`.
fn exec(vm: &mut VmThread, target: &PortModule<'_>) -> PyResult<()> {
    let namespace = target.namespace;
    reserve(vm, namespace, &ORDER)?;
    let binascii = import(vm, "binascii")?;
    bind_global(vm, namespace, "binascii", binascii)?;
    let all = str_list(vm, &ALL)?;
    bind_global(vm, namespace, "__all__", all.value(&vm.rt))?;
    // _NOT_SPECIFIED = ['NOT SPECIFIED']
    let not_specified = str_list(vm, &["NOT SPECIFIED"])?;
    bind_global(vm, namespace, "_NOT_SPECIFIED", not_specified.value(&vm.rt))?;
    // bytes_types = (bytes, bytearray)
    let types = [vm.rt.ty(BuiltinType::Bytes).value(&vm.rt), vm.rt.ty(BuiltinType::ByteArray).value(&vm.rt)];
    let types = tuple::from_slice(&mut vm.rt, &types)?;
    bind_global(vm, namespace, "bytes_types", types)?;
    let module = target.module;
    for def in FUNCTIONS_BEFORE_TRANSLATION {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    // _urlsafe_decode_translation = bytes.maketrans(b'-_', b'+/')
    let translation = maketrans(&mut vm.rt, b"-_", b"+/")?;
    bind_global(vm, namespace, "_urlsafe_decode_translation", translation)?;
    for def in [&URLSAFE_B64ENCODE_DEF, &URLSAFE_B64DECODE_DEF] {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    for (name, text) in [
        ("_B32_ENCODE_DOCSTRING", B32_ENCODE_DOCSTRING),
        ("_B32_DECODE_DOCSTRING", B32_DECODE_DOCSTRING),
        ("_B32_DECODE_MAP01_DOCSTRING", B32_DECODE_MAP01_DOCSTRING),
    ] {
        let value = string::from_str(&mut vm.rt, text)?;
        bind_global(vm, namespace, name, value)?;
    }
    for def in FUNCTIONS_BEFORE_LEGACY {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    bind_global(vm, namespace, "MAXLINESIZE", int(MAXLINESIZE))?;
    bind_global(vm, namespace, "MAXBINSIZE", int((MAXLINESIZE / 4) * 3))?;
    members::instantiate(vm, target, &members::BASE64_)?;
    for def in [&INPUT_TYPE_CHECK_DEF, &ENCODEBYTES_DEF, &DECODEBYTES_DEF] {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    Ok(())
}

/// A small int.
fn int(value: i64) -> Value {
    Value::int(value).expect("a small int")
}

// ── argument signatures ─────────────────────────────────────────────────────────────────

/// A module function's signature: no receiver, no collectors.
const fn signature(
    qualname: &'static str,
    params: &'static [&'static str],
    positional: u16,
    defaults: u64,
) -> Signature {
    Signature {
        qualname,
        receiver: false,
        params,
        positional_only: 0,
        positional,
        defaults,
        var_positional: false,
        var_keyword: false,
    }
}

static SIG_ONE_S: Signature = signature("_bytes_from_decode_data", &["s"], 1, 0);
static SIG_B64ENCODE: Signature = signature("b64encode", &["s", "altchars", "padded", "wrapcol"], 2, 0b1110);
static SIG_B64DECODE: Signature = signature(
    "b64decode",
    &["s", "altchars", "validate", "padded", "ignorechars", "canonical"],
    3,
    0b11_1110,
);
static SIG_STANDARD_B64ENCODE: Signature = signature("standard_b64encode", &["s"], 1, 0);
static SIG_STANDARD_B64DECODE: Signature = signature("standard_b64decode", &["s"], 1, 0);
static SIG_URLSAFE_B64ENCODE: Signature = signature("urlsafe_b64encode", &["s", "padded"], 1, 0b10);
static SIG_URLSAFE_B64DECODE: Signature = signature("urlsafe_b64decode", &["s", "padded"], 1, 0b10);
static SIG_B32ENCODE: Signature = signature("b32encode", &["s", "padded", "wrapcol"], 1, 0b110);
static SIG_B32DECODE: Signature = signature(
    "b32decode",
    &["s", "casefold", "map01", "padded", "ignorechars", "canonical"],
    3,
    0b11_1110,
);
static SIG_B32HEXENCODE: Signature = signature("b32hexencode", &["s", "padded", "wrapcol"], 1, 0b110);
static SIG_B32HEXDECODE: Signature =
    signature("b32hexdecode", &["s", "casefold", "padded", "ignorechars", "canonical"], 2, 0b1_1110);
static SIG_B16ENCODE: Signature = signature("b16encode", &["s", "wrapcol"], 1, 0b10);
static SIG_B16DECODE: Signature = signature("b16decode", &["s", "casefold", "ignorechars"], 2, 0b110);
static SIG_A85ENCODE: Signature =
    signature("a85encode", &["b", "foldspaces", "wrapcol", "pad", "adobe"], 1, 0b1_1110);
static SIG_A85DECODE: Signature =
    signature("a85decode", &["b", "foldspaces", "adobe", "ignorechars", "canonical"], 1, 0b1_1110);
static SIG_B85ENCODE: Signature = signature("b85encode", &["b", "pad", "wrapcol"], 2, 0b110);
static SIG_B85DECODE: Signature = signature("b85decode", &["b", "ignorechars", "canonical"], 1, 0b110);
static SIG_Z85ENCODE: Signature = signature("z85encode", &["s", "pad", "wrapcol"], 2, 0b110);
static SIG_Z85DECODE: Signature = signature("z85decode", &["s", "ignorechars", "canonical"], 1, 0b110);
static SIG_INPUT_TYPE_CHECK: Signature = signature("_input_type_check", &["s"], 1, 0);
static SIG_ENCODEBYTES: Signature = signature("encodebytes", &["s"], 1, 0);
static SIG_DECODEBYTES: Signature = signature("decodebytes", &["s"], 1, 0);

/// A parameter's value, or `default` when it was not passed.
fn or(value: Value, default: Value) -> Value {
    if value.is_missing() { default } else { value }
}

/// The definition of a module function.
const fn function(name: &'static str, f: fn(&mut Rt, Value, &[Value], Value) -> PyResult<Value>, doc: &'static str) -> MethodDef {
    MethodDef::method(name, NativeFn::Keywords(f)).with_doc(doc)
}

static BYTES_FROM_DECODE_DATA_DEF: MethodDef =
    function("_bytes_from_decode_data", bytes_from_decode_data_fn, DOC_BYTES_FROM_DECODE_DATA);
static B64ENCODE_DEF: MethodDef = function("b64encode", b64encode, DOC_B64ENCODE);
static B64DECODE_DEF: MethodDef = function("b64decode", b64decode, DOC_B64DECODE);
static STANDARD_B64ENCODE_DEF: MethodDef =
    function("standard_b64encode", standard_b64encode, DOC_STANDARD_B64ENCODE);
static STANDARD_B64DECODE_DEF: MethodDef =
    function("standard_b64decode", standard_b64decode, DOC_STANDARD_B64DECODE);
static URLSAFE_B64ENCODE_DEF: MethodDef = function("urlsafe_b64encode", urlsafe_b64encode, DOC_URLSAFE_B64ENCODE);
static URLSAFE_B64DECODE_DEF: MethodDef = function("urlsafe_b64decode", urlsafe_b64decode, DOC_URLSAFE_B64DECODE);
static B32ENCODE_DEF: MethodDef = function("b32encode", b32encode, DOC_B32ENCODE);
static B32DECODE_DEF: MethodDef = function("b32decode", b32decode, DOC_B32DECODE);
static B32HEXENCODE_DEF: MethodDef = function("b32hexencode", b32hexencode, DOC_B32HEXENCODE);
static B32HEXDECODE_DEF: MethodDef = function("b32hexdecode", b32hexdecode, DOC_B32HEXDECODE);
static B16ENCODE_DEF: MethodDef = function("b16encode", b16encode, DOC_B16ENCODE);
static B16DECODE_DEF: MethodDef = function("b16decode", b16decode, DOC_B16DECODE);
static A85ENCODE_DEF: MethodDef = function("a85encode", a85encode, DOC_A85ENCODE);
static A85DECODE_DEF: MethodDef = function("a85decode", a85decode, DOC_A85DECODE);
static B85ENCODE_DEF: MethodDef = function("b85encode", b85encode, DOC_B85ENCODE);
static B85DECODE_DEF: MethodDef = function("b85decode", b85decode, DOC_B85DECODE);
static Z85ENCODE_DEF: MethodDef = function("z85encode", z85encode, DOC_Z85ENCODE);
static Z85DECODE_DEF: MethodDef = function("z85decode", z85decode, DOC_Z85DECODE);
static INPUT_TYPE_CHECK_DEF: MethodDef = function("_input_type_check", input_type_check_fn, DOC_INPUT_TYPE_CHECK);
static ENCODEBYTES_DEF: MethodDef = function("encodebytes", encodebytes, DOC_ENCODEBYTES);
static DECODEBYTES_DEF: MethodDef = function("decodebytes", decodebytes, DOC_DECODEBYTES);

/// The functions bound before `_urlsafe_decode_translation`, in source order.
static FUNCTIONS_BEFORE_TRANSLATION: [&MethodDef; 5] = [
    &BYTES_FROM_DECODE_DATA_DEF,
    &B64ENCODE_DEF,
    &B64DECODE_DEF,
    &STANDARD_B64ENCODE_DEF,
    &STANDARD_B64DECODE_DEF,
];

/// The functions from `b32encode` to `z85decode`, in source order.
static FUNCTIONS_BEFORE_LEGACY: [&MethodDef; 12] = [
    &B32ENCODE_DEF,
    &B32DECODE_DEF,
    &B32HEXENCODE_DEF,
    &B32HEXDECODE_DEF,
    &B16ENCODE_DEF,
    &B16DECODE_DEF,
    &A85ENCODE_DEF,
    &A85DECODE_DEF,
    &B85ENCODE_DEF,
    &B85DECODE_DEF,
    &Z85ENCODE_DEF,
    &Z85DECODE_DEF,
];

// ── protocol helpers ────────────────────────────────────────────────────────────────────

/// `binascii.<name>`, through the current `binascii` global of `module` (the natives'
/// receiver, whose globals they read as the source's functions read theirs).
fn binascii(rt: &mut Rt, module: Value, name: &'static Name) -> PyResult<Value> {
    let binascii = global(rt, module, "base64", &BINASCII)?;
    protocol::getattr(rt, binascii, name)
}

/// `binascii.<name>(*args, **dict(zip(keywords, values)))`: `args` holds the positional
/// values, then one per keyword name.
fn call_binascii(
    rt: &mut Rt,
    module: Value,
    name: &'static Name,
    args: &[Value],
    keywords: Option<&'static Keywords>,
) -> PyResult<Value> {
    let function = binascii(rt, module, name)?;
    let kwnames = match keywords {
        Some(keywords) => keywords.get(rt)?,
        None => Value::NONE,
    };
    objects::call::call(rt, function, args, kwnames)
}

/// Whether `value` is the native function `def` (the module's own, unpatched).
fn is_native(value: Value, def: &'static MethodDef) -> bool {
    descr::native_def(value).is_some_and(|found| core::ptr::eq(found, def))
}

/// The module global function `name`, called on `s`, running `body` when it is the module's
/// own native `def`.
fn call_own(
    rt: &mut Rt,
    module: Value,
    name: &'static Name,
    def: &'static MethodDef,
    s: Value,
    body: fn(&mut Rt, Value, Value) -> PyResult<Value>,
) -> PyResult<Value> {
    let function = global(rt, module, "base64", name)?;
    if is_native(function, def) {
        body(rt, module, s)
    } else {
        objects::call::call(rt, function, &[s], Value::NONE)
    }
}

/// `_bytes_from_decode_data(s)` through the module global.
fn bytes_from_decode_data(rt: &mut Rt, module: Value, s: Value) -> PyResult<Value> {
    call_own(rt, module, &BYTES_FROM_DECODE_DATA, &BYTES_FROM_DECODE_DATA_DEF, s, decode_data)
}

/// `obj.name(*args)` through the attribute protocol.
fn call_method(rt: &mut Rt, obj: Value, name: &'static Name, args: &[Value]) -> PyResult<Value> {
    protocol::call_method(rt, obj, name, args, Value::NONE)
}

/// `bytes.maketrans(from, to)` of two literals.
fn maketrans(rt: &mut Rt, from: &[u8], to: &[u8]) -> PyResult<Value> {
    let from = bytes::from_bytes(rt, from)?;
    let to = bytes::from_bytes(rt, to)?;
    maketrans_values(rt, from, to)
}

/// `bytes.maketrans(from, to)`.
fn maketrans_values(rt: &mut Rt, from: Value, to: Value) -> PyResult<Value> {
    let class = rt.ty(BuiltinType::Bytes).value(rt);
    protocol::call_method(rt, class, &MAKETRANS, &[from, to], Value::NONE)
}

/// `repr(value)` as Rust text.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let text = repr::repr(rt, value)?;
    Ok(Gc::<Str>::exact(text).map_or_else(String::new, |text| text.to_string()))
}

/// `value.__class__.__name__` as Rust text.
fn class_name(rt: &mut Rt, value: Value) -> PyResult<String> {
    let class = protocol::getattr(rt, value, &CLASS)?;
    let name = protocol::getattr(rt, class, &DUNDER_NAME)?;
    let name = objects::repr::to_str(rt, name)?;
    Ok(Gc::<Str>::exact(name).map_or_else(String::new, |text| text.to_string()))
}

/// A fresh exception `exc(message)`, not raised.
fn exception(rt: &mut Rt, exc: Exc, message: String) -> Value {
    let _ = rt.raise(exc, message);
    rt.take_exception()
}

/// Sets a chaining field (`__cause__`, `__context__`) of `error`.
fn chain(rt: &mut Rt, error: Value, field: objects::Name, value: Value) {
    if let Some(Err(_)) = objects::exceptions::set_chain_field(rt, error, field, value) {
        rt.clear_exception();
    }
}

/// `a < b`, its truth.
fn less(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    let result = compare::rich_compare(rt, a, b, compare::RichOp::Lt)?;
    number::truthy(rt, result)
}

/// `b in s` for the byte `b`.
fn contains_byte(rt: &mut Rt, s: Value, byte: u8) -> PyResult<bool> {
    container::contains(rt, s, int(i64::from(byte)))
}

/// Warns `category` at the caller's line (the source's `stacklevel=2`: the natives add no
/// frame of their own).
fn warn(rt: &mut Rt, category: Exc, message: &str) -> PyResult<()> {
    rt.warn(category, message, 1)
}

/// `chr(byte)!a` for `+` and `/`.
fn ascii_char(byte: u8) -> String {
    format!("'{}'", char::from(byte))
}

// ── the functions ───────────────────────────────────────────────────────────────────────

fn bytes_from_decode_data_fn(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s] = bind::<1>(rt, &SIG_ONE_S, Value::UNBOUND, args, kwnames)?.params;
    decode_data(rt, module, s)
}

/// `_bytes_from_decode_data(s)`: an ASCII `str` encoded, `bytes_types` as they are, any other
/// buffer copied.
fn decode_data(rt: &mut Rt, module: Value, s: Value) -> PyResult<Value> {
    if Gc::<Str>::downcast(s).is_some() {
        // An exact, one-byte ASCII string is its own encoding.
        if let Some(text) = Gc::<Str>::exact(s)
            && string::is_ascii(text)
            && let Some(units) = string::narrow_units(&text)
        {
            return bytes::from_bytes(rt, units);
        }
        let ascii = string::from_str(rt, "ascii")?;
        return match call_method(rt, s, &ENCODE, &[ascii]) {
            Ok(encoded) => Ok(encoded),
            Err(raised) if rt.pending_matches(Exc::UnicodeEncodeError) => {
                let handled = rt.take_exception();
                let error = exception(rt, Exc::ValueError, "string argument should contain only ASCII characters".into());
                chain(rt, error, objects::Name::Context, handled);
                let _ = raised;
                Err(rt.raise_value(error))
            }
            Err(raised) => Err(raised),
        };
    }
    let types = global(rt, module, "base64", &BYTES_TYPES)?;
    if typeops::isinstance(rt, s, types)? {
        return Ok(s);
    }
    let memoryview = rt.ty(BuiltinType::MemoryView).value(rt);
    let view = objects::call::call(rt, memoryview, &[s], Value::NONE)
        .and_then(|view| call_method(rt, view, &TOBYTES, &[]));
    match view {
        Ok(data) => Ok(data),
        Err(raised) if rt.pending_matches(Exc::TypeError) => {
            let handled = rt.take_exception();
            let _ = raised;
            let name = class_name(rt, s)?;
            let name = string::from_str(rt, &name)?;
            let name = repr_text(rt, name)?;
            let error = exception(
                rt,
                Exc::TypeError,
                format!("argument should be a bytes-like object or ASCII string, not {name}"),
            );
            chain(rt, error, objects::Name::Context, handled);
            chain(rt, error, objects::Name::Cause, Value::NONE);
            Err(rt.raise_value(error))
        }
        Err(raised) => Err(raised),
    }
}

/// `binascii.BASE64_ALPHABET[:-2] + altchars`.
fn alphabet_with(rt: &mut Rt, module: Value, altchars: Value) -> PyResult<Value> {
    let alphabet = binascii(rt, module, &BASE64_ALPHABET)?;
    let cut = objects::slice::new(rt, Value::NONE, int(-2), Value::NONE)?;
    let head = container::getitem(rt, alphabet, cut)?;
    number::binary_op(rt, number::BinOp::Add, head, altchars)
}

/// `ValueError(f'invalid altchars: {altchars!r}')`.
fn invalid_altchars(rt: &mut Rt, altchars: Value) -> PyResult<Raised> {
    let text = repr_text(rt, altchars)?;
    Ok(rt.raise(Exc::ValueError, format!("invalid altchars: {text}")))
}

fn b64encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, altchars, padded, wrapcol] = bind::<4>(rt, &SIG_B64ENCODE, Value::UNBOUND, args, kwnames)?.params;
    let padded = or(padded, Value::TRUE);
    let wrapcol = or(wrapcol, int(0));
    if !altchars.is_missing() && !altchars.is_none() {
        if container::len(rt, altchars)? != 2 {
            return Err(invalid_altchars(rt, altchars)?);
        }
        let alphabet = alphabet_with(rt, module, altchars)?;
        let args = [s, padded, wrapcol, Value::FALSE, alphabet];
        return call_binascii(rt, module, &B2A_BASE64, &args, Some(&KW_B64ENCODE_ALPHABET));
    }
    call_binascii(rt, module, &B2A_BASE64, &[s, padded, wrapcol, Value::FALSE], Some(&KW_B64ENCODE))
}

fn b64decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, altchars, validate, padded, ignorechars, canonical] =
        bind::<6>(rt, &SIG_B64DECODE, Value::UNBOUND, args, kwnames)?.params;
    let s = bytes_from_decode_data(rt, module, s)?;
    let not_specified = global(rt, module, "base64", &NOT_SPECIFIED)?;
    let ignorechars = or(ignorechars, not_specified);
    let validate = match or(validate, not_specified) {
        value if value == not_specified => Value::from_bool(ignorechars != not_specified),
        value => value,
    };
    let padded = or(padded, Value::TRUE);
    let canonical = or(canonical, Value::FALSE);
    let mut s = s;
    let mut badchar = None;
    let mut altchars = or(altchars, Value::NONE);
    if !altchars.is_none() {
        altchars = bytes_from_decode_data(rt, module, altchars)?;
        if container::len(rt, altchars)? != 2 {
            return Err(invalid_altchars(rt, altchars)?);
        }
        if ignorechars == not_specified {
            for byte in [b'+', b'/'] {
                if !contains_byte(rt, altchars, byte)? && contains_byte(rt, s, byte)? {
                    badchar = Some(byte);
                    break;
                }
            }
            let standard = bytes::from_bytes(rt, b"+/")?;
            let table = maketrans_values(rt, altchars, standard)?;
            s = call_method(rt, s, &TRANSLATE, &[table])?;
        } else {
            let alphabet = alphabet_with(rt, module, altchars)?;
            return call_binascii(
                rt,
                module,
                &A2B_BASE64,
                &[s, validate, alphabet, padded, ignorechars, canonical],
                Some(&KW_B64DECODE_ALPHABET),
            );
        }
    }
    let ignorechars = if ignorechars == not_specified { bytes::from_bytes(rt, b"")? } else { ignorechars };
    let args = [s, validate, padded, ignorechars, canonical];
    let result = call_binascii(rt, module, &A2B_BASE64, &args, Some(&KW_B64DECODE))?;
    if let Some(byte) = badchar {
        let shown = repr_text(rt, altchars)?;
        if number::truthy(rt, validate)? {
            let message = format!(
                "invalid character {} in Base64 data with altchars={shown} and validate=True will be an error in future Python versions",
                ascii_char(byte)
            );
            warn(rt, Exc::DeprecationWarning, &message)?;
        } else {
            let message = format!(
                "invalid character {} in Base64 data with altchars={shown} and validate=False will be discarded in future Python versions",
                ascii_char(byte)
            );
            warn(rt, Exc::FutureWarning, &message)?;
        }
    }
    Ok(result)
}

fn standard_b64encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s] = bind::<1>(rt, &SIG_STANDARD_B64ENCODE, Value::UNBOUND, args, kwnames)?.params;
    let function = global(rt, module, "base64", &B64ENCODE)?;
    if is_native(function, &B64ENCODE_DEF) {
        return call_binascii(rt, module, &B2A_BASE64, &[s, Value::TRUE, int(0), Value::FALSE], Some(&KW_B64ENCODE));
    }
    objects::call::call(rt, function, &[s], Value::NONE)
}

fn standard_b64decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s] = bind::<1>(rt, &SIG_STANDARD_B64DECODE, Value::UNBOUND, args, kwnames)?.params;
    let function = global(rt, module, "base64", &B64DECODE)?;
    objects::call::call(rt, function, &[s], Value::NONE)
}

fn urlsafe_b64encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, padded] = bind::<2>(rt, &SIG_URLSAFE_B64ENCODE, Value::UNBOUND, args, kwnames)?.params;
    let padded = or(padded, Value::TRUE);
    let alphabet = binascii(rt, module, &URLSAFE_BASE64_ALPHABET)?;
    call_binascii(rt, module, &B2A_BASE64, &[s, padded, Value::FALSE, alphabet], Some(&KW_URLSAFE_ENCODE))
}

fn urlsafe_b64decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, padded] = bind::<2>(rt, &SIG_URLSAFE_B64DECODE, Value::UNBOUND, args, kwnames)?.params;
    let padded = or(padded, Value::FALSE);
    let s = bytes_from_decode_data(rt, module, s)?;
    let mut badchar = None;
    for byte in [b'+', b'/'] {
        if contains_byte(rt, s, byte)? {
            badchar = Some(byte);
            break;
        }
    }
    let table = global(rt, module, "base64", &URLSAFE_DECODE_TRANSLATION)?;
    let s = call_method(rt, s, &TRANSLATE, &[table])?;
    let result = call_binascii(rt, module, &A2B_BASE64, &[s, Value::FALSE, padded], Some(&KW_URLSAFE_DECODE))?;
    if let Some(byte) = badchar {
        let message = format!(
            "invalid character {} in URL-safe Base64 data will be discarded in future Python versions",
            ascii_char(byte)
        );
        warn(rt, Exc::FutureWarning, &message)?;
    }
    Ok(result)
}

fn b32encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, padded, wrapcol] = bind::<3>(rt, &SIG_B32ENCODE, Value::UNBOUND, args, kwnames)?.params;
    let (padded, wrapcol) = (or(padded, Value::TRUE), or(wrapcol, int(0)));
    call_binascii(rt, module, &B2A_BASE32, &[s, padded, wrapcol], Some(&KW_B32ENCODE))
}

fn b32decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, casefold, map01, padded, ignorechars, canonical] =
        bind::<6>(rt, &SIG_B32DECODE, Value::UNBOUND, args, kwnames)?.params;
    let mut s = bytes_from_decode_data(rt, module, s)?;
    let map01 = or(map01, Value::NONE);
    if !map01.is_none() {
        let map01 = bytes_from_decode_data(rt, module, map01)?;
        let letter = bytes::from_bytes(rt, b"O")?;
        let to = number::binary_op(rt, number::BinOp::Add, letter, map01)?;
        let from = bytes::from_bytes(rt, b"01")?;
        let table = maketrans_values(rt, from, to)?;
        s = call_method(rt, s, &TRANSLATE, &[table])?;
    }
    if number::truthy(rt, or(casefold, Value::FALSE))? {
        s = call_method(rt, s, &UPPER, &[])?;
    }
    let ignorechars = match ignorechars {
        value if value.is_missing() => bytes::from_bytes(rt, b"")?,
        value => value,
    };
    let (padded, canonical) = (or(padded, Value::TRUE), or(canonical, Value::FALSE));
    call_binascii(rt, module, &A2B_BASE32, &[s, padded, ignorechars, canonical], Some(&KW_B32DECODE))
}

fn b32hexencode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, padded, wrapcol] = bind::<3>(rt, &SIG_B32HEXENCODE, Value::UNBOUND, args, kwnames)?.params;
    let (padded, wrapcol) = (or(padded, Value::TRUE), or(wrapcol, int(0)));
    let alphabet = binascii(rt, module, &BASE32HEX_ALPHABET)?;
    call_binascii(rt, module, &B2A_BASE32, &[s, padded, wrapcol, alphabet], Some(&KW_B32HEXENCODE))
}

fn b32hexdecode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, casefold, padded, ignorechars, canonical] =
        bind::<5>(rt, &SIG_B32HEXDECODE, Value::UNBOUND, args, kwnames)?.params;
    let mut s = bytes_from_decode_data(rt, module, s)?;
    if number::truthy(rt, or(casefold, Value::FALSE))? {
        s = call_method(rt, s, &UPPER, &[])?;
    }
    let alphabet = binascii(rt, module, &BASE32HEX_ALPHABET)?;
    let ignorechars = match ignorechars {
        value if value.is_missing() => bytes::from_bytes(rt, b"")?,
        value => value,
    };
    let (padded, canonical) = (or(padded, Value::TRUE), or(canonical, Value::FALSE));
    call_binascii(rt, module, &A2B_BASE32, &[s, alphabet, padded, ignorechars, canonical], Some(&KW_B32HEXDECODE))
}

fn b16encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, wrapcol] = bind::<2>(rt, &SIG_B16ENCODE, Value::UNBOUND, args, kwnames)?.params;
    let wrapcol = or(wrapcol, int(0));
    if !number::truthy(rt, wrapcol)? {
        let digits = call_binascii(rt, module, &HEXLIFY, &[s], None)?;
        return call_method(rt, digits, &UPPER, &[]);
    }
    if less(rt, wrapcol, int(0))? {
        return Err(rt.raise(Exc::ValueError, "Negative wrapcol"));
    }
    let two = int(2);
    let wrapcol = if less(rt, wrapcol, two)? { two } else { wrapcol };
    let half = number::binary_op(rt, number::BinOp::FloorDiv, wrapcol, two)?;
    let per = number::unary_op(rt, number::UnaryOp::Neg, half)?;
    let newline = bytes::from_bytes(rt, b"\n")?;
    let digits = call_binascii(rt, module, &HEXLIFY, &[s, per, newline], Some(&KW_HEXLIFY_SEP))?;
    call_method(rt, digits, &UPPER, &[])
}

fn b16decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, casefold, ignorechars] = bind::<3>(rt, &SIG_B16DECODE, Value::UNBOUND, args, kwnames)?.params;
    let mut s = s;
    let mut ignorechars = match ignorechars {
        value if value.is_missing() => bytes::from_bytes(rt, b"")?,
        value => value,
    };
    if !number::truthy(rt, or(casefold, Value::FALSE))? {
        s = bytes_from_decode_data(rt, module, s)?;
        let bytes_class = rt.ty(BuiltinType::Bytes).value(rt);
        if !typeops::isinstance(rt, ignorechars, bytes_class)? {
            let memoryview = rt.ty(BuiltinType::MemoryView).value(rt);
            let view = objects::call::call(rt, memoryview, &[ignorechars], Value::NONE)?;
            ignorechars = objects::call::call(rt, bytes_class, &[view], Value::NONE)?;
        }
        for byte in *b"abcdef" {
            if contains_byte(rt, s, byte)? && !contains_byte(rt, ignorechars, byte)? {
                let error = binascii(rt, module, &ERROR)?;
                let message = string::from_str(rt, "Non-base16 digit found")?;
                let error = objects::call::call(rt, error, &[message], Value::NONE)?;
                return Err(rt.raise_value(error));
            }
        }
        let delete = bytes::from_bytes(rt, b"abcdef")?;
        let kwnames = KW_DELETE.get(rt)?;
        s = protocol::call_method(rt, s, &TRANSLATE, &[Value::NONE, delete], kwnames)?;
    }
    call_binascii(rt, module, &UNHEXLIFY, &[s, ignorechars], Some(&KW_IGNORECHARS))
}

fn a85encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [b, foldspaces, wrapcol, pad, adobe] = bind::<5>(rt, &SIG_A85ENCODE, Value::UNBOUND, args, kwnames)?.params;
    let values = [b, or(foldspaces, Value::FALSE), or(adobe, Value::FALSE), or(wrapcol, int(0)), or(pad, Value::FALSE)];
    call_binascii(rt, module, &B2A_ASCII85, &values, Some(&KW_A85ENCODE))
}

fn a85decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [b, foldspaces, adobe, ignorechars, canonical] =
        bind::<5>(rt, &SIG_A85DECODE, Value::UNBOUND, args, kwnames)?.params;
    let ignorechars = match ignorechars {
        value if value.is_missing() => bytes::from_bytes(rt, b" \t\n\r\x0b")?,
        value => value,
    };
    let values = [b, or(foldspaces, Value::FALSE), or(adobe, Value::FALSE), ignorechars, or(canonical, Value::FALSE)];
    call_binascii(rt, module, &A2B_ASCII85, &values, Some(&KW_A85DECODE))
}

fn b85encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [b, pad, wrapcol] = bind::<3>(rt, &SIG_B85ENCODE, Value::UNBOUND, args, kwnames)?.params;
    call_binascii(rt, module, &B2A_BASE85, &[b, or(wrapcol, int(0)), or(pad, Value::FALSE)], Some(&KW_B85ENCODE))
}

fn b85decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [b, ignorechars, canonical] = bind::<3>(rt, &SIG_B85DECODE, Value::UNBOUND, args, kwnames)?.params;
    let ignorechars = match ignorechars {
        value if value.is_missing() => bytes::from_bytes(rt, b"")?,
        value => value,
    };
    call_binascii(rt, module, &A2B_BASE85, &[b, ignorechars, or(canonical, Value::FALSE)], Some(&KW_B85DECODE))
}

fn z85encode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, pad, wrapcol] = bind::<3>(rt, &SIG_Z85ENCODE, Value::UNBOUND, args, kwnames)?.params;
    let alphabet = binascii(rt, module, &Z85_ALPHABET)?;
    let args = [s, or(wrapcol, int(0)), or(pad, Value::FALSE), alphabet];
    call_binascii(rt, module, &B2A_BASE85, &args, Some(&KW_Z85ENCODE))
}

fn z85decode(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s, ignorechars, canonical] = bind::<3>(rt, &SIG_Z85DECODE, Value::UNBOUND, args, kwnames)?.params;
    let alphabet = binascii(rt, module, &Z85_ALPHABET)?;
    let ignorechars = match ignorechars {
        value if value.is_missing() => bytes::from_bytes(rt, b"")?,
        value => value,
    };
    let args = [s, alphabet, ignorechars, or(canonical, Value::FALSE)];
    call_binascii(rt, module, &A2B_BASE85, &args, Some(&KW_Z85DECODE))
}

fn input_type_check_fn(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s] = bind::<1>(rt, &SIG_INPUT_TYPE_CHECK, Value::UNBOUND, args, kwnames)?.params;
    input_type_check(rt, module, s)
}

/// `_input_type_check(s)`: a one-dimensional buffer of single bytes, else `TypeError`.
fn input_type_check(rt: &mut Rt, _: Value, s: Value) -> PyResult<Value> {
    // `memoryview` of an exact `bytes` or `bytearray` always has format 'B' and one dimension.
    if rt.is_exact(s, BuiltinType::Bytes) || rt.is_exact(s, BuiltinType::ByteArray) {
        return Ok(Value::NONE);
    }
    let memoryview = rt.ty(BuiltinType::MemoryView).value(rt);
    let view = match objects::call::call(rt, memoryview, &[s], Value::NONE) {
        Ok(view) => view,
        Err(raised) if rt.pending_matches(Exc::TypeError) => {
            let handled = rt.take_exception();
            let _ = raised;
            let name = class_name(rt, s)?;
            let error = exception(rt, Exc::TypeError, format!("expected bytes-like object, not {name}"));
            chain(rt, error, objects::Name::Context, handled);
            chain(rt, error, objects::Name::Cause, handled);
            return Err(rt.raise_value(error));
        }
        Err(raised) => return Err(raised),
    };
    let format = protocol::getattr(rt, view, &FORMAT)?;
    let mut single = false;
    for accepted in ["c", "b", "B"] {
        let accepted = string::from_str(rt, accepted)?;
        if compare::eq(rt, format, accepted)? {
            single = true;
            break;
        }
    }
    if !single {
        let shown = repr_text(rt, format)?;
        let name = class_name(rt, s)?;
        return Err(rt.raise(Exc::TypeError, format!("expected single byte elements, not {shown} from {name}")));
    }
    let ndim = protocol::getattr(rt, view, &NDIM)?;
    if !compare::eq(rt, ndim, int(1))? {
        let count = objects::int::to_i64(ndim).unwrap_or(0);
        let name = class_name(rt, s)?;
        return Err(rt.raise(Exc::TypeError, format!("expected 1-D data, not {count}-D data from {name}")));
    }
    Ok(Value::NONE)
}

/// `_input_type_check(s)` through the module global.
fn checked_input(rt: &mut Rt, module: Value, s: Value) -> PyResult<()> {
    call_own(rt, module, &INPUT_TYPE_CHECK, &INPUT_TYPE_CHECK_DEF, s, input_type_check).map(|_| ())
}

fn encodebytes(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s] = bind::<1>(rt, &SIG_ENCODEBYTES, Value::UNBOUND, args, kwnames)?.params;
    checked_input(rt, module, s)?;
    let width = global(rt, module, "base64", &MAXLINESIZE_NAME)?;
    let result = call_binascii(rt, module, &B2A_BASE64, &[s, width], Some(&KW_WRAPCOL))?;
    let newline = bytes::from_bytes(rt, b"\n")?;
    if compare::eq(rt, result, newline)? {
        return bytes::from_bytes(rt, b"");
    }
    Ok(result)
}

fn decodebytes(rt: &mut Rt, module: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let [s] = bind::<1>(rt, &SIG_DECODEBYTES, Value::UNBOUND, args, kwnames)?.params;
    checked_input(rt, module, s)?;
    call_binascii(rt, module, &A2B_BASE64, &[s], None)
}

// ── texts ───────────────────────────────────────────────────────────────────────────────

/// `_bytes_from_decode_data`'s `__text_signature__` and `__doc__`.
const DOC_BYTES_FROM_DECODE_DATA: &str = "_bytes_from_decode_data(s)\n--\n\n";
/// `b64encode`'s `__text_signature__` and `__doc__`.
const DOC_B64ENCODE: &str = "b64encode(s, altchars=None, *, padded=True, wrapcol=0)\n--\n\nEncode the bytes-like object s using Base64 and return a bytes object.\n\nOptional altchars should be a byte string of length 2 which specifies an\nalternative alphabet for the '+' and '/' characters.  This allows an\napplication to e.g. generate url or filesystem safe Base64 strings.\n\nIf padded is false, omit padding in the output.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n";
/// `b64decode`'s `__text_signature__` and `__doc__`.
const DOC_B64DECODE: &str = "b64decode(s, altchars=None, validate=['NOT SPECIFIED'], *, padded=True, ignorechars=['NOT SPECIFIED'], canonical=False)\n--\n\nDecode the Base64 encoded bytes-like object or ASCII string s.\n\nOptional altchars must be a bytes-like object or ASCII string of length 2\nwhich specifies the alternative alphabet used instead of the '+' and '/'\ncharacters.\n\nIf padded is false, padding in input is not required.\n\nThe result is returned as a bytes object.  A binascii.Error is raised if\ns is incorrectly padded.\n\nIf ignorechars is specified, it should be a byte string containing\ncharacters to ignore from the input.  The default value of validate is\nTrue if ignorechars is specified, False otherwise.\n\nIf validate is false, characters that are neither in the normal base-64\nalphabet nor the alternative alphabet are discarded prior to the\npadding check.  If validate is true, these non-alphabet characters in\nthe input result in a binascii.Error if they are not in ignorechars.\nFor more information about the strict base64 check, see:\n\nhttps://docs.python.org/3.11/library/binascii.html#binascii.a2b_base64\n";
/// `standard_b64encode`'s `__text_signature__` and `__doc__`.
const DOC_STANDARD_B64ENCODE: &str = "standard_b64encode(s)\n--\n\nEncode bytes-like object s using the standard Base64 alphabet.\n\nThe result is returned as a bytes object.\n";
/// `standard_b64decode`'s `__text_signature__` and `__doc__`.
const DOC_STANDARD_B64DECODE: &str = "standard_b64decode(s)\n--\n\nDecode bytes encoded with the standard Base64 alphabet.\n\nArgument s is a bytes-like object or ASCII string to decode.  The result\nis returned as a bytes object.  A binascii.Error is raised if the input\nis incorrectly padded.  Characters that are not in the standard alphabet\nare discarded prior to the padding check.\n";
/// `urlsafe_b64encode`'s `__text_signature__` and `__doc__`.
const DOC_URLSAFE_B64ENCODE: &str = "urlsafe_b64encode(s, *, padded=True)\n--\n\nEncode bytes using the URL- and filesystem-safe Base64 alphabet.\n\nArgument s is a bytes-like object to encode.  The result is returned as a\nbytes object.  The alphabet uses '-' instead of '+' and '_' instead of\n'/'.\n\nIf padded is false, omit padding in the output.\n";
/// `urlsafe_b64decode`'s `__text_signature__` and `__doc__`.
const DOC_URLSAFE_B64DECODE: &str = "urlsafe_b64decode(s, *, padded=False)\n--\n\nDecode bytes using the URL- and filesystem-safe Base64 alphabet.\n\nArgument s is a bytes-like object or ASCII string to decode.  The result\nis returned as a bytes object.  A binascii.Error is raised if the input\nis incorrectly padded.  Characters that are not in the URL-safe base-64\nalphabet, and are not a plus '+' or slash '/', are discarded prior to the\npadding check.\n\nIf padded is false, padding in input is not required.\n\nThe alphabet uses '-' instead of '+' and '_' instead of '/'.\n";
/// `b32encode`'s `__text_signature__` and `__doc__`.
const DOC_B32ENCODE: &str = "b32encode(s, *, padded=True, wrapcol=0)\n--\n\n\nEncode the bytes-like objects using base32 and return a bytes object.\n\nIf padded is false, omit padding in the output.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n";
/// `b32decode`'s `__text_signature__` and `__doc__`.
const DOC_B32DECODE: &str = "b32decode(s, casefold=False, map01=None, *, padded=True, ignorechars=b'', canonical=False)\n--\n\n\nDecode the base32 encoded bytes-like object or ASCII string s.\n\nOptional casefold is a flag specifying whether a lowercase alphabet is\nacceptable as input.  For security purposes, the default is False.\n\nIf padded is false, padding in input is not required.\n\nignorechars should be a byte string containing characters to ignore\nfrom the input.\n\nRFC 4648 allows for optional mapping of the digit 0 (zero) to the\nletter O (oh), and for optional mapping of the digit 1 (one) to\neither the letter I (eye) or letter L (el).  The optional argument\nmap01 when not None, specifies which letter the digit 1 should be\nmapped to (when map01 is not None, the digit 0 is always mapped to\nthe letter O).  For security purposes the default is None, so that\n0 and 1 are not allowed in the input.\n\nThe result is returned as a bytes object.  A binascii.Error is raised if\nthe input is incorrectly padded or if there are non-alphabet\ncharacters present in the input.\n";
/// `b32hexencode`'s `__text_signature__` and `__doc__`.
const DOC_B32HEXENCODE: &str = "b32hexencode(s, *, padded=True, wrapcol=0)\n--\n\n\nEncode the bytes-like objects using base32hex and return a bytes object.\n\nIf padded is false, omit padding in the output.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n";
/// `b32hexdecode`'s `__text_signature__` and `__doc__`.
const DOC_B32HEXDECODE: &str = "b32hexdecode(s, casefold=False, *, padded=True, ignorechars=b'', canonical=False)\n--\n\n\nDecode the base32hex encoded bytes-like object or ASCII string s.\n\nOptional casefold is a flag specifying whether a lowercase alphabet is\nacceptable as input.  For security purposes, the default is False.\n\nIf padded is false, padding in input is not required.\n\nignorechars should be a byte string containing characters to ignore\nfrom the input.\n\nThe result is returned as a bytes object.  A binascii.Error is raised if\nthe input is incorrectly padded or if there are non-alphabet\ncharacters present in the input.\n";
/// `b16encode`'s `__text_signature__` and `__doc__`.
const DOC_B16ENCODE: &str = "b16encode(s, *, wrapcol=0)\n--\n\nEncode the bytes-like object s using Base16 and return a bytes object.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n";
/// `b16decode`'s `__text_signature__` and `__doc__`.
const DOC_B16DECODE: &str = "b16decode(s, casefold=False, *, ignorechars=b'')\n--\n\nDecode the Base16 encoded bytes-like object or ASCII string s.\n\nOptional casefold is a flag specifying whether a lowercase alphabet is\nacceptable as input.  For security purposes, the default is False.\n\nignorechars should be a byte string containing characters to ignore\nfrom the input.\n\nThe result is returned as a bytes object.  A binascii.Error is raised if\ns is incorrectly padded or if there are non-alphabet characters present\nin the input.\n";
/// `a85encode`'s `__text_signature__` and `__doc__`.
const DOC_A85ENCODE: &str = "a85encode(b, *, foldspaces=False, wrapcol=0, pad=False, adobe=False)\n--\n\nEncode bytes-like object b using Ascii85 and return a bytes object.\n\nfoldspaces is an optional flag that uses the special short sequence 'y'\ninstead of 4 consecutive spaces (ASCII 0x20) as supported by 'btoa'. This\nfeature is not supported by the standard encoding used in PDF.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n\npad controls whether zero-padding applied to the end of the input\nis fully retained in the output encoding, as done by btoa,\nproducing an exact multiple of 5 bytes of output.\n\nadobe controls whether the encoded byte sequence is framed with <~\nand ~>, as in a PostScript base-85 string literal.  Note that\nwhile ASCII85Decode streams in PDF documents must be terminated\nwith ~>, they must not use a leading <~.\n\n";
/// `a85decode`'s `__text_signature__` and `__doc__`.
const DOC_A85DECODE: &str = "a85decode(b, *, foldspaces=False, adobe=False, ignorechars=b' \\t\\n\\r\\x0b', canonical=False)\n--\n\nDecode the Ascii85 encoded bytes-like object or ASCII string b.\n\nfoldspaces is a flag that specifies whether the 'y' short sequence\nshould be accepted as shorthand for 4 consecutive spaces (ASCII\n0x20).  This feature is not supported by the standard Ascii85\nencoding used in PDF and PostScript.\n\nadobe controls whether the <~ and ~> markers are present. While\nthe leading <~ is not required, the input must end with ~>, or a\nValueError is raised.\n\nignorechars should be a byte string containing characters to ignore from the\ninput. This should only contain whitespace characters, and by default\ncontains all whitespace characters in ASCII.\n\nIf canonical is true, non-canonical encodings are rejected.\n\nThe result is returned as a bytes object.\n";
/// `b85encode`'s `__text_signature__` and `__doc__`.
const DOC_B85ENCODE: &str = "b85encode(b, pad=False, *, wrapcol=0)\n--\n\nEncode bytes-like object b in base85 format and return a bytes object.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n\nThe input is padded with b'\u{0}' so its length is a multiple of 4\nbytes before encoding.  If pad is true, all the resulting\ncharacters are retained in the output, which will always be a\nmultiple of 5 bytes.\n";
/// `b85decode`'s `__text_signature__` and `__doc__`.
const DOC_B85DECODE: &str = "b85decode(b, *, ignorechars=b'', canonical=False)\n--\n\nDecode the base85-encoded bytes-like object or ASCII string b\n\nIf canonical is true, non-canonical encodings are rejected.\n\nThe result is returned as a bytes object.\n";
/// `z85encode`'s `__text_signature__` and `__doc__`.
const DOC_Z85ENCODE: &str = "z85encode(s, pad=False, *, wrapcol=0)\n--\n\nEncode bytes-like object b in z85 format and return a bytes object.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n\nThe input is padded with b'\u{0}' so its length is a multiple of\nbytes before encoding.  If pad is true, all the resulting\ncharacters are retained in the output, which will always be a\nmultiple of 5 bytes, as required by the ZeroMQ standard.\n";
/// `z85decode`'s `__text_signature__` and `__doc__`.
const DOC_Z85DECODE: &str = "z85decode(s, *, ignorechars=b'', canonical=False)\n--\n\nDecode the z85-encoded bytes-like object or ASCII string b\n\nIf canonical is true, non-canonical encodings are rejected.\n\nThe result is returned as a bytes object.\n";
/// `_input_type_check`'s `__text_signature__` and `__doc__`.
const DOC_INPUT_TYPE_CHECK: &str = "_input_type_check(s)\n--\n\n";
/// `encodebytes`'s `__text_signature__` and `__doc__`.
const DOC_ENCODEBYTES: &str = "encodebytes(s)\n--\n\nEncode a bytestring into a bytes object containing multiple lines\nof base-64 data.";
/// `decodebytes`'s `__text_signature__` and `__doc__`.
const DOC_DECODEBYTES: &str = "decodebytes(s)\n--\n\nDecode a bytestring of base-64 data into a bytes object.";
/// `_B32_ENCODE_DOCSTRING`.
const B32_ENCODE_DOCSTRING: &str = "\nEncode the bytes-like objects using {encoding} and return a bytes object.\n\nIf padded is false, omit padding in the output.\n\nIf wrapcol is non-zero, insert a newline (b'\\n') character after at most\nevery wrapcol characters.\n";
/// `_B32_DECODE_DOCSTRING`.
const B32_DECODE_DOCSTRING: &str = "\nDecode the {encoding} encoded bytes-like object or ASCII string s.\n\nOptional casefold is a flag specifying whether a lowercase alphabet is\nacceptable as input.  For security purposes, the default is False.\n\nIf padded is false, padding in input is not required.\n\nignorechars should be a byte string containing characters to ignore\nfrom the input.\n{extra_args}\nThe result is returned as a bytes object.  A binascii.Error is raised if\nthe input is incorrectly padded or if there are non-alphabet\ncharacters present in the input.\n";
/// `_B32_DECODE_MAP01_DOCSTRING`.
const B32_DECODE_MAP01_DOCSTRING: &str = "\nRFC 4648 allows for optional mapping of the digit 0 (zero) to the\nletter O (oh), and for optional mapping of the digit 1 (one) to\neither the letter I (eye) or letter L (el).  The optional argument\nmap01 when not None, specifies which letter the digit 1 should be\nmapped to (when map01 is not None, the digit 0 is always mapped to\nthe letter O).  For security purposes the default is None, so that\n0 and 1 are not allowed in the input.\n";
