//! Constructors and messages for exceptions with additional builtin state.

use abi::Value;

use crate::bytes;
use crate::error::{Exc, PyResult};
use crate::int;
use crate::layout::Gc;
use crate::number;
use crate::registry::BuiltinType;
use crate::repr;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{MethodDef, NativeFn, TypeFlags};

use super::{
    Exception, allocate, base_init, base_repr_points, base_str, constructors, is_subtype, item,
    iterable_tuple, keyword_count, members, pickle, positional_count, push_text, push_value,
    receiver,
};

pub(super) fn initialize(
    rt: &mut Rt,
    instance: Gc<Exception>,
    args: &[Value],
    kwnames: Value,
) -> PyResult<()> {
    let class = instance.ty();
    let init = if is_subtype(rt, class, BuiltinType::UnicodeEncodeError) {
        encode_init
    } else if is_subtype(rt, class, BuiltinType::UnicodeDecodeError) {
        decode_init
    } else if is_subtype(rt, class, BuiltinType::UnicodeTranslateError) {
        translate_init
    } else if is_subtype(rt, class, BuiltinType::SyntaxError) {
        syntax_init
    } else if is_subtype(rt, class, BuiltinType::ImportError) {
        import_init
    } else if is_subtype(rt, class, BuiltinType::NameError) {
        name_init
    } else if is_subtype(rt, class, BuiltinType::AttributeError) {
        attribute_init
    } else if is_subtype(rt, class, BuiltinType::StopIteration) {
        stop_init
    } else if is_subtype(rt, class, BuiltinType::SystemExit) {
        exit_init
    } else {
        base_init
    };
    let value = instance.value(rt);
    init(rt, value, args, kwnames).map(drop)
}

fn put(rt: &Rt, instance: Gc<Exception>, index: usize, value: Value) {
    instance.detail(index).set(rt, instance, value);
}

fn stop_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    base_init(rt, this, args, kwnames)?;
    put(
        rt,
        receiver(this),
        0,
        args.first().copied().unwrap_or(Value::NONE),
    );
    Ok(Value::NONE)
}

fn exit_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    base_init(rt, this, args, kwnames)?;
    let instance = receiver(this);
    match args {
        [] => {}
        [value] => put(rt, instance, 0, *value),
        _ => put(rt, instance, 0, instance.args.get()),
    }
    Ok(Value::NONE)
}

fn keyword_init(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
    accepted: &[(&str, usize)],
    owner: &str,
) -> PyResult<Value> {
    let count = positional_count(args, kwnames);
    let instance = receiver(this);
    let positional = tuple::from_slice(rt, &args[..count])?;
    instance.args.set(rt, instance, positional);
    for index in 0..keyword_count(kwnames) {
        let key = item(rt, kwnames, index)?;
        let key_text = Gc::<Str>::downcast(key)
            .expect("keyword name is str")
            .to_string();
        if !accepted.iter().any(|&(name, _)| name == key_text) {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("{owner}() got an unexpected keyword argument '{key_text}'"),
            ));
        }
    }
    for &(_, field) in accepted {
        instance.detail(field).set_immediate(Value::UNBOUND);
    }
    for index in 0..keyword_count(kwnames) {
        let key = item(rt, kwnames, index)?;
        let key_text = Gc::<Str>::downcast(key)
            .expect("keyword name is str")
            .to_string();
        let &(_, field) = accepted
            .iter()
            .find(|&&(name, _)| name == key_text)
            .expect("validated keyword");
        put(rt, instance, field, args[count + index]);
    }
    Ok(positional)
}

fn name_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    keyword_init(rt, this, args, kwnames, &[("name", 0)], "NameError")?;
    Ok(Value::NONE)
}

fn attribute_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    keyword_init(
        rt,
        this,
        args,
        kwnames,
        &[("name", 0), ("obj", 1)],
        "AttributeError",
    )?;
    Ok(Value::NONE)
}

fn import_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    keyword_init(
        rt,
        this,
        args,
        kwnames,
        &[("name", 1), ("path", 2), ("name_from", 3)],
        "ImportError",
    )?;
    let count = positional_count(args, kwnames);
    let value = if count == 1 { args[0] } else { Value::UNBOUND };
    put(rt, receiver(this), 0, value);
    Ok(Value::NONE)
}

/// `ImportError.__repr__` (CPython 3.15): the base repr with `name=` and `path=` keyword
/// arguments for the attributes that are set.
fn import_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let exception = receiver(this);
    let name = exception.detail(1).get();
    let path = exception.detail(2).get();
    let mut text = base_repr_points(rt, this)?;
    if name.is_unbound() && path.is_unbound() {
        return string::from_code_points(rt, &text);
    }
    text.pop();
    let mut separate = text.last() != Some(&u32::from(b'('));
    for (label, value) in [("name=", name), ("path=", path)] {
        if value.is_unbound() {
            continue;
        }
        if separate {
            push_text(&mut text, ", ");
        }
        separate = true;
        push_text(&mut text, label);
        let value = repr::repr(rt, value)?;
        push_value(&mut text, value);
    }
    text.push(u32::from(b')'));
    string::from_code_points(rt, &text)
}

fn import_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let message = receiver(this).detail(0).get();
    if Gc::<Str>::downcast(message).is_some() {
        return Ok(message);
    }
    base_str(rt, this)
}

pub(super) fn os_new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let mut class = constructors::check_class(rt, class, BuiltinType::OSError)?;
    if keyword_count(kwnames) != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("{}() takes no keyword arguments", class.display_name()),
        ));
    }
    let parsed = (2..=5).contains(&args.len());
    if class == rt.ty(BuiltinType::OSError) && parsed {
        let errno = if args[0].is_int_or_bool() {
            Some(args[0].as_int())
        } else if rt.has_type_flags(args[0], TypeFlags::INT_SUBCLASS) {
            let value = int::to_exact(rt, args[0])?;
            int::to_i64(value)
        } else {
            None
        };
        if let Some(errno) = errno.and_then(errno_type) {
            class = rt.ty(errno);
        }
    }
    let args_tuple = tuple::from_slice(rt, args)?;
    let instance = allocate(rt, class, args_tuple)?;
    if parsed {
        put(rt, instance, 0, args[0]);
        put(rt, instance, 1, args[1]);
        if let Some(&filename) = args.get(2)
            && !filename.is_none()
        {
            if is_subtype(rt, class, BuiltinType::BlockingIOError)
                && rt.has_type_flags(filename, TypeFlags::INT_SUBCLASS)
            {
                let written = int::to_exact(rt, filename)?;
                if int::to_isize(written).is_none() {
                    return Err(rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C ssize_t",
                    ));
                }
                put(rt, instance, 4, written);
            } else {
                put(rt, instance, 2, filename);
                if let Some(&filename2) = args.get(4)
                    && !filename2.is_none()
                {
                    put(rt, instance, 3, filename2);
                }
                let shortened = tuple::from_slice(rt, &args[..2])?;
                instance.args.set(rt, instance, shortened);
            }
        }
    }
    Ok(instance.value(rt))
}

// Emscripten's errno ABI differs even for common filesystem errors.
#[cfg(target_os = "emscripten")]
fn errno_type(errno: i64) -> Option<BuiltinType> {
    use BuiltinType::*;
    match errno {
        6 | 7 | 26 => Some(BlockingIOError),
        64 | 140 => Some(BrokenPipeError),
        13 => Some(ConnectionAbortedError),
        14 => Some(ConnectionRefusedError),
        15 => Some(ConnectionResetError),
        73 => Some(TimeoutError),
        12 => Some(ChildProcessError),
        20 => Some(FileExistsError),
        44 => Some(FileNotFoundError),
        27 => Some(InterruptedError),
        31 => Some(IsADirectoryError),
        54 => Some(NotADirectoryError),
        2 | 63 => Some(PermissionError),
        71 => Some(ProcessLookupError),
        _ => None,
    }
}

#[cfg(not(target_os = "emscripten"))]
fn errno_type(errno: i64) -> Option<BuiltinType> {
    use BuiltinType::*;
    // The reference platform is Darwin; Linux uses different network errno numbers.
    #[cfg(target_os = "macos")]
    let network = match errno {
        35..=37 => Some(BlockingIOError),
        58 => Some(BrokenPipeError),
        53 => Some(ConnectionAbortedError),
        61 => Some(ConnectionRefusedError),
        54 => Some(ConnectionResetError),
        60 => Some(TimeoutError),
        _ => None,
    };
    #[cfg(not(target_os = "macos"))]
    let network = match errno {
        11 | 114 | 115 => Some(BlockingIOError),
        108 => Some(BrokenPipeError),
        103 => Some(ConnectionAbortedError),
        111 => Some(ConnectionRefusedError),
        104 => Some(ConnectionResetError),
        110 => Some(TimeoutError),
        _ => None,
    };
    network.or(match errno {
        10 => Some(ChildProcessError),
        32 => Some(BrokenPipeError),
        17 => Some(FileExistsError),
        2 => Some(FileNotFoundError),
        4 => Some(InterruptedError),
        21 => Some(IsADirectoryError),
        20 => Some(NotADirectoryError),
        1 | 13 => Some(PermissionError),
        3 => Some(ProcessLookupError),
        _ => None,
    })
}

const fn os_init(_rt: &mut Rt, _this: Value, _args: &[Value], _kwnames: Value) -> PyResult<Value> {
    // OSError initializes in __new__; repeated __init__ intentionally leaves state alone.
    Ok(Value::NONE)
}

fn os_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    // Capture every operand before a conversion callback can mutate another member.
    let errno = instance.detail(0).get();
    let message = instance.detail(1).get();
    let filename = instance.detail(2).get();
    let filename2 = instance.detail(3).get();
    if errno.is_unbound() || message.is_unbound() {
        return base_str(rt, this);
    }
    let mut text = Vec::new();
    push_text(&mut text, "[Errno ");
    let errno = repr::to_str(rt, errno)?;
    push_value(&mut text, errno);
    push_text(&mut text, "] ");
    let message = repr::to_str(rt, message)?;
    push_value(&mut text, message);
    if !filename.is_unbound() {
        push_text(&mut text, ": ");
        let filename = repr::repr(rt, filename)?;
        push_value(&mut text, filename);
        if !filename2.is_unbound() {
            push_text(&mut text, " -> ");
            let filename2 = repr::repr(rt, filename2)?;
            push_value(&mut text, filename2);
        }
    }
    string::from_code_points(rt, &text)
}

fn get_written(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let value = receiver(this).detail(4).get();
    if value.is_unbound() || int::to_i64(value) == Some(-1) {
        return Err(rt.raise(Exc::AttributeError, "characters_written"));
    }
    Ok(value)
}

fn set_written(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    if value.is_none() {
        get_written(rt, this)?;
        receiver(this).detail(4).set_immediate(Value::UNBOUND);
        return Ok(());
    }
    let value = number::index(rt, value.expect("deletion handled above"))?;
    if int::to_isize(value).is_none() {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    }
    put(rt, receiver(this), 4, value);
    Ok(())
}

fn syntax_init(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    base_init(rt, this, args, kwnames)?;
    let instance = receiver(this);
    if let Some(&message) = args.first() {
        put(rt, instance, 0, message);
    }
    if args.len() == 2 {
        let info = iterable_tuple(rt, args[1])?;
        let count = tuple::len(Gc::<Tuple>::downcast(info).expect("converted tuple"));
        if count < 4 {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("function takes at least 4 arguments ({count} given)"),
            ));
        }
        if count > 7 {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("function takes at most 7 arguments ({count} given)"),
            ));
        }
        for (index, field) in [1, 2, 3, 4].into_iter().enumerate() {
            let value = item(rt, info, index)?;
            put(rt, instance, field, value);
        }
        for field in [5, 6, 8] {
            instance.detail(field).set_immediate(Value::UNBOUND);
        }
        if count >= 5 {
            let end_lineno = item(rt, info, 4)?;
            put(rt, instance, 5, end_lineno);
        }
        if count == 5 {
            return Err(rt.raise(
                Exc::TypeError,
                "end_offset must be provided when end_lineno is provided",
            ));
        }
        if count >= 6 {
            let end_offset = item(rt, info, 5)?;
            put(rt, instance, 6, end_offset);
        }
        if count == 7 {
            let metadata = item(rt, info, 6)?;
            put(rt, instance, 8, metadata);
        }
    }
    Ok(Value::NONE)
}

fn syntax_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let instance = receiver(this);
    // CPython formats a snapshot even if str(msg) replaces the location fields.
    let message = members::get::<0>(rt, this)?;
    let filename = instance.detail(1).get();
    let lineno = instance.detail(2).get();
    let message = repr::to_str(rt, message)?;
    let filename = Gc::<Str>::downcast(filename);
    let line = if lineno.is_int() || lineno.is_bigint() {
        Some(int::to_i64(lineno).unwrap_or(-1))
    } else {
        None
    };
    if filename.is_none() && line.is_none() {
        return Ok(message);
    }
    let mut text = Vec::new();
    push_value(&mut text, message);
    push_text(&mut text, " (");
    if let Some(filename) = filename {
        let start = string::code_points(filename)
            .enumerate()
            .filter_map(|(index, cp)| (cp == u32::from(b'/')).then_some(index + 1))
            .next_back()
            .unwrap_or(0);
        text.extend(string::code_points(filename).skip(start));
        if line.is_some() {
            push_text(&mut text, ", ");
        }
    }
    if let Some(line) = line {
        push_text(&mut text, &format!("line {line}"));
    }
    text.push(u32::from(b')'));
    string::from_code_points(rt, &text)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnicodeKind {
    Encode,
    Decode,
    Translate,
}

fn unicode_init(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
    kind: UnicodeKind,
) -> PyResult<Value> {
    base_init(rt, this, args, kwnames)?;
    let translated = kind == UnicodeKind::Translate;
    let count = if translated { 4 } else { 5 };
    if args.len() != count {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "function takes exactly {count} arguments ({} given)",
                args.len()
            ),
        ));
    }
    let offset = usize::from(!translated);
    if !translated {
        require_string(rt, args[0], 1)?;
    }
    let object = if kind == UnicodeKind::Decode {
        if rt.is_exact(args[offset], BuiltinType::Bytes) {
            args[offset]
        } else {
            let Some(data) = bytes::as_vec(args[offset]) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "a bytes-like object is required, not '{}'",
                        rt.type_name(args[offset])
                    ),
                ));
            };
            bytes::from_bytes(rt, &data)?
        }
    } else {
        require_string(rt, args[offset], offset + 1)?;
        args[offset]
    };
    let start = unicode_index(rt, args[offset + 1])?;
    let end = unicode_index(rt, args[offset + 2])?;
    require_string(rt, args[offset + 3], offset + 4)?;
    let instance = receiver(this);
    if !translated {
        put(rt, instance, 0, args[0]);
    }
    put(rt, instance, 1, object);
    put(rt, instance, 2, start);
    put(rt, instance, 3, end);
    put(rt, instance, 4, args[offset + 3]);
    Ok(Value::NONE)
}

fn unicode_index(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let value = number::index(rt, value)?;
    if int::to_isize(value).is_none() {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C ssize_t",
        ));
    }
    Ok(value)
}

fn require_string(rt: &mut Rt, value: Value, index: usize) -> PyResult<()> {
    if Gc::<Str>::downcast(value).is_some() {
        return Ok(());
    }
    let name = if value.is_none() {
        "None".to_owned()
    } else {
        rt.type_name(value).to_string()
    };
    Err(rt.raise(
        Exc::TypeError,
        format_args!("argument {index} must be str, not {name}"),
    ))
}

fn encode_init(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    unicode_init(rt, this, args, kw, UnicodeKind::Encode)
}

fn decode_init(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    unicode_init(rt, this, args, kw, UnicodeKind::Decode)
}

fn translate_init(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    unicode_init(rt, this, args, kw, UnicodeKind::Translate)
}

fn unicode_str(rt: &mut Rt, this: Value, kind: UnicodeKind) -> PyResult<Value> {
    let instance = receiver(this);
    if instance.detail(1).get().is_unbound() {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    // As CPython, `str()` of the reason and the encoding come first; they may run Python
    // code that changes `object`, which is read only afterwards.
    let reason = instance.detail(4).get();
    let reason = if reason.is_unbound() {
        None
    } else {
        Some(repr::to_str(rt, reason)?)
    };
    let encoding = instance.detail(0).get();
    let encoding = if kind == UnicodeKind::Translate || encoding.is_unbound() {
        None
    } else {
        Some(repr::to_str(rt, encoding)?)
    };
    let object = instance.detail(1).get();
    if object.is_unbound() {
        return Err(rt.raise(Exc::TypeError, "UnicodeError 'object' attribute is not set"));
    }
    let bytes = if kind == UnicodeKind::Decode {
        if !rt.has_type_flags(object, TypeFlags::BYTES_SUBCLASS) {
            return Err(rt.raise(
                Exc::TypeError,
                "UnicodeError 'object' attribute must be a bytes",
            ));
        }
        bytes::as_vec(object)
    } else {
        if Gc::<Str>::downcast(object).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                "UnicodeError 'object' attribute must be a string",
            ));
        }
        None
    };
    let start = int::to_i64(instance.detail(2).get()).unwrap_or(0);
    let end = int::to_i64(instance.detail(3).get()).unwrap_or(0);
    let codepoint = if let Some(bytes) = &bytes {
        usize::try_from(start)
            .ok()
            .and_then(|index| bytes.get(index))
            .copied()
            .map(u32::from)
    } else {
        let text = Gc::<Str>::downcast(object).expect("checked string");
        usize::try_from(start)
            .ok()
            .filter(|&index| index < string::len(text))
            .map(|index| string::code_point_at(text, index))
    };
    let mut text = Vec::new();
    if kind != UnicodeKind::Translate {
        text.push(u32::from(b'\''));
        match encoding {
            Some(encoding) => push_value(&mut text, encoding),
            None => push_text(&mut text, "<NULL>"),
        }
        push_text(&mut text, "' codec ");
    }
    let verb = match kind {
        UnicodeKind::Encode => "encode",
        UnicodeKind::Decode => "decode",
        UnicodeKind::Translate => "translate",
    };
    push_text(&mut text, &format!("can't {verb} "));
    if end == start.saturating_add(1)
        && let Some(codepoint) = codepoint
    {
        if kind == UnicodeKind::Decode {
            push_text(&mut text, &format!("byte 0x{codepoint:02x}"));
        } else {
            let escaped = match codepoint {
                0..=0xff => format!("\\x{codepoint:02x}"),
                0x100..=0xffff => format!("\\u{codepoint:04x}"),
                _ => format!("\\U{codepoint:08x}"),
            };
            push_text(&mut text, &format!("character '{escaped}'"));
        }
        push_text(&mut text, &format!(" in position {start}: "));
    } else {
        let noun = if kind == UnicodeKind::Decode {
            "bytes"
        } else {
            "characters"
        };
        push_text(
            &mut text,
            &format!("{noun} in position {start}-{}: ", end.wrapping_sub(1)),
        );
    }
    match reason {
        Some(reason) => push_value(&mut text, reason),
        None => push_text(&mut text, "<NULL>"),
    }
    string::from_code_points(rt, &text)
}

fn encode_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    unicode_str(rt, this, UnicodeKind::Encode)
}

fn decode_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    unicode_str(rt, this, UnicodeKind::Decode)
}

fn translate_str(rt: &mut Rt, this: Value) -> PyResult<Value> {
    unicode_str(rt, this, UnicodeKind::Translate)
}

pub(super) static STOP_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(stop_init)),
    MethodDef::getset("value", members::get::<0>, members::set::<0>).as_member(),
];
pub(super) static EXIT_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(exit_init)),
    MethodDef::getset("code", members::get::<0>, members::set::<0>).as_member(),
];
pub(super) static NAME_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(name_init)),
    MethodDef::getset("name", members::get::<0>, members::set::<0>).as_member(),
];
pub(super) static ATTRIBUTE_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(attribute_init)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(pickle::attribute_reduce)),
    MethodDef::method("__getstate__", NativeFn::NoArgs(pickle::attribute_getstate)),
    MethodDef::getset("name", members::get::<0>, members::set::<0>).as_member(),
    MethodDef::getset("obj", members::get::<1>, members::set::<1>).as_member(),
];
pub(super) static IMPORT_METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(import_repr)),
    MethodDef::method("__str__", NativeFn::NoArgs(import_str)),
    MethodDef::method("__init__", NativeFn::Keywords(import_init)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(pickle::import_reduce)),
    MethodDef::getset("msg", members::get::<0>, members::set::<0>).as_member(),
    MethodDef::getset("name", members::get::<1>, members::set::<1>).as_member(),
    MethodDef::getset("path", members::get::<2>, members::set::<2>).as_member(),
    MethodDef::getset("name_from", members::get::<3>, members::set::<3>).as_member(),
];
pub(super) static OS_METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(os_new)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(pickle::os_reduce)),
    MethodDef::method("__init__", NativeFn::Keywords(os_init)),
    MethodDef::method("__str__", NativeFn::NoArgs(os_str)),
    MethodDef::getset("errno", members::get::<0>, members::set::<0>).as_member(),
    MethodDef::getset("strerror", members::get::<1>, members::set::<1>).as_member(),
    MethodDef::getset("filename", members::get::<2>, members::set::<2>).as_member(),
    MethodDef::getset("filename2", members::get::<3>, members::set::<3>).as_member(),
    MethodDef::getset("characters_written", get_written, set_written),
];
pub(super) static SYNTAX_METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(syntax_init)),
    MethodDef::method("__str__", NativeFn::NoArgs(syntax_str)),
    MethodDef::getset("msg", members::get::<0>, members::set::<0>).as_member(),
    MethodDef::getset("filename", members::get::<1>, members::set::<1>).as_member(),
    MethodDef::getset("lineno", members::get::<2>, members::set::<2>).as_member(),
    MethodDef::getset("offset", members::get::<3>, members::set::<3>).as_member(),
    MethodDef::getset("text", members::get::<4>, members::set::<4>).as_member(),
    MethodDef::getset("end_lineno", members::get::<5>, members::set::<5>).as_member(),
    MethodDef::getset("end_offset", members::get::<6>, members::set::<6>).as_member(),
    MethodDef::getset("print_file_and_line", members::get::<7>, members::set::<7>).as_member(),
    MethodDef::getset("_metadata", members::get::<8>, members::set::<8>).as_member(),
];

macro_rules! unicode_methods {
    ($name:ident, $new:ident, $class:ident, $init:ident, $str:ident) => {
        fn $new(rt: &mut Rt, class: Value, args: &[Value], kw: Value) -> PyResult<Value> {
            constructors::new_for_type(rt, class, args, kw, BuiltinType::$class)
        }

        pub(super) static $name: &[MethodDef] = &[
            MethodDef::new(NativeFn::Keywords($new)),
            MethodDef::method("__init__", NativeFn::Keywords($init)),
            MethodDef::method("__str__", NativeFn::NoArgs($str)),
            MethodDef::getset("encoding", members::get::<0>, members::set::<0>).as_member(),
            MethodDef::getset("object", members::get::<1>, members::set::<1>).as_member(),
            MethodDef::getset(
                "start",
                members::get_numeric::<2>,
                members::set_numeric::<2>,
            )
            .as_member(),
            MethodDef::getset("end", members::get_numeric::<3>, members::set_numeric::<3>)
                .as_member(),
            MethodDef::getset("reason", members::get::<4>, members::set::<4>).as_member(),
        ];
    };
}
unicode_methods!(
    ENCODE_METHODS,
    encode_new,
    UnicodeEncodeError,
    encode_init,
    encode_str
);
unicode_methods!(
    DECODE_METHODS,
    decode_new,
    UnicodeDecodeError,
    decode_init,
    decode_str
);
unicode_methods!(
    TRANSLATE_METHODS,
    translate_new,
    UnicodeTranslateError,
    translate_init,
    translate_str
);
