//! CJK codecs: stateless ones with independently generated encode/decode mappings, and the
//! stateful ISO-2022 family and HZ built on those tables (see `cjk/iso2022.rs`).
//!
//! Regenerate using the pinned CPython 3.14.6:
//! `python3.14 crates/builtins/generate_cjk.py`. The checked-in manifest records
//! SHA-256 mapping digests and binary sizes.

use crate::module;
use abi::Value;
use objects::string::Str;
use objects::{
    BinOp, BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Slot, Type, TypeFlags,
    attribute, buffer, bytes, call, container, instance, int, intern, number, repr, string, tuple,
    typeops,
};
use vm::{TypeKey, VmThread};

/// Identity of native codecs.
pub static CODEC: TypeKey = TypeKey::new("_multibytecodec.MultibyteCodec");
/// Identity of incremental encoders.
pub static ENCODER: TypeKey = TypeKey::new("_multibytecodec.MultibyteIncrementalEncoder");
/// Identity of incremental decoders.
pub static DECODER: TypeKey = TypeKey::new("_multibytecodec.MultibyteIncrementalDecoder");
/// Identity of stream readers.
pub static READER: TypeKey = TypeKey::new("_multibytecodec.MultibyteStreamReader");
/// Identity of stream writers.
pub static WRITER: TypeKey = TypeKey::new("_multibytecodec.MultibyteStreamWriter");
mod iso2022;
mod state;
mod stream;
use iso2022::Stop;
use state::{DEC_METHODS, ENC_METHODS};
/// Codec names; `MAPS` holds the tables of the stateless ones, `iso2022::FIRST` onwards are stateful.
const NAMES: &[&str] = &[
    "shift_jis",
    "cp932",
    "euc_jp",
    "shift_jis_2004",
    "euc_jis_2004",
    "euc_jisx0213",
    "shift_jisx0213",
    "euc_kr",
    "cp949",
    "johab",
    "gb2312",
    "gbk",
    "gb18030",
    "big5",
    "cp950",
    "big5hkscs",
    "iso2022_kr",
    "iso2022_jp",
    "iso2022_jp_1",
    "iso2022_jp_2",
    "iso2022_jp_2004",
    "iso2022_jp_3",
    "iso2022_jp_ext",
    "hz",
];
const ILLEGAL: &str = "illegal multibyte sequence";
const INCOMPLETE: &str = "incomplete multibyte sequence";
const MAPS: &[&[u8]] = &[
    include_bytes!("cjk/tables/shift_jis.bin"),
    include_bytes!("cjk/tables/cp932.bin"),
    include_bytes!("cjk/tables/euc_jp.bin"),
    include_bytes!("cjk/tables/shift_jis_2004.bin"),
    include_bytes!("cjk/tables/euc_jis_2004.bin"),
    include_bytes!("cjk/tables/euc_jisx0213.bin"),
    include_bytes!("cjk/tables/shift_jisx0213.bin"),
    include_bytes!("cjk/tables/euc_kr.bin"),
    include_bytes!("cjk/tables/cp949.bin"),
    include_bytes!("cjk/tables/johab.bin"),
    include_bytes!("cjk/tables/gb2312.bin"),
    include_bytes!("cjk/tables/gbk.bin"),
    include_bytes!("cjk/tables/gb18030.bin"),
    include_bytes!("cjk/tables/big5.bin"),
    include_bytes!("cjk/tables/cp950.bin"),
    include_bytes!("cjk/tables/big5hkscs.bin"),
];

fn field(rt: &Rt, value: Value, index: usize) -> Value {
    rt.fields(value).expect("codec fields").get(index)
}
fn set(rt: &Rt, value: Value, index: usize, item: Value) {
    rt.fields(value).expect("codec fields").set(rt, index, item);
}
fn id(rt: &Rt, value: Value) -> usize {
    field(rt, value, 0).as_int() as usize
}
fn attr(rt: &mut Rt, value: Value, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr(rt, value, name)
}

mod mapping;
#[cfg(test)]
mod repertoire;

fn codec(rt: &mut Rt, index: usize) -> PyResult<Value> {
    // SAFETY: native callbacks receive the interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm.registered_type(&CODEC).expect("codec types initialized");
    let value = instance::new(&mut vm.rt, ty)?;
    set(
        &vm.rt,
        value,
        0,
        Value::int(index as i64).expect("codec index"),
    );
    Ok(value)
}
fn pair(rt: &mut Rt, value: Value, count: usize) -> PyResult<Value> {
    let count = int::from_i64(rt, count as i64)?;
    tuple::from_slice(rt, &[value, count])
}
#[derive(Clone, Copy)]
enum Direction {
    Encode,
    Decode,
}

fn exception(
    rt: &mut Rt,
    index: usize,
    direction: Direction,
    input: Value,
    start: usize,
    end: usize,
    reason: &str,
) -> PyResult<Value> {
    let encoding = string::from_str(rt, NAMES[index])?;
    let start = int::from_i64(rt, start as i64)?;
    let end = int::from_i64(rt, end as i64)?;
    let reason = string::from_str(rt, reason)?;
    let class = match direction {
        Direction::Encode => BuiltinType::UnicodeEncodeError,
        Direction::Decode => BuiltinType::UnicodeDecodeError,
    };
    typeops::call_type(
        rt,
        rt.ty(class),
        &[encoding, input, start, end, reason],
        Value::NONE,
    )
}

/// What an error handler returned, checked as `multibytecodec_encerror`/`_decerror` check it:
/// the replacement (str, or bytes when encoding) and the new position, an int that
/// [`new_position`] converts only after the caller has written the replacement.
struct Resolved {
    replacement: Value,
    position: Value,
}

/// Builds the codec error for `input[start..end]` and resolves it through `policy` as the
/// multibyte codecs do: `strict` raises it, any other name calls the registered handler.
fn error(
    rt: &mut Rt,
    index: usize,
    direction: Direction,
    input: Value,
    start: usize,
    end: usize,
    reason: &str,
    policy: &str,
) -> PyResult<Resolved> {
    let exception = exception(rt, index, direction, input, start, end, reason)?;
    if policy == "strict" {
        return Err(rt.raise_value(exception));
    }
    let handler = super::codecs::lookup_error(rt, policy)?;
    let result = call::call(rt, handler, &[exception], Value::NONE)?;
    let message = match direction {
        Direction::Encode => "encoding error handler must return (str, int) tuple",
        Direction::Decode => "decoding error handler must return (str, int) tuple",
    };
    let Some(result) = Gc::<tuple::Tuple>::downcast(result).filter(|t| tuple::len(*t) == 2)
    else {
        return Err(rt.raise(Exc::TypeError, message));
    };
    let replacement = tuple::item(result, 0);
    let position = tuple::item(result, 1);
    let valid_replacement = Gc::<Str>::downcast(replacement).is_some()
        || (matches!(direction, Direction::Encode)
            && Gc::<bytes::Bytes>::downcast(replacement).is_some());
    if !valid_replacement || !rt.has_type_flags(position, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, message));
    }
    Ok(Resolved {
        replacement,
        position,
    })
}

/// The position an error handler returned, as an index into the `length` units of the
/// codec's input: `PyLong_AsSsize_t`, a negative value counted from the end, and an overflow
/// read as -1; outside `0..=length` it is `IndexError: position N from error handler out of
/// bounds`.
fn new_position(rt: &mut Rt, position: Value, length: usize) -> PyResult<usize> {
    let raw = match number::index_isize(rt, position, Some(Exc::OverflowError)) {
        Ok(value) if value < 0 => value.saturating_add_unsigned(length),
        Ok(value) => value,
        Err(_) => {
            rt.clear_exception();
            -1
        }
    };
    match usize::try_from(raw) {
        Ok(position) if position <= length => Ok(position),
        _ => Err(rt.raise(
            Exc::IndexError,
            format_args!("position {raw} from error handler out of bounds"),
        )),
    }
}

fn policy(rt: &mut Rt, args: &[Value], index: usize) -> PyResult<Value> {
    let value = args.get(index).copied().unwrap_or(Value::MISSING);
    if value.is_missing() || value.is_none() {
        return intern::intern_static(rt, "strict");
    }
    if Gc::<Str>::downcast(value).is_some() {
        return Ok(value);
    }
    Err(rt.raise(Exc::TypeError, "errors must be a string"))
}

fn constructor_args(
    rt: &mut Rt,
    args: &[Value],
    names: Value,
    parameters: &[&str],
    required: usize,
    function: &str,
) -> PyResult<[Value; 2]> {
    let names = Gc::<tuple::Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > parameters.len() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{function}() takes at most {} arguments ({} given)",
                parameters.len(),
                args.len()
            ),
        ));
    }
    let mut output = Value::padded::<2>(&args[..positional]);
    for i in 0..keywords {
        let name = tuple::item(names.expect("keywords"), i);
        let name = Gc::<Str>::downcast(name).expect("keyword str").to_string();
        let Some(index) = parameters.iter().position(|p| *p == name) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("'{name}' is an invalid keyword argument for {function}()"),
            ));
        };
        if !output[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "argument for {function}() given by name ('{name}') and position ({})",
                    index + 1
                ),
            ));
        }
        output[index] = args[positional + i];
    }
    for i in 0..required {
        if output[i].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{function}() missing required argument '{}' (pos {})",
                    parameters[i],
                    i + 1
                ),
            ));
        }
    }
    Ok(output)
}

#[derive(Clone, Copy)]
enum Mode {
    Final,
    Incremental,
}

fn append(output: &mut Vec<u8>, data: &[u8], rt: &mut Rt) -> PyResult<()> {
    output
        .try_reserve(data.len())
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    output.extend_from_slice(data);
    Ok(())
}

fn encode_data(
    rt: &mut Rt,
    n: usize,
    input: Value,
    policy: &str,
    mode: Mode,
) -> PyResult<(Value, usize)> {
    let text = Gc::<Str>::downcast(input).expect("converted string");
    let mut output = Vec::new();
    let mut i = 0;
    while i < string::len(text) {
        let cp = string::code_point_at(text, i);
        if i + 1 == string::len(text)
            && matches!(mode, Mode::Incremental)
            && mapping::pair(n, cp, None).is_some()
        {
            break;
        }
        let paired = if i + 1 < string::len(text) {
            mapping::pair(n, cp, Some(string::code_point_at(text, i + 1)))
        } else {
            None
        };
        if let Some(encoded) = paired {
            append(&mut output, encoded.as_slice(), rt)?;
            i += 2;
        } else if let Some(encoded) = mapping::encode(n, cp) {
            append(&mut output, encoded.as_slice(), rt)?;
            i += 1;
        } else {
            let resolved = error(rt, n, Direction::Encode, input, i, i + 1, ILLEGAL, policy)?;
            // A str replacement is encoded strictly on its own (its errors name it).
            let replacement = match Gc::<bytes::Bytes>::downcast(resolved.replacement) {
                Some(b) => b,
                None => {
                    let (encoded, _) =
                        encode_data(rt, n, resolved.replacement, "strict", Mode::Final)?;
                    Gc::<bytes::Bytes>::downcast(encoded).expect("encoder output is bytes")
                }
            };
            append(&mut output, bytes::as_bytes(&replacement), rt)?;
            i = new_position(rt, resolved.position, string::len(text))?;
        }
    }
    Ok((bytes::from_bytes(rt, &output)?, i))
}

fn encode(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let input = repr::to_str(rt, args[0])?;
    let policy = policy(rt, args, 1)?;
    let policy = Gc::<Str>::downcast(policy).expect("policy").to_string();
    let n = id(rt, this);
    let (output, count) = if iso2022::is_stateful(n) {
        let mut state = iso2022::encoder_init(n);
        let (output, count) = encode_stateful(rt, n, input, &mut state, &policy, Mode::Final)?;
        (bytes::from_bytes(rt, &output)?, count)
    } else {
        encode_data(rt, n, input, &policy, Mode::Final)?
    };
    pair(rt, output, count)
}

fn decode(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let data = buffer::to_vec(rt, args[0])?;
    let policy = policy(rt, args, 1)?;
    let policy = Gc::<Str>::downcast(policy).expect("policy").to_string();
    let n = id(rt, this);
    let (output, count) = if iso2022::is_stateful(n) {
        let mut state = iso2022::decoder_init(n);
        let (output, count) = decode_stateful(rt, n, &data, &mut state, &policy, Mode::Final)?;
        (string::from_code_points(rt, &output)?, count)
    } else {
        decode_data(rt, n, &data, &policy, Mode::Final)?
    };
    pair(rt, output, count)
}

/// Packs state bytes as the little-endian integer CPython's `getstate` exposes.
fn state_value(rt: &mut Rt, state: iso2022::State) -> PyResult<Value> {
    int::from_i128(rt, i128::from(u64::from_le_bytes(state)))
}

/// The state bytes of a packed state; objects store it masked by [`low_state`].
fn state_bytes(value: Value) -> iso2022::State {
    let digits = int::radix_text(value, 16);
    let low = &digits[digits.len().saturating_sub(16)..];
    u64::from_str_radix(low, 16)
        .expect("hexadecimal digits")
        .to_le_bytes()
}

/// The low 64 bits of a non-negative integer as an exact `int`: CPython keeps eight state bytes.
fn low_state(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let mask = int::from_i128(rt, i128::from(u64::MAX))?;
    number::binary_op(rt, BinOp::And, value, mask)
}

/// The packed state a new encoder (`Encode`) or decoder (`Decode`) object starts from.
fn initial_state(rt: &mut Rt, n: usize, direction: Direction) -> PyResult<Value> {
    if !iso2022::is_stateful(n) {
        return Ok(Value::int(0).expect("zero"));
    }
    let state = match direction {
        Direction::Encode => iso2022::encoder_init(n),
        Direction::Decode => iso2022::decoder_init(n),
    };
    state_value(rt, state)
}

fn internal_error(rt: &mut Rt) -> Raised {
    rt.raise(Exc::RuntimeError, "internal codec error")
}

/// CPython's `multibytecodec_encode` for a stateful codec: encodes the str `input` from
/// `state`, resolving errors through `policy`, and in `Final` mode returns the encoder to
/// its initial shift state. Returns the bytes and how many characters were consumed.
fn encode_stateful(
    rt: &mut Rt,
    n: usize,
    input: Value,
    state: &mut iso2022::State,
    policy: &str,
    mode: Mode,
) -> PyResult<(Vec<u8>, usize)> {
    let (mut output, count) = encode_run(rt, n, input, state, policy, mode)?;
    if matches!(mode, Mode::Final) {
        iso2022::encoder_reset(n, state, &mut output);
    }
    Ok((output, count))
}

/// [`encode_stateful`] without the final reset; error replacements are encoded this way.
fn encode_run(
    rt: &mut Rt,
    n: usize,
    input: Value,
    state: &mut iso2022::State,
    policy: &str,
    mode: Mode,
) -> PyResult<(Vec<u8>, usize)> {
    let text = Gc::<Str>::downcast(input).expect("converted string");
    let points: Vec<u32> = string::code_points(text).collect();
    let mut output = Vec::new();
    let mut pos = 0;
    while pos < points.len() {
        let size = match iso2022::encode(n, state, &points, &mut pos, &mut output, mode) {
            // Encoders only stop short on a pending pair in incremental mode.
            Ok(()) | Err(Stop::Incomplete) => break,
            Err(Stop::Invalid(size)) => size,
            Err(Stop::Internal) => return Err(internal_error(rt)),
        };
        match policy {
            "ignore" => pos += size,
            "replace" => {
                let mut at = 0;
                if iso2022::encode(
                    n,
                    state,
                    &[u32::from(b'?')],
                    &mut at,
                    &mut output,
                    Mode::Incremental,
                )
                .is_err()
                {
                    output.push(b'?');
                }
                pos += size;
            }
            _ => {
                let resolved = error(
                    rt,
                    n,
                    Direction::Encode,
                    input,
                    pos,
                    pos + size,
                    ILLEGAL,
                    policy,
                )?;
                if let Some(b) = Gc::<bytes::Bytes>::downcast(resolved.replacement) {
                    append(&mut output, bytes::as_bytes(&b), rt)?;
                } else {
                    let (encoded, _) =
                        encode_run(rt, n, resolved.replacement, state, "strict", Mode::Final)?;
                    append(&mut output, &encoded, rt)?;
                }
                pos = new_position(rt, resolved.position, points.len())?;
            }
        }
    }
    Ok((output, pos))
}

/// CPython's stateful decode loop: decodes `data` from `state`, resolving errors through
/// `policy`. `Final` mode reports a trailing incomplete sequence; otherwise it stays
/// unconsumed. Returns the code points and how many bytes were consumed.
fn decode_stateful(
    rt: &mut Rt,
    n: usize,
    data: &[u8],
    state: &mut iso2022::State,
    policy: &str,
    mode: Mode,
) -> PyResult<(Vec<u32>, usize)> {
    let mut input = None;
    let mut output = Vec::new();
    let mut pos = 0;
    loop {
        let (size, reason) = match iso2022::decode(n, state, data, &mut pos, &mut output) {
            Ok(()) => break,
            Err(Stop::Incomplete) if matches!(mode, Mode::Incremental) => break,
            Err(Stop::Incomplete) => (data.len() - pos, INCOMPLETE),
            Err(Stop::Invalid(size)) => (size, ILLEGAL),
            Err(Stop::Internal) => return Err(internal_error(rt)),
        };
        match policy {
            "ignore" => pos += size,
            "replace" => {
                output.push(0xfffd);
                pos += size;
            }
            _ => {
                if input.is_none() {
                    input = Some(bytes::from_bytes(rt, data)?);
                }
                let input = input.expect("decode input created");
                let resolved = error(
                    rt,
                    n,
                    Direction::Decode,
                    input,
                    pos,
                    pos + size,
                    reason,
                    policy,
                )?;
                output.extend(string::code_points(
                    Gc::<Str>::downcast(resolved.replacement).expect("validated replacement"),
                ));
                pos = new_position(rt, resolved.position, data.len())?;
            }
        }
    }
    Ok((output, pos))
}

fn expected(n: usize, data: &[u8]) -> usize {
    let first = data[0];
    if n == 12 && (129..=254).contains(&first) && data.get(1).is_some_and(u8::is_ascii_digit) {
        return 4;
    }
    if (2..=5).contains(&n) && first == 143 {
        return 3;
    }
    if n == 7 && data.starts_with(&[164, 212]) {
        return 8;
    }
    if n == 2 && first == 142 {
        return 2;
    }
    // CPython's decoders ask for a second byte (`REQUIRE_INBUF(2)`) before they judge the
    // first, so an unmapped byte at the end is incomplete, not illegal: every byte from 0x80
    // on, except where Shift-JIS reads single bytes (`shift_jis`'s leads end at 0xea).
    let lead = match n {
        0 => (0x81..=0x9f).contains(&first) || (0xe0..=0xea).contains(&first),
        1 | 3 | 6 => (0x81..=0x9f).contains(&first) || (0xe0..=0xfc).contains(&first),
        _ => first >= 0x80,
    };
    if lead { 2 } else { 1 }
}

fn decode_data(
    rt: &mut Rt,
    n: usize,
    data: &[u8],
    policy: &str,
    mode: Mode,
) -> PyResult<(Value, usize)> {
    let input = bytes::from_bytes(rt, data)?;
    let mut output = Vec::new();
    let mut i = 0;
    while i < data.len() {
        let mut found = None;
        for width in 1..=data.len().saturating_sub(i).min(8) {
            if let Some(points) = mapping::decode(n, &data[i..i + width]) {
                found = Some((points, width));
                break;
            }
        }
        if let Some(((points, count), width)) = found {
            output.extend_from_slice(&points[..count]);
            i += width;
            continue;
        }
        let needed = expected(n, &data[i..]);
        let incomplete = needed > data.len() - i;
        if incomplete && matches!(mode, Mode::Incremental) {
            break;
        }
        let reason = if incomplete { INCOMPLETE } else { ILLEGAL };
        let end = if incomplete { data.len() } else { i + 1 };
        let resolved = error(rt, n, Direction::Decode, input, i, end, reason, policy)?;
        output.extend(string::code_points(
            Gc::<Str>::downcast(resolved.replacement).expect("validated replacement"),
        ));
        i = new_position(rt, resolved.position, data.len())?;
    }
    Ok((string::from_code_points(rt, &output)?, i))
}

fn getcodec(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let Some(name) = Gc::<Str>::downcast(name) else {
        return Err(rt.raise(Exc::TypeError, "encoding name must be a string."));
    };
    let name = name.to_string();
    let group = attr(rt, this, "__name__")?;
    let group = Gc::<Str>::downcast(group).expect("module name").to_string();
    let indices: &[usize] = match group.as_str() {
        "_codecs_jp" => &[0, 1, 2, 3, 4, 5, 6],
        "_codecs_kr" => &[7, 8, 9],
        "_codecs_cn" => &[10, 11, 12, iso2022::HZ],
        "_codecs_tw" => &[13, 14],
        "_codecs_hk" => &[15],
        "_codecs_iso2022" => &[16, 17, 18, 19, 20, 21, 22],
        _ => &[],
    };
    if let Some(&index) = indices.iter().find(|index| NAMES[**index] == name) {
        codec(rt, index)
    } else {
        Err(rt.raise(Exc::LookupError, "no such codec is supported."))
    }
}

/// Initializes Japanese codecs.
pub fn init_jp(vm: &mut VmThread) -> PyResult<Value> {
    group(vm, "_codecs_jp")
}
/// Initializes Korean codecs.
pub fn init_kr(vm: &mut VmThread) -> PyResult<Value> {
    group(vm, "_codecs_kr")
}
/// Initializes Chinese codecs.
pub fn init_cn(vm: &mut VmThread) -> PyResult<Value> {
    group(vm, "_codecs_cn")
}
/// Initializes Taiwanese codecs.
pub fn init_tw(vm: &mut VmThread) -> PyResult<Value> {
    group(vm, "_codecs_tw")
}
/// Initializes Hong Kong codecs.
pub fn init_hk(vm: &mut VmThread) -> PyResult<Value> {
    group(vm, "_codecs_hk")
}
/// Initializes the ISO-2022 codecs.
pub fn init_iso2022(vm: &mut VmThread) -> PyResult<Value> {
    group(vm, "_codecs_iso2022")
}

fn group(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    if vm.registered_type(&CODEC).is_none() {
        init(vm)?;
    }
    let module = module::new(vm, name)?;
    module::native(&mut vm.rt, module, &GET)?;
    Ok(module)
}

/// Initializes the shared multibyte types.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = module::new(vm, "_multibytecodec")?;
    for (key, name, methods) in [
        (&CODEC, "MultibyteCodec", CODEC_METHODS),
        (&ENCODER, "MultibyteIncrementalEncoder", ENC_METHODS),
        (&DECODER, "MultibyteIncrementalDecoder", DEC_METHODS),
        (&READER, "MultibyteStreamReader", stream::R),
        (&WRITER, "MultibyteStreamWriter", stream::W),
    ] {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "_multibytecodec",
                doc: None,
                layout: instance::layout(5),
                flags: if core::ptr::eq(key, &CODEC) {
                    TypeFlags::NONE
                } else {
                    TypeFlags::BASE_TYPE
                },
                methods,
            },
            &[],
        )?;
        vm.register_type(key, ty);
        if !core::ptr::eq(key, &CODEC) {
            module::add(vm, module, name, ty.value(&vm.rt))?;
        }
    }
    module::native(&mut vm.rt, module, &CREATE)?;
    Ok(module)
}

fn codec_new(rt: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Err(rt.raise(
        Exc::TypeError,
        "cannot create '_multibytecodec.MultibyteCodec' instances",
    ))
}

fn create_codec(rt: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    // This entry only accepts CPython's private native codec-definition capsule.
    // The Rust codec sets construct their registered codec objects directly.
    Err(rt.raise(Exc::ValueError, "argument type invalid"))
}
static CREATE: MethodDef = MethodDef::method("__create_codec", NativeFn::OneArg(create_codec));
static GET: MethodDef = MethodDef::method("getcodec", NativeFn::OneArg(getcodec));
static CODEC_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(codec_new)),
    MethodDef::method(
        "encode",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: encode,
        },
    ),
    MethodDef::method(
        "decode",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: decode,
        },
    ),
];
