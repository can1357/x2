use core::ptr;

use abi::{ObjKind, Value};

use crate::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags};
use crate::{
    buffer, bytes, container, dict, format as formatting, int, intern, mro, number, repr, tuple,
    typeops,
};

use super::{
    Builder, Str, allocation, case, code_points, codecs, exact, len, maximum_for, receiver, search,
    split,
};

/// The complete non-deferred native `str` namespace.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__str__", NativeFn::NoArgs(str_method)),
    MethodDef::method("__getnewargs__", NativeFn::NoArgs(getnewargs)),
    MethodDef::method("__sizeof__", NativeFn::NoArgs(sizeof)),
    MethodDef::method("__repr__", NativeFn::NoArgs(repr_method)),
    MethodDef::method("__hash__", NativeFn::NoArgs(hash_method)),
    MethodDef::method("__len__", NativeFn::NoArgs(len_method)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iter_method)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
    MethodDef::method("__contains__", NativeFn::OneArg(contains)),
    MethodDef::method("__add__", NativeFn::OneArg(add)).as_sequence_slot(),
    MethodDef::method("__mul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
    MethodDef::method("__rmul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
    MethodDef::method("__mod__", NativeFn::OneArg(percent)),
    MethodDef::method("__rmod__", NativeFn::OneArg(rpercent)),
    MethodDef::method("__eq__", NativeFn::OneArg(eq)),
    MethodDef::method("__ne__", NativeFn::OneArg(ne)),
    MethodDef::method("__lt__", NativeFn::OneArg(lt)),
    MethodDef::method("__le__", NativeFn::OneArg(le)),
    MethodDef::method("__gt__", NativeFn::OneArg(gt)),
    MethodDef::method("__ge__", NativeFn::OneArg(ge)),
    MethodDef::method("__format__", NativeFn::OneArg(format_method)),
    MethodDef::method("format", NativeFn::Keywords(format)),
    MethodDef::method("format_map", NativeFn::OneArg(format_map)),
    MethodDef::method("lower", NativeFn::NoArgs(case::lower)),
    MethodDef::method("upper", NativeFn::NoArgs(case::upper)),
    MethodDef::method("title", NativeFn::NoArgs(case::title)),
    MethodDef::method("capitalize", NativeFn::NoArgs(case::capitalize)),
    MethodDef::method("swapcase", NativeFn::NoArgs(case::swapcase)),
    MethodDef::method("casefold", NativeFn::NoArgs(case::casefold)),
    MethodDef::method("isalpha", NativeFn::NoArgs(case::isalpha)),
    MethodDef::method("isalnum", NativeFn::NoArgs(case::isalnum)),
    MethodDef::method("isdecimal", NativeFn::NoArgs(case::isdecimal)),
    MethodDef::method("isdigit", NativeFn::NoArgs(case::isdigit)),
    MethodDef::method("isnumeric", NativeFn::NoArgs(case::isnumeric)),
    MethodDef::method("isspace", NativeFn::NoArgs(case::isspace)),
    MethodDef::method("islower", NativeFn::NoArgs(case::islower)),
    MethodDef::method("isupper", NativeFn::NoArgs(case::isupper)),
    MethodDef::method("istitle", NativeFn::NoArgs(case::istitle)),
    MethodDef::method("isascii", NativeFn::NoArgs(case::isascii)),
    MethodDef::method("isprintable", NativeFn::NoArgs(case::isprintable)),
    MethodDef::method("isidentifier", NativeFn::NoArgs(case::isidentifier)),
    MethodDef::method(
        "find",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: search::find,
        },
    )
    .as_intrinsic(crate::Intrinsic::PyFind),
    MethodDef::method(
        "rfind",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: search::rfind,
        },
    ),
    MethodDef::method(
        "index",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: search::index,
        },
    ),
    MethodDef::method(
        "rindex",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: search::rindex,
        },
    ),
    MethodDef::method(
        "count",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: search::count,
        },
    ),
    MethodDef::method(
        "startswith",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: search::startswith,
        },
    )
    .as_intrinsic(crate::Intrinsic::PyStartsWith),
    MethodDef::method(
        "endswith",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: search::endswith,
        },
    )
    .as_intrinsic(crate::Intrinsic::PyEndsWith),
    MethodDef::method("removeprefix", NativeFn::OneArg(search::removeprefix)),
    MethodDef::method("removesuffix", NativeFn::OneArg(search::removesuffix)),
    MethodDef::method("replace", NativeFn::Keywords(search::replace)),
    MethodDef::method("split", NativeFn::Keywords(split::split)),
    MethodDef::method("rsplit", NativeFn::Keywords(split::rsplit)),
    MethodDef::method("splitlines", NativeFn::Keywords(split::splitlines)),
    MethodDef::method(
        "strip",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: split::strip,
        },
    ),
    MethodDef::method(
        "lstrip",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: split::lstrip,
        },
    ),
    MethodDef::method(
        "rstrip",
        NativeFn::Positional {
            min: 0,
            max: 1,
            f: split::rstrip,
        },
    ),
    MethodDef::method("partition", NativeFn::OneArg(split::partition)),
    MethodDef::method("rpartition", NativeFn::OneArg(split::rpartition)),
    MethodDef::method("join", NativeFn::OneArg(split::join))
        .with_trace(split::trace_join)
        .with_probe(split::probe_join),
    MethodDef::method(
        "center",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: center,
        },
    ),
    MethodDef::method(
        "ljust",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: ljust,
        },
    ),
    MethodDef::method(
        "rjust",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: rjust,
        },
    ),
    MethodDef::method("zfill", NativeFn::OneArg(zfill)),
    MethodDef::method("expandtabs", NativeFn::Keywords(expandtabs)),
    MethodDef::method("encode", NativeFn::Keywords(codecs::encode_method))
        .with_trace(codecs::trace_encode),
    MethodDef::method("translate", NativeFn::OneArg(translate)),
    MethodDef::static_method(
        "maketrans",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: maketrans,
        },
    ),
];

// All keyword-enabled str methods have at most three parameters. The returned
// array stays on the native stack (G1), unlike a heap-allocated argument vector.
/// Bind a small native keyword signature into a stack-resident array.
pub(super) fn arguments(
    rt: &mut Rt,
    args: &[Value],
    kwnames: Value,
    method: &str,
    names: &[&str],
    positional_only: usize,
    required: usize,
) -> PyResult<[Value; 3]> {
    let keywords = Gc::<tuple::Tuple>::downcast(kwnames);
    let keyword_count = keywords.map_or(0, tuple::len);
    let positionals = args.len() - keyword_count;
    if positionals < required.min(positional_only) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{method}() takes at least {required} positional arguments ({positionals} given)"
            ),
        ));
    }
    if args.len() > names.len() {
        let noun = if names.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{method}() takes at most {} {noun} ({} given)",
                names.len(),
                args.len()
            ),
        ));
    }
    let mut result = Value::padded::<3>(&args[..positionals]);
    if let Some(keywords) = keywords {
        for (index, &name) in tuple::as_slice(&keywords).iter().enumerate() {
            let name = receiver(name);
            let found = names
                .iter()
                .position(|expected| ascii_equal(name, expected));
            let Some(found) = found.filter(|&found| found >= positional_only) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{method}() got an unexpected keyword argument '{}'", *name),
                ));
            };
            if !result[found].is_missing() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "argument for {method}() given by name ('{}') and position ({})",
                        names[found],
                        found + 1
                    ),
                ));
            }
            result[found] = args[positionals + index];
        }
    }
    for (index, &value) in result[..required].iter().enumerate() {
        if value.is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{method}() missing required argument '{}' (pos {})",
                    names[index],
                    index + 1
                ),
            ));
        }
    }
    Ok(result)
}

fn ascii_equal(text: Gc<Str>, expected: &str) -> bool {
    len(text) == expected.len() && code_points(text).eq(expected.bytes().map(u32::from))
}

/// Apply the index protocol with the argument-clinic C-int overflow wording.
pub(super) fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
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

/// Apply the index protocol with the argument-clinic ssize overflow wording.
pub(super) fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let value = number::index(rt, value)?;
    int::to_i64(value)
        .and_then(|value| isize::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

fn new(rt: &mut Rt, class: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let Some(class) = Gc::<Type>::downcast(class) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "str.__new__(X): X is not a type object ({})",
                rt.type_name(class)
            ),
        ));
    };
    if !class.has_flags(TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "str.__new__({}): {} is not a subtype of str",
                class.display_name(),
                class.display_name()
            ),
        ));
    }
    if class == rt.ty(BuiltinType::Str) && kwnames.is_none() && args.len() > 3 {
        // CPython's `str(...)` vectorcall checks the count before Argument Clinic runs.
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("str expected at most 3 arguments, got {}", args.len()),
        ));
    }
    let args = arguments(
        rt,
        args,
        kwnames,
        "str",
        &["object", "encoding", "errors"],
        0,
        0,
    )?;
    for (index, name) in [(1, "encoding"), (2, "errors")] {
        if !args[index].is_missing() {
            let Some(text) = Gc::<Str>::downcast(args[index]) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "str() argument '{name}' must be str, not {}",
                        rt.type_name(args[index])
                    ),
                ));
            };
            codecs::validate_name(rt, text)?;
        }
    }
    let value = if args[0].is_missing() {
        rt.shared.get_mut().consts.empty_str
    } else if args[1].is_missing() && args[2].is_missing() {
        repr::to_str(rt, args[0])?
    } else {
        if Gc::<Str>::downcast(args[0]).is_some() {
            return Err(rt.raise(Exc::TypeError, "decoding str is not supported"));
        }
        // Preserve str()'s unsupported-source wording without rewriting exceptions
        // raised by a supported Python exporter.
        if !matches!(
            crate::family_of(args[0]),
            Some(ObjKind::Bytes | ObjKind::ByteArray)
        ) && rt.type_of(args[0]).buffer_ops().is_none()
        {
            let name = intern::intern_static(rt, "__buffer__")?;
            let name = Gc::<Str>::exact(name).expect("interned buffer name");
            if mro::lookup(rt.type_of(args[0]), name).is_none() {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "decoding to str: need a bytes-like object, {} found",
                        rt.type_name(args[0])
                    ),
                ));
            }
        }
        rt.check_codec_arguments(args[1], args[2])?;
        buffer::with_bytes_rt(rt, args[0], |rt, data| {
            bytes::decode(rt, data, args[1], args[2])
        })?
    };
    let text = receiver(value);
    if class == rt.ty(BuiltinType::Str) {
        return Ok(value);
    }
    let result = allocation(rt, class, len(text), maximum_for(text))?;
    // SAFETY: immutable source and distinct fresh allocation with equal widths and lengths.
    unsafe {
        ptr::copy_nonoverlapping(
            text.payload(),
            result.payload().cast_mut(),
            len(text) * text.width(),
        );
    };
    Ok(result.value(rt))
}

fn str_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    exact(rt, receiver(this))
}
fn getnewargs(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // `unicode_getnewargs`: a distinct copy (`_PyUnicode_Copy`), except that an empty
    // string is the empty singleton.
    let source = receiver(this);
    let text = if len(source) == 0 {
        rt.shared.get_mut().consts.empty_str
    } else {
        super::fresh_copy(rt, source)?
    };
    tuple::from_slice(rt, &[text])
}
fn sizeof(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let text = receiver(this);
    let mut size = typeops::allocation_size(rt, this);
    if !text.has_inline_units() {
        size += text.prefix().retained_bytes(len(text), text.width());
    }
    int::from_i64(rt, size as i64)
}
fn repr_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    super::repr(rt, receiver(this))
}
fn hash_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let hash = super::hash(rt, receiver(this));
    int::from_i64(rt, hash)
}
fn len_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, len(receiver(this)) as i64)
}
fn iter_method(rt: &mut Rt, this: Value) -> PyResult<Value> {
    super::iter(rt, receiver(this))
}
fn getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    super::getitem(rt, receiver(this), key)
}
fn contains(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    super::contains(rt, receiver(this), item).map(Value::from_bool)
}
fn add(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    let Some(right) = Gc::<Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "can only concatenate str (not \"{}\") to str",
                rt.type_name(value)
            ),
        ));
    };
    super::concat(rt, receiver(this), right)
}
fn repeat(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    // Called directly (`'a'.__mul__(x)`), the method reports `__index__`'s error, as
    // CPython's `sq_repeat` wrapper does; the `*` operator checks first (`number::repeat_slot`).
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?;
    super::repeat(rt, receiver(this), count.max(0) as usize)
}

macro_rules! comparison {
    ($name:ident, $test:expr) => {
        fn $name(_rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
            let Some(other) = Gc::<Str>::downcast(other) else {
                return Ok(Value::NOT_IMPLEMENTED);
            };
            Ok(Value::from_bool(($test)(super::compare(
                receiver(this),
                other,
            ))))
        }
    };
}
comparison!(eq, |order: core::cmp::Ordering| order.is_eq());
comparison!(ne, |order: core::cmp::Ordering| order.is_ne());
comparison!(lt, |order: core::cmp::Ordering| order.is_lt());
comparison!(le, |order: core::cmp::Ordering| order.is_le());
comparison!(gt, |order: core::cmp::Ordering| order.is_gt());
comparison!(ge, |order: core::cmp::Ordering| order.is_ge());

fn percent(rt: &mut Rt, this: Value, args: Value) -> PyResult<Value> {
    formatting::percent_str(rt, receiver(this), args)
}
fn rpercent(rt: &mut Rt, this: Value, args: Value) -> PyResult<Value> {
    if let Some(template) = Gc::<Str>::downcast(args) {
        formatting::percent_str(rt, template, this)
    } else {
        Ok(Value::NOT_IMPLEMENTED)
    }
}
fn format_method(rt: &mut Rt, this: Value, spec: Value) -> PyResult<Value> {
    let Some(spec) = Gc::<Str>::downcast(spec) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "__format__() argument must be str, not {}",
                rt.arg_type_name(spec)
            ),
        ));
    };
    formatting::format_str(rt, receiver(this), spec)
}
fn format(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(kwnames);
    let count = keywords.map_or(0, tuple::len);
    let positional = args.len() - count;
    let mapping = if let Some(keywords) = keywords {
        let mapping = dict::new(rt)?;
        let owner = Gc::<dict::Dict>::downcast(mapping).expect("dict constructor");
        for index in 0..count {
            let key = int::from_i64(rt, index as i64)?;
            let key = tuple::getitem(rt, keywords, key)?;
            dict::setitem(rt, owner, key, args[positional + index])?;
        }
        mapping
    } else {
        Value::MISSING
    };
    formatting::str_format(rt, receiver(this), &args[..positional], mapping)
}
fn format_map(rt: &mut Rt, this: Value, mapping: Value) -> PyResult<Value> {
    formatting::str_format_map(rt, receiver(this), mapping)
}

#[derive(Clone, Copy)]
enum Alignment {
    Left,
    Right,
    Center,
}
fn pad(rt: &mut Rt, this: Value, args: &[Value], alignment: Alignment) -> PyResult<Value> {
    let width = ssize(rt, args[0])?;
    let fill = if let Some(&fill) = args.get(1) {
        let Some(fill) = Gc::<Str>::downcast(fill) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "The fill character must be a unicode character, not {}",
                    rt.type_name(fill)
                ),
            ));
        };
        if len(fill) != 1 {
            return Err(rt.raise(
                Exc::TypeError,
                "The fill character must be exactly one character long",
            ));
        }
        fill.point(0)
    } else {
        32
    };
    let text = receiver(this);
    if width <= len(text) as isize {
        return exact(rt, text);
    }
    let padding = width as usize - len(text);
    let left = match alignment {
        Alignment::Left => 0,
        Alignment::Right => padding,
        Alignment::Center => padding / 2 + (padding & width as usize & 1),
    };
    if width == 1 && len(text) == 0 {
        return super::from_known(rt, &[fill], fill);
    }
    let result = allocation(
        rt,
        rt.ty(BuiltinType::Str),
        width as usize,
        maximum_for(text).max(fill),
    )?;
    for index in 0..left {
        super::write_point(result, index, fill);
    }
    super::copy_into(result, left, text);
    for index in left + len(text)..width as usize {
        super::write_point(result, index, fill);
    }
    Ok(result.value(rt))
}
fn center(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    pad(rt, this, args, Alignment::Center)
}
fn ljust(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    pad(rt, this, args, Alignment::Left)
}
fn rjust(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    pad(rt, this, args, Alignment::Right)
}
fn zfill(rt: &mut Rt, this: Value, width: Value) -> PyResult<Value> {
    let width = ssize(rt, width)?;
    let text = receiver(this);
    if width <= len(text) as isize {
        return exact(rt, text);
    }
    let padding = width as usize - len(text);
    if width == 1 && len(text) == 0 {
        return Ok(rt.shared.get_mut().consts.latin1_chars[48]);
    }
    let result = allocation(
        rt,
        rt.ty(BuiltinType::Str),
        width as usize,
        maximum_for(text),
    )?;
    for index in 0..padding {
        super::write_point(result, index, 48);
    }
    super::copy_into(result, padding, text);
    if len(text) > 0 && matches!(text.point(0), 43 | 45) {
        super::write_point(result, 0, text.point(0));
        super::write_point(result, padding, 48);
    }
    Ok(result.value(rt))
}
fn expandtabs(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let args = arguments(rt, args, kwnames, "expandtabs", &["tabsize"], 0, 0)?;
    let tabsize = if args[0].is_missing() {
        8
    } else {
        c_int(rt, args[0])?
    };
    let text = receiver(this);
    let Some(first) = code_points(text).position(|cp| cp == 9) else {
        return exact(rt, text);
    };
    let line_start = (0..first)
        .rev()
        .find(|&index| matches!(text.point(index), 10 | 13))
        .map_or(0, |index| index + 1);
    let mut result = Builder::new();
    result.reserve(rt, len(text))?;
    result.extend(rt, code_points(text).take(first))?;
    let mut column = first - line_start;
    for index in first..len(text) {
        let cp = text.point(index);
        if cp == 9 {
            let count = if tabsize <= 0 {
                0
            } else {
                tabsize as usize - column % tabsize as usize
            };
            result.extend(rt, std::iter::repeat_n(32, count))?;
            column = column
                .checked_add(count)
                .ok_or_else(|| rt.raise(Exc::OverflowError, "new string is too long"))?;
        } else {
            result.push(rt, cp)?;
            column = if matches!(cp, 10 | 13) {
                0
            } else {
                column
                    .checked_add(1)
                    .ok_or_else(|| rt.raise(Exc::OverflowError, "new string is too long"))?
            };
        }
    }
    result.finish(rt)
}

/// What `str.translate`'s table maps one code point to.
enum Mapping {
    /// A `LookupError`: the code point stays.
    Keep,
    /// `None`: the code point is deleted.
    Delete,
    Point(u32),
    Text(Gc<Str>),
}

/// The table's mapping of `cp` (CPython `charmaptranslate_lookup`), validated.
fn translate_lookup(rt: &mut Rt, table: Value, cp: u32) -> PyResult<Mapping> {
    let key = int::from_i64(rt, i64::from(cp))?;
    let value = match container::getitem(rt, table, key) {
        Err(_) if rt.catch(Exc::LookupError) => return Ok(Mapping::Keep),
        other => other?,
    };
    if value.is_none() {
        return Ok(Mapping::Delete);
    }
    if let Some(text) = Gc::<Str>::downcast(value) {
        return Ok(Mapping::Text(text));
    }
    if value.is_int_or_bool()
        || value.is_bigint()
        || rt.has_type_flags(value, TypeFlags::INT_SUBCLASS)
    {
        let value = int::to_exact(rt, value)?;
        let Some(value) = int::to_i64(value).filter(|&cp| (0..=0x10_FFFF).contains(&cp)) else {
            return Err(rt.raise(
                Exc::ValueError,
                "character mapping must be in range(0x110000)",
            ));
        };
        return Ok(Mapping::Point(value as u32));
    }
    Err(rt.raise(
        Exc::TypeError,
        "character mapping must return integer, None or str",
    ))
}

fn translate(rt: &mut Rt, this: Value, table: Value) -> PyResult<Value> {
    let source = receiver(this);
    let count = len(source);
    // Empty until the first code point that maps to something else, which copies the
    // unchanged prefix (Go's `strings.Map`).
    let mut result = Builder::new();
    let mut started = false;
    let mut index = 0;
    while index < count {
        let cp = source.point(index);
        let mapping = translate_lookup(rt, table, cp)?;
        let same = match mapping {
            Mapping::Keep => true,
            Mapping::Point(point) => point == cp,
            Mapping::Text(text) => len(text) == 1 && text.point(0) == cp,
            Mapping::Delete => false,
        };
        if !started && !same {
            result.reserve(rt, count)?;
            result.extend(rt, code_points(source).take(index))?;
            started = true;
        }
        index += 1;
        match mapping {
            Mapping::Keep if started => result.push(rt, cp)?,
            Mapping::Point(point) if started => result.push(rt, point)?,
            Mapping::Text(text) if started => result.extend(rt, code_points(text))?,
            Mapping::Delete => {
                // As CPython: a deletion asks the table about the code points after it
                // until one is not deleted, which the next step asks again.
                while index < count {
                    match translate_lookup(rt, table, source.point(index))? {
                        Mapping::Delete => index += 1,
                        _ => break,
                    }
                }
            }
            _ => {}
        }
    }
    if started {
        result.finish(rt)
    } else {
        exact(rt, source)
    }
}

fn maketrans(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    let result = dict::new(rt)?;
    let output = Gc::<dict::Dict>::downcast(result).expect("dict constructor");
    if args.len() == 1 {
        // `PyAnyDict_Check`: a dict or a frozendict.
        let Some(input) = dict::storage(args[0]) else {
            return Err(rt.raise(
                Exc::TypeError,
                "if you give only one argument to maketrans it must be a dict",
            ));
        };
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(input, &mut cursor) {
            let normalized = if let Some(text) = Gc::<Str>::downcast(key) {
                if len(text) != 1 {
                    return Err(rt.raise(
                        Exc::ValueError,
                        "string keys in translatetable must be of length 1",
                    ));
                }
                int::from_i64(rt, i64::from(text.point(0)))?
            } else if key.is_int_or_bool()
                || key.is_bigint()
                || rt.has_type_flags(key, TypeFlags::INT_SUBCLASS)
            {
                key
            } else {
                return Err(rt.raise(
                    Exc::TypeError,
                    "keys in translate table must be strings or integers",
                ));
            };
            dict::setitem(rt, output, normalized, value)?;
        }
    } else {
        // Argument Clinic checks the types of arguments 2 and 3 before the body runs.
        let Some(to) = Gc::<Str>::downcast(args[1]) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "maketrans() argument 2 must be str, not {}",
                    rt.arg_type_name(args[1])
                ),
            ));
        };
        let delete = match args.get(2) {
            Some(&delete) => {
                let Some(delete) = Gc::<Str>::downcast(delete) else {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "maketrans() argument 3 must be str, not {}",
                            rt.arg_type_name(delete)
                        ),
                    ));
                };
                Some(delete)
            }
            None => None,
        };
        let Some(from) = Gc::<Str>::downcast(args[0]) else {
            return Err(rt.raise(
                Exc::TypeError,
                "first maketrans argument must be a string if there is a second argument",
            ));
        };
        if len(from) != len(to) {
            return Err(rt.raise(
                Exc::ValueError,
                "the first two maketrans arguments must have equal length",
            ));
        }
        for (from, to) in code_points(from).zip(code_points(to)) {
            let key = int::from_i64(rt, i64::from(from))?;
            let value = int::from_i64(rt, i64::from(to))?;
            dict::setitem(rt, output, key, value)?;
        }
        if let Some(delete) = delete {
            for cp in code_points(delete) {
                let key = int::from_i64(rt, i64::from(cp))?;
                dict::setitem(rt, output, key, Value::NONE)?;
            }
        }
    }
    Ok(result)
}
