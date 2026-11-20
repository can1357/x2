//! Stream adapters share the incremental byte buffer.

use super::*;

fn new(rt: &mut Rt, class: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(class).expect("class");
    // SAFETY: native constructors execute on their interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let reader = vm
        .registered_type(&READER)
        .expect("codec types initialized");
    let (name, direction) = if objects::mro::is_subtype(ty, reader) {
        ("StreamReader", Direction::Decode)
    } else {
        ("StreamWriter", Direction::Encode)
    };
    let args = constructor_args(rt, args, names, &["stream", "errors"], 1, name)?;
    if !args[1].is_missing() && Gc::<Str>::downcast(args[1]).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{name}() argument 2 must be str, not {}",
                if args[1].is_none() {
                    "None".to_owned()
                } else {
                    rt.type_name(args[1]).to_string()
                }
            ),
        ));
    }
    let codec = attr(rt, class, "codec")?;
    let ty = Gc::<Type>::downcast(class).expect("class");
    let value = instance::new(rt, ty)?;
    set(rt, value, 0, field(rt, codec, 0));
    let errors = policy(rt, &args, 1)?;
    set(rt, value, 1, errors);
    set(rt, value, 2, rt.shared().consts.empty_bytes);
    let state = initial_state(rt, id(rt, value), direction)?;
    set(rt, value, 3, state);
    set(rt, value, 4, args[0]);
    Ok(value)
}
fn stream(rt: &mut Rt, value: Value) -> PyResult<Value> {
    Ok(field(rt, value, 4))
}
/// `stream` is a read-only member in CPython.
fn readonly(rt: &mut Rt, _: Value, _: Option<Value>) -> PyResult<()> {
    Err(rt.raise(Exc::AttributeError, "readonly attribute"))
}
/// The size argument of `read`/`readline`/`readlines`: absent or `None` is -1, an int is
/// itself, anything else is CPython's `arg 1 must be an integer`.
fn size_argument(rt: &mut Rt, args: &[Value]) -> PyResult<isize> {
    match args.first() {
        None => Ok(-1),
        Some(size) if size.is_none() => Ok(-1),
        Some(&size) if size.is_int() || rt.has_type_flags(size, TypeFlags::INT_SUBCLASS) => {
            number::index_isize(rt, size, Some(Exc::OverflowError))
        }
        Some(_) => Err(rt.raise(Exc::TypeError, "arg 1 must be an integer")),
    }
}
fn read_method(rt: &mut Rt, value: Value, args: &[Value], method: &'static str) -> PyResult<Value> {
    let mut size = size_argument(rt, args)?;
    if size == 0 {
        return Ok(rt.shared().consts.empty_str);
    }
    let stream = field(rt, value, 4);
    let function = attr(rt, stream, method)?;
    let mut output = Vec::new();
    // CPython's `mbstreamreader_iread`: without a size the one call is the end of input; with
    // one, read again a byte at a time until something decodes or the stream is exhausted.
    loop {
        let sized = if size < 0 {
            None
        } else {
            Some(int::from_i64(rt, size as i64)?)
        };
        let data = call::call(rt, function, sized.as_slice(), Value::NONE)?;
        if !rt.has_type_flags(data, TypeFlags::BYTES_SUBCLASS) {
            let type_name = rt.type_name(data).to_string();
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("stream function returned a non-bytes object ({type_name})"),
            ));
        }
        let end_of_file = buffer::with_bytes(rt, data, |b| b.is_empty())?;
        let final_chunk = end_of_file || size < 0;
        let result = state::incdecode(rt, value, &[data, Value::from_bool(final_chunk)])?;
        let text = Gc::<Str>::downcast(result).expect("decoded text");
        output.extend(string::code_points(text));
        if final_chunk || !output.is_empty() {
            break;
        }
        size = 1;
    }
    string::from_code_points(rt, &output)
}
fn read(rt: &mut Rt, value: Value, args: &[Value]) -> PyResult<Value> {
    read_method(rt, value, args, "read")
}
fn line(rt: &mut Rt, value: Value, args: &[Value]) -> PyResult<Value> {
    read_method(rt, value, args, "readline")
}
fn lines(rt: &mut Rt, value: Value, args: &[Value]) -> PyResult<Value> {
    let result = read(rt, value, args)?;
    let function = attr(rt, result, "splitlines")?;
    call::call(rt, function, &[Value::TRUE], Value::NONE)
}
fn write(rt: &mut Rt, value: Value, input: Value) -> PyResult<Value> {
    let result = state::incencode(rt, value, &[input])?;
    let stream = field(rt, value, 4);
    let function = attr(rt, stream, "write")?;
    call::call(rt, function, &[result], Value::NONE)?;
    Ok(Value::NONE)
}
fn writes(rt: &mut Rt, value: Value, input: Value) -> PyResult<Value> {
    // CPython's PySequence_Check: a `__getitem__` that is not a mapping's.
    let sequence = !rt.has_type_flags(input, TypeFlags::DICT_SUBCLASS)
        && !rt.is_exact(input, BuiltinType::MappingProxy)
        && rt.type_of(input).slot(Slot::GetItem).is_some();
    if !sequence {
        return Err(rt.raise(Exc::TypeError, "arg must be a sequence object"));
    }
    let iterator = container::iter(rt, input)?;
    while let Some(input) = container::next(rt, iterator)? {
        write(rt, value, input)?;
    }
    Ok(Value::NONE)
}
/// CPython 3.14.6 flushes (and resets the shift state) only when characters are pending;
/// otherwise `reset` writes nothing and leaves the state alone.
fn reset_writer(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if bytes::len(field(rt, value, 2)).expect("pending") == 0 {
        return Ok(Value::NONE);
    }
    let empty = rt.shared().consts.empty_str;
    let result = state::incencode(rt, value, &[empty, Value::TRUE])?;
    if bytes::len(result).expect("encoder bytes") != 0 {
        let stream = field(rt, value, 4);
        let function = attr(rt, stream, "write")?;
        call::call(rt, function, &[result], Value::NONE)?;
    }
    Ok(Value::NONE)
}

pub(super) static R: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method(
        "read",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: read,
        },
    ),
    MethodDef::method(
        "readline",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: line,
        },
    ),
    MethodDef::method(
        "readlines",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: lines,
        },
    ),
    MethodDef::method("__init__", NativeFn::Keywords(state::init)),
    MethodDef::method("reset", NativeFn::NoArgs(state::decoder_reset)),
    MethodDef::getset("stream", stream, readonly),
    MethodDef::getset("errors", state::geterrors, state::seterrors),
];
pub(super) static W: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("write", NativeFn::OneArg(write)),
    MethodDef::method("writelines", NativeFn::OneArg(writes)),
    MethodDef::method("__init__", NativeFn::Keywords(state::init)),
    MethodDef::method("reset", NativeFn::NoArgs(reset_writer)),
    MethodDef::getset("stream", stream, readonly),
    MethodDef::getset("errors", state::geterrors, state::seterrors),
];
