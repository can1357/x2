//! Incremental buffering and CPython's packed integer state.

use super::*;
use crate::stdlib::clinic;

fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("class");
    // SAFETY: native constructors execute on their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let decoder = vm
        .registered_type(&DECODER)
        .expect("codec types initialized");
    let (name, direction) = if objects::mro::is_subtype(ty, decoder) {
        ("IncrementalDecoder", Direction::Decode)
    } else {
        ("IncrementalEncoder", Direction::Encode)
    };
    let args = constructor_args(rt, args, names, &["errors"], 0, name)?;
    if !args[0].is_missing() && Gc::<Str>::downcast(args[0]).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{name}() argument 1 must be str, not {}",
                if args[0].is_none() {
                    "None".to_owned()
                } else {
                    rt.type_name(args[0]).to_string()
                }
            ),
        ));
    }
    let codec = attr(rt, class, "codec")?;
    let ty = Gc::<Type>::downcast(class).expect("class");
    let value = instance::new(rt, ty)?;
    set(rt, value, 0, field(rt, codec, 0));
    let errors = policy(rt, &args[..1], 0)?;
    set(rt, value, 1, errors);
    set(rt, value, 2, rt.shared().consts.empty_bytes);
    let state = initial_state(rt, id(rt, value), direction)?;
    set(rt, value, 3, state);
    Ok(value)
}
/// CPython's `__init__` for every multibyte codec object: construction happens in `__new__`,
/// and the slot accepts and ignores any arguments (so `codecs.StreamReader.__init__`, later
/// in a subclass's MRO, never runs and never assigns the read-only `stream`).
pub(super) const fn init(_: &mut Rt, _: Value, _: &[Value], _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}
/// The encoder's `reset`: drops pending input and returns a stateful codec to its initial
/// shift state, discarding the escapes that would announce it.
fn encoder_reset(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = id(rt, value);
    if iso2022::is_stateful(n) {
        let mut state = state_bytes(field(rt, value, 3));
        iso2022::encoder_reset(n, &mut state, &mut Vec::new());
        let state = state_value(rt, state)?;
        set(rt, value, 3, state);
    }
    set(rt, value, 2, rt.shared().consts.empty_bytes);
    Ok(Value::NONE)
}
/// The decoder's (and stream reader's) `reset`: drops pending bytes and, for a stateful
/// codec, returns to the initial shift state.
pub(super) fn decoder_reset(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let n = id(rt, value);
    if iso2022::is_stateful(n) {
        let mut state = state_bytes(field(rt, value, 3));
        iso2022::decoder_reset(n, &mut state);
        let state = state_value(rt, state)?;
        set(rt, value, 3, state);
    }
    set(rt, value, 2, rt.shared().consts.empty_bytes);
    Ok(Value::NONE)
}
pub(super) fn geterrors(rt: &mut Rt, value: Value) -> PyResult<Value> {
    Ok(field(rt, value, 1))
}
pub(super) fn seterrors(rt: &mut Rt, value: Value, input: Option<Value>) -> PyResult<()> {
    let input = input.ok_or_else(|| rt.raise(Exc::AttributeError, "cannot delete attribute"))?;
    if Gc::<Str>::downcast(input).is_none() {
        return Err(rt.raise(Exc::TypeError, "errors must be a string"));
    }
    set(rt, value, 1, input);
    Ok(())
}
pub(super) fn incencode(rt: &mut Rt, value: Value, args: &[Value]) -> PyResult<Value> {
    let text = repr::to_str(rt, args[0])?;
    let text = Gc::<Str>::downcast(text).expect("str");
    let pending = bytes::as_vec(field(rt, value, 2)).expect("pending");
    let mut points: Vec<u32> = std::str::from_utf8(&pending)
        .expect("valid pending UTF8")
        .chars()
        .map(u32::from)
        .collect();
    points.extend(string::code_points(text));
    let input = string::from_code_points(rt, &points)?;
    let errors = Gc::<Str>::downcast(field(rt, value, 1))
        .expect("policy")
        .to_string();
    let mode = if args.len() > 1 && number::truthy(rt, args[1])? {
        Mode::Final
    } else {
        Mode::Incremental
    };
    let n = id(rt, value);
    let (output, count) = if iso2022::is_stateful(n) {
        // The state is committed only on success: CPython restores it when encoding fails.
        let mut state = state_bytes(field(rt, value, 3));
        let (output, count) = encode_stateful(rt, n, input, &mut state, &errors, mode)?;
        let state = state_value(rt, state)?;
        set(rt, value, 3, state);
        (bytes::from_bytes(rt, &output)?, count)
    } else {
        encode_data(rt, n, input, &errors, mode)?
    };
    let mut pending = Vec::new();
    for &cp in &points[count..] {
        let mut buf = [0; 4];
        pending.extend_from_slice(
            char::from_u32(cp)
                .expect("pair start scalar")
                .encode_utf8(&mut buf)
                .as_bytes(),
        );
    }
    let pending = bytes::from_bytes(rt, &pending)?;
    set(rt, value, 2, pending);
    Ok(output)
}
pub(super) fn incdecode(rt: &mut Rt, value: Value, args: &[Value]) -> PyResult<Value> {
    let mut data = bytes::as_vec(field(rt, value, 2)).expect("pending");
    data.extend(buffer::to_vec(rt, args[0])?);
    let errors = Gc::<Str>::downcast(field(rt, value, 1))
        .expect("policy")
        .to_string();
    let mode = if args.len() > 1 && number::truthy(rt, args[1])? {
        Mode::Final
    } else {
        Mode::Incremental
    };
    let n = id(rt, value);
    let (output, count) = if iso2022::is_stateful(n) {
        // Unlike the encoder, CPython keeps the decoder's state changes when decoding fails.
        let mut state = state_bytes(field(rt, value, 3));
        let result = decode_stateful(rt, n, &data, &mut state, &errors, mode);
        let state = state_value(rt, state)?;
        set(rt, value, 3, state);
        let (points, count) = result?;
        (string::from_code_points(rt, &points)?, count)
    } else {
        decode_data(rt, n, &data, &errors, mode)?
    };
    if data.len() - count > MAX_PENDING {
        let input = bytes::from_bytes(rt, &data)?;
        let exc = exception(
            rt,
            n,
            Direction::Decode,
            input,
            0,
            data.len(),
            "pending buffer overflow",
        )?;
        return Err(rt.raise_value(exc));
    }
    let pending = bytes::from_bytes(rt, &data[count..])?;
    set(rt, value, 2, pending);
    Ok(output)
}
static ENCODE_SIGNATURE: clinic::Signature = clinic::Signature {
    name: "encode",
    qualified: "encode",
    params: &["input", "final"],
    positional_only: 0,
    positional: 2,
    required: 1,
};
static DECODE_SIGNATURE: clinic::Signature = clinic::Signature {
    name: "decode",
    qualified: "decode",
    params: &["input", "final"],
    positional_only: 0,
    positional: 2,
    required: 1,
};
/// `MultibyteIncrementalEncoder.encode(input, final=False)`.
fn encode_method(rt: &mut Rt, value: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, last] = clinic::bind(rt, &ENCODE_SIGNATURE, args, names)?;
    if last.is_missing() {
        incencode(rt, value, &[input])
    } else {
        incencode(rt, value, &[input, last])
    }
}
/// `MultibyteIncrementalDecoder.decode(input, final=False)`.
fn decode_method(rt: &mut Rt, value: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [input, last] = clinic::bind(rt, &DECODE_SIGNATURE, args, names)?;
    if last.is_missing() {
        incdecode(rt, value, &[input])
    } else {
        incdecode(rt, value, &[input, last])
    }
}
/// CPython's `MAXDECPENDING`: the most undecoded bytes a decoder carries between calls.
const MAX_PENDING: usize = 8;
fn getstate(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let pending = field(rt, value, 2);
    let state = field(rt, value, 3);
    tuple::from_slice(rt, &[pending, state])
}
fn setstate(rt: &mut Rt, value: Value, state: Value) -> PyResult<Value> {
    let Some(state) = Gc::<tuple::Tuple>::downcast(state) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "setstate() argument must be tuple, not {}",
                rt.type_name(state)
            ),
        ));
    };
    // `PyArg_ParseTuple(state, "SO!;setstate(): illegal state argument", …, &PyLong_Type)`.
    let illegal = |rt: &mut Rt| rt.raise(Exc::TypeError, "setstate(): illegal state argument");
    if tuple::len(state) != 2 {
        return Err(illegal(rt));
    }
    let pending = tuple::item(state, 0);
    let integer = tuple::item(state, 1);
    if Gc::<bytes::Bytes>::downcast(pending).is_none()
        || !rt.has_type_flags(integer, TypeFlags::INT_SUBCLASS)
    {
        return Err(illegal(rt));
    }
    unsigned(rt, integer)?;
    if int::radix_text(integer, 16).len() > 16 {
        return Err(rt.raise(Exc::OverflowError, "int too big to convert"));
    }
    let size = bytes::len(pending).expect("bytes");
    if size > MAX_PENDING {
        let n = id(rt, value);
        let exc = exception(
            rt,
            n,
            Direction::Decode,
            pending,
            0,
            size,
            "pending buffer too large",
        )?;
        return Err(rt.raise_value(exc));
    }
    let integer = low_state(rt, integer)?;
    set(rt, value, 2, pending);
    set(rt, value, 3, integer);
    Ok(Value::NONE)
}
fn unsigned(rt: &mut Rt, value: Value) -> PyResult<()> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "setstate() argument must be int, not {}",
                rt.type_name(value)
            ),
        ));
    }
    if int::is_negative(value) {
        return Err(rt.raise(Exc::OverflowError, "can't convert negative int to unsigned"));
    }
    Ok(())
}
fn estate(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let pending = bytes::as_vec(field(rt, value, 2)).expect("pending");
    let state = field(rt, value, 3);
    let shift = int::from_i64(rt, (8 + 8 * pending.len()) as i64)?;
    let high = number::binary_op(rt, objects::BinOp::LShift, state, shift)?;
    let mut low = pending.len() as i128;
    for (i, &b) in pending.iter().enumerate() {
        low |= i128::from(b) << (8 * (i + 1));
    }
    let low = int::from_i128(rt, low)?;
    number::binary_op(rt, objects::BinOp::Or, high, low)
}
fn eset(rt: &mut Rt, value: Value, state: Value) -> PyResult<Value> {
    unsigned(rt, state)?;
    if int::radix_text(state, 16).len() > 34 {
        return Err(rt.raise(Exc::OverflowError, "int too big to convert"));
    }
    let mask = Value::int(255).expect("mask");
    let count = number::binary_op(rt, objects::BinOp::And, state, mask)?.as_int() as usize;
    if count > 8 {
        return Err(rt.raise(Exc::UnicodeError, "pending buffer too large"));
    }
    let mut pending = Vec::new();
    let mut rest = state;
    for i in 0..=count {
        let shift = Value::int(8).expect("shift");
        if i != 0 {
            pending.push(number::binary_op(rt, objects::BinOp::And, rest, mask)?.as_int() as u8);
        }
        rest = number::binary_op(rt, objects::BinOp::RShift, rest, shift)?;
    }
    let utf8 = intern::intern_static(rt, "utf-8")?;
    bytes::decode_builtin(rt, &pending, utf8, Value::MISSING)?;
    let pending = bytes::from_bytes(rt, &pending)?;
    let rest = low_state(rt, rest)?;
    set(rt, value, 2, pending);
    set(rt, value, 3, rest);
    Ok(Value::NONE)
}

pub(super) static ENC_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::method("encode", NativeFn::Keywords(encode_method)),
    MethodDef::method("reset", NativeFn::NoArgs(encoder_reset)),
    MethodDef::method("getstate", NativeFn::NoArgs(estate)),
    MethodDef::method("setstate", NativeFn::OneArg(eset)),
    MethodDef::getset("errors", geterrors, seterrors),
];
pub(super) static DEC_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::method("decode", NativeFn::Keywords(decode_method)),
    MethodDef::method("reset", NativeFn::NoArgs(decoder_reset)),
    MethodDef::method("getstate", NativeFn::NoArgs(getstate)),
    MethodDef::method("setstate", NativeFn::OneArg(setstate)),
    MethodDef::getset("errors", geterrors, seterrors),
];
