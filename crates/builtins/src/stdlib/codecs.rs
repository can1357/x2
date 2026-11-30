//! The Python codec registry and the native primitives used by `Lib/codecs.py`.

use abi::Value;
use objects::buffer as buffer_api;
use objects::dict::Dict;
use objects::string::Str;
use objects::tuple::Tuple;
use objects::typeops::StaticTypeSpec;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Slot, TypeFlags, attribute,
    call, container, dict, instance, int, intern, list, string, tuple, typeops,
};
use vm::{TypeKey, VmThread};

use super::clinic;
use crate::module;

mod bridge;
mod charmap;
mod errors;
mod primitives;
mod utf7;

pub use charmap::ENCODING_MAP_TYPE;
pub(crate) use errors::lookup as lookup_error;

/// Rooted identity of the interpreter's private codec registry owner.
pub static CODEC_REGISTRY_TYPE: TypeKey = TypeKey::new("_codecs._Registry");

const SEARCH: usize = 0;
const CACHE: usize = 1;
const ERRORS: usize = 2;
const IMPORTING: usize = 3;

/// Installs registry dispatch before the lazy `_codecs` module has been imported.
pub fn install_hooks(vm: &mut VmThread) {
    bridge::install(vm);
}

/// Creates `_codecs`, its per-interpreter registry, and every native codec primitive.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = module::new(vm, "_codecs")?;
    if vm.registered_type(&CODEC_REGISTRY_TYPE).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "_Registry",
                module: "_codecs",
                doc: None,
                layout: instance::layout(4),
                flags: TypeFlags::NONE,
                methods: &[],
            },
            &[],
        )?;
        vm.register_type(&CODEC_REGISTRY_TYPE, ty);
        let state = instance::new(&mut vm.rt, ty)?;
        let fields = vm.rt.fields(state).expect("registry fields");
        let search = list::from_slice(&mut vm.rt, &[])?;
        fields.set(&vm.rt, SEARCH, search);
        for index in [CACHE, ERRORS] {
            let value = dict::new(&mut vm.rt)?;
            fields.set(&vm.rt, index, value);
        }
        fields.set(&vm.rt, IMPORTING, Value::FALSE);
        let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
        let key = vm.rt.name(Name::Args);
        dict::setitem(&mut vm.rt, namespace, key, state)?;
    }
    for def in METHODS {
        module::native(&mut vm.rt, module, def)?;
    }
    errors::install(vm, module)?;
    charmap::install(vm, module)?;
    primitives::install(vm, module)?;
    install_hooks(vm);
    Ok(module)
}

fn state(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native codec functions and codec hooks are installed only in a VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    if vm.registered_type(&CODEC_REGISTRY_TYPE).is_none() {
        init(vm)?;
    }
    let ty = vm
        .registered_type(&CODEC_REGISTRY_TYPE)
        .expect("registry initialized");
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("registry namespace");
    let key = vm.rt.name(Name::Args);
    dict::lookup(&mut vm.rt, namespace, key)?.ok_or_else(|| {
        vm.rt
            .raise(Exc::SystemError, "codec registry lost its state")
    })
}

fn field(rt: &mut Rt, index: usize) -> PyResult<Value> {
    let state = state(rt)?;
    Ok(rt.fields(state).expect("registry fields").get(index))
}

fn error_table(rt: &mut Rt) -> PyResult<Gc<Dict>> {
    Ok(Gc::<Dict>::downcast(field(rt, ERRORS)?).expect("error registry dict"))
}

fn callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(Slot::Call).is_some()
}

fn argument_type(rt: &Rt, value: Value) -> String {
    if value.is_none() {
        "None".to_owned()
    } else {
        rt.type_name(value).to_string()
    }
}

fn text(rt: &mut Rt, value: Value, function: &str, position: usize) -> PyResult<Gc<Str>> {
    Gc::<Str>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "{function}() argument {position} must be str, not {}",
                argument_type(rt, value)
            ),
        )
    })
}

fn name(rt: &mut Rt, value: Value, function: &str) -> PyResult<String> {
    name_text(rt, value, function).map(|value| value.to_string())
}

/// A validated name argument: a `str` without NUL or surrogates.
fn name_text(rt: &mut Rt, value: Value, function: &str) -> PyResult<Gc<Str>> {
    let Some(value) = Gc::<Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{function}() argument must be str, not {}",
                argument_type(rt, value)
            ),
        ));
    };
    validate_name(rt, value)?;
    Ok(value)
}

fn validate_name(rt: &mut Rt, value: Gc<Str>) -> PyResult<()> {
    if let Some(units) = string::narrow_units(&value).filter(|_| string::is_ascii(value)) {
        // ASCII has no surrogates; only a NUL can be wrong.
        if units.contains(&0) {
            return Err(rt.raise(Exc::ValueError, "embedded null character"));
        }
        return Ok(());
    }
    if string::code_points(value).any(|cp| (0xd800..=0xdfff).contains(&cp)) {
        let utf8 = intern::intern_static(rt, "utf-8")?;
        string::encode_builtin(rt, value, utf8, Value::MISSING)?;
    }
    if string::code_points(value).any(|cp| cp == 0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(())
}

fn parameter(rt: &mut Rt, value: Value, function: &str, position: usize) -> PyResult<Value> {
    if value.is_missing() || value.is_none() {
        return intern::intern_static(rt, "strict");
    }
    let Some(s) = Gc::<Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{function}() argument {position} must be str or None, not {}",
                argument_type(rt, value)
            ),
        ));
    };
    validate_name(rt, s)?;
    Ok(value)
}

fn buffer(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    buffer_api::to_vec(rt, value)
}

fn pair(rt: &mut Rt, value: Value, consumed: usize) -> PyResult<Value> {
    let count = int::from_i128(rt, consumed as i128)?;
    tuple::from_slice(rt, &[value, count])
}

fn unicode_error(
    rt: &mut Rt,
    kind: Exc,
    encoding: &str,
    input: Value,
    start: usize,
    end: usize,
    reason: &str,
) -> PyResult<Value> {
    let encoding = string::from_str(rt, encoding)?;
    let start = int::from_i128(rt, start as i128)?;
    let end = int::from_i128(rt, end as i128)?;
    let reason = string::from_str(rt, reason)?;
    typeops::call_type(
        rt,
        rt.ty(kind.builtin()),
        &[encoding, input, start, end, reason],
        Value::NONE,
    )
}

fn get_attr(rt: &mut Rt, value: Value, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr(rt, value, name)
}

/// Imports `encodings` once (it registers the standard search function); returns the
/// registry state.
fn ensure_encodings(rt: &mut Rt) -> PyResult<Value> {
    let registry = state(rt)?;
    let fields = rt.fields(registry).expect("registry fields");
    if fields.get(IMPORTING).as_bool() {
        return Ok(registry);
    }
    fields.set(rt, IMPORTING, Value::TRUE);
    // SAFETY: the runtime belongs to the invoking interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    let name = intern::intern_static(&mut vm.rt, "encodings")?;
    let fromlist = vm.rt.shared().consts.empty_tuple;
    let level = Value::int(0).expect("zero");
    match vm::import::import_name(vm, name, Value::NONE, Value::NONE, fromlist, level) {
        Ok(_) => Ok(registry),
        Err(raised) => {
            fields.set(&vm.rt, IMPORTING, Value::FALSE);
            Err(raised)
        }
    }
}

/// The registry key of an encoding name (`normalizestring` in `Python/codecs.c`): ASCII
/// letters lowered and spaces turned into hyphens, everything else kept.
fn normalize(encoding: &str) -> String {
    encoding
        .chars()
        .map(|ch| {
            if ch == ' ' {
                '-'
            } else {
                ch.to_ascii_lowercase()
            }
        })
        .collect()
}

static NORMALIZE_ENCODING: clinic::Signature = clinic::Signature {
    name: "_normalize_encoding",
    qualified: "_codecs._normalize_encoding",
    params: &["encoding"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `_codecs._normalize_encoding(encoding)`: `_Py_normalize_encoding` over the UTF-8 bytes of
/// `encoding` without lowering: runs of bytes other than ASCII alphanumerics and `.` become one
/// `_` between kept characters, and a NUL byte ends the name.
fn normalize_encoding(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [encoding] = clinic::bind::<1>(rt, &NORMALIZE_ENCODING, args, names)?;
    let Some(text) = Gc::<Str>::downcast(encoding) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "_normalize_encoding() argument 'encoding' must be str, not {}",
                argument_type(rt, encoding)
            ),
        ));
    };
    if string::code_points(text).any(|cp| (0xd800..=0xdfff).contains(&cp)) {
        let utf8 = intern::intern_static(rt, "utf-8")?;
        string::encode_builtin(rt, text, utf8, Value::MISSING)?;
    }
    let mut result = String::new();
    let mut punctuation = false;
    for cp in string::code_points(text) {
        if cp == 0 {
            break;
        }
        match char::from_u32(cp).filter(|ch| ch.is_ascii_alphanumeric() || *ch == '.') {
            Some(ch) => {
                if punctuation && !result.is_empty() {
                    result.push('_');
                }
                result.push(ch);
                punctuation = false;
            }
            None => punctuation = true,
        }
    }
    string::from_str(rt, &result)
}

/// The registry key of `original`: the string itself when it is an exact ASCII `str` that
/// [`normalize`] would leave as it is (its cached hash then serves every lookup), otherwise
/// a new normalized string.
fn registry_key(rt: &mut Rt, original: Gc<Str>) -> PyResult<Value> {
    let value = original.value(rt);
    if rt.is_exact(value, BuiltinType::Str)
        && string::is_ascii(original)
        && string::narrow_units(&original)
            .is_some_and(|units| !units.iter().any(|&b| b == b' ' || b.is_ascii_uppercase()))
    {
        return Ok(value);
    }
    string::from_str(rt, &normalize(&original.to_string()))
}

/// `_PyCodec_Lookup` of a validated encoding name.
fn lookup_named(rt: &mut Rt, original: Gc<Str>) -> PyResult<Value> {
    let registry = ensure_encodings(rt)?;
    let name = registry_key(rt, original)?;
    let cache = rt.fields(registry).expect("registry fields").get(CACHE);
    let cache = Gc::<Dict>::downcast(cache).expect("codec cache");
    if let Some(info) = dict::lookup(rt, cache, name)? {
        return Ok(info);
    }
    let functions = field(rt, SEARCH)?;
    let mut index = 0;
    while index < container::len(rt, functions)? {
        let key = int::from_i128(rt, index as i128)?;
        let function = container::getitem(rt, functions, key)?;
        let result = call::call(rt, function, &[name], Value::NONE)?;
        if !result.is_none() {
            let Some(info) = Gc::<Tuple>::downcast(result).filter(|t| tuple::len(*t) == 4) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    "codec search functions must return 4-tuples",
                ));
            };
            let cache = Gc::<Dict>::downcast(field(rt, CACHE)?).expect("codec cache");
            dict::setitem(rt, cache, name, info.value(rt))?;
            return Ok(result);
        }
        index += 1;
    }
    Err(rt.raise(
        Exc::LookupError,
        format_args!("unknown encoding: {}", *original),
    ))
}

fn lookup(rt: &mut Rt, _: Value, encoding: Value) -> PyResult<Value> {
    let encoding = name_text(rt, encoding, "lookup")?;
    lookup_named(rt, encoding)
}

fn register(rt: &mut Rt, _: Value, function: Value) -> PyResult<Value> {
    if !callable(rt, function) {
        return Err(rt.raise(Exc::TypeError, "argument must be callable"));
    }
    ensure_encodings(rt)?;
    let functions = Gc::<list::List>::downcast(field(rt, SEARCH)?).expect("search list");
    list::append(rt, functions, function)?;
    Ok(Value::NONE)
}

fn unregister(rt: &mut Rt, _: Value, function: Value) -> PyResult<Value> {
    ensure_encodings(rt)?;
    let functions = field(rt, SEARCH)?;
    for i in 0..container::len(rt, functions)? {
        let key = int::from_i128(rt, i as i128)?;
        if container::getitem(rt, functions, key)? == function {
            container::delitem(rt, functions, key)?;
            let state = state(rt)?;
            let cache = dict::new(rt)?;
            rt.fields(state)
                .expect("registry fields")
                .set(rt, CACHE, cache);
            break;
        }
    }
    Ok(Value::NONE)
}

fn operation_args(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
) -> PyResult<[Value; 3]> {
    let names = Gc::<Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{function}() takes at most 3 arguments ({} given)",
                args.len()
            ),
        ));
    }
    let mut values = Value::padded::<3>(&args[..positional]);
    for i in 0..keywords {
        let key = tuple::item(names.expect("keyword tuple"), i);
        let key = Gc::<Str>::downcast(key).expect("keyword name");
        let Some(index) = ["obj", "encoding", "errors"]
            .iter()
            .position(|s| string::code_points(key).eq(s.bytes().map(u32::from)))
        else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("{function}() got an unexpected keyword argument '{}'", *key),
            ));
        };
        if !values[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "argument for {function}() given by name ('{}') and position ({})",
                    *key,
                    index + 1
                ),
            ));
        }
        values[index] = args[positional + i];
    }
    if values[0].is_missing() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{function}() missing required argument 'obj' (pos 1)"),
        ));
    }
    for (i, default) in [(1, "utf-8"), (2, "strict")] {
        if values[i].is_missing() {
            values[i] = intern::intern_static(rt, default)?;
        } else {
            let Some(s) = Gc::<Str>::downcast(values[i]) else {
                let parameter = if i == 1 { "encoding" } else { "errors" };
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "{function}() argument '{parameter}' must be str, not {}",
                        argument_type(rt, values[i])
                    ),
                ));
            };
            validate_name(rt, s)?;
        }
    }
    Ok(values)
}

#[derive(Clone, Copy)]
enum Direction {
    Encode,
    Decode,
}

fn apply(
    rt: &mut Rt,
    input: Value,
    encoding: Value,
    errors: Value,
    direction: Direction,
) -> PyResult<Value> {
    let name = Gc::<Str>::downcast(encoding).expect("validated encoding");
    let info = lookup_named(rt, name)?;
    apply_info(rt, info, input, errors, encoding, direction)
}

/// CPython's `_PyErr_FormatNote("%s with '%s' codec failed", …)`: notes the codec on the
/// exception its function raised. A failure to add the note replaces the exception.
fn noted_failure(rt: &mut Rt, encoding: Value, direction: Direction) -> objects::Raised {
    let exception = rt.take_exception();
    let operation = match direction {
        Direction::Encode => "encoding",
        Direction::Decode => "decoding",
    };
    let name = Gc::<Str>::downcast(encoding).map_or_else(String::new, |name| name.to_string());
    let added = (|| {
        let note = string::from_str(rt, &format!("{operation} with '{name}' codec failed"))?;
        let key = intern::intern_static(rt, "add_note")?;
        let add = attribute::getattr(rt, exception, key)?;
        call::call(rt, add, &[note], Value::NONE)
    })();
    match added {
        Ok(_) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

fn encode(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, encoding, errors] = operation_args(rt, "encode", args, names)?;
    apply(rt, input, encoding, errors, Direction::Encode)
}

fn decode(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, encoding, errors] = operation_args(rt, "decode", args, names)?;
    apply(rt, input, encoding, errors, Direction::Decode)
}

fn apply_info(
    rt: &mut Rt,
    info: Value,
    input: Value,
    errors: Value,
    encoding: Value,
    direction: Direction,
) -> PyResult<Value> {
    let info = Gc::<Tuple>::downcast(info).expect("lookup validated codec tuple");
    let slot = match direction {
        Direction::Encode => 0,
        Direction::Decode => 1,
    };
    let function = tuple::item(info, slot);
    let result = call::call(rt, function, &[input, errors], Value::NONE)
        .map_err(|_| noted_failure(rt, encoding, direction))?;
    let Some(result) = Gc::<Tuple>::downcast(result).filter(|t| tuple::len(*t) == 2) else {
        let message = match direction {
            Direction::Encode => "encoder must return a tuple (object, integer)",
            Direction::Decode => "decoder must return a tuple (object,integer)",
        };
        return Err(rt.raise(Exc::TypeError, message));
    };
    Ok(tuple::item(result, 0))
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("register", NativeFn::OneArg(register)),
    MethodDef::method("unregister", NativeFn::OneArg(unregister)),
    MethodDef::method("lookup", NativeFn::OneArg(lookup)),
    MethodDef::method("encode", NativeFn::Keywords(encode)),
    MethodDef::method("decode", NativeFn::Keywords(decode)),
    MethodDef::method(
        "_normalize_encoding",
        NativeFn::Keywords(normalize_encoding),
    ),
];
