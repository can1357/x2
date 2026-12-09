//! `_path_normpath` and `_path_splitroot_ex`, the native helpers `posixpath.normpath` and
//! `posixpath.splitroot` use: pure string operations on `str` or `bytes` (embedded NULs
//! allowed), with POSIX's rule that exactly two leading slashes are kept.

use core::hint::black_box;

use super::*;

/// Installs the path helpers.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

/// A path's elements, borrowed from the `str` or `bytes` that holds them: the units of a
/// Latin-1 `str` (one byte per code point, the common case), bytes, or the code points of a
/// wider `str`.
enum Units<'a> {
    Text(Vec<u32>),
    Latin1(&'a [u8]),
    Bytes(&'a [u8]),
}

/// The `str` or `bytes` of a `nonstrict` path argument (`os.PathLike` resolved).
fn path_value(rt: &mut Rt, value: Value, function: &str) -> PyResult<Value> {
    if is_path(rt, value) {
        return Ok(value);
    }
    if let Some(method) = fspath_method(rt, value)?.filter(|method| !method.is_none()) {
        return call_fspath(rt, value, method);
    }
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "{function}: path should be string, bytes or os.PathLike, not {}",
            rt.type_name(value)
        ),
    ))
}

/// The elements of a path held as `text` or else as `data` ([`path_value`]'s result downcast
/// both ways).
fn path_units<'a>(text: Option<&'a Gc<string::Str>>, data: Option<&'a Gc<bytes::Bytes>>) -> Units<'a> {
    match text {
        Some(text) => match string::narrow_units(text) {
            Some(units) => Units::Latin1(units),
            None => Units::Text(string::code_points(*text).collect()),
        },
        None => Units::Bytes(bytes::as_bytes(data.expect("a str or bytes path"))),
    }
}

/// The longest path [`with_normalized`] normalizes on the stack.
const INLINE_UNITS: usize = 256;

/// `posixpath.normpath` over `units` with separator `slash` and dot `dot`, written to `out`
/// (at least as long as `units`, and not empty); returns the length of the result.
///
/// One pass: each component is appended to the result as it is read, and a `..` cuts the
/// last component back off unless that is the root or a leading `..` (below `floor`).
fn normalize<T: Copy + PartialEq>(units: &[T], slash: T, dot: T, out: &mut [T]) -> usize {
    let leading = units.iter().take_while(|&&unit| unit == slash).count();
    let initial = match leading {
        0 => 0,
        2 => 2,
        _ => 1,
    };
    out[..initial].fill(slash);
    let mut length = initial;
    let mut floor = initial;
    for part in units[leading..].split(|&unit| unit == slash) {
        let parent = match *part {
            [] => continue,
            [only] if only == dot => continue,
            [first, second] => first == dot && second == dot,
            _ => false,
        };
        if parent {
            if length > floor {
                length = out[floor..length]
                    .iter()
                    .rposition(|&unit| unit == slash)
                    .map_or(floor, |at| floor + at);
                continue;
            }
            if initial != 0 {
                continue;
            }
        }
        if length > initial {
            out[length] = slash;
            length += 1;
        }
        out[length..length + part.len()].copy_from_slice(part);
        length += part.len();
        if parent {
            floor = length;
        }
    }
    if length == 0 {
        out[0] = dot;
        length = 1;
    }
    length
}

/// Calls `build` with [`normalize`]'s result for `units`; only a path longer than
/// [`INLINE_UNITS`] takes a heap buffer.
fn with_normalized<T: Copy + PartialEq, R>(
    units: &[T],
    slash: T,
    dot: T,
    build: impl FnOnce(&[T]) -> R,
) -> R {
    let mut inline = [slash; INLINE_UNITS];
    let mut spilled;
    let out = if units.len() <= INLINE_UNITS {
        &mut inline[..]
    } else {
        spilled = vec![slash; units.len()];
        &mut spilled[..]
    };
    let length = normalize(units, slash, dot, out);
    build(&out[..length])
}

/// `posixpath.splitroot`: `('', root, tail)`.
fn split_root<T: Copy + PartialEq>(units: &[T], slash: T) -> (&[T], &[T]) {
    match units {
        [] => (&[], units),
        [first, ..] if *first != slash => (&[], units),
        [_, second, third, ..] if *second == slash && *third != slash => units.split_at(2),
        [_, second] if *second == slash => units.split_at(2),
        _ => units.split_at(1),
    }
}

fn text_value(rt: &mut Rt, units: &[u32]) -> PyResult<Value> {
    string::from_code_points(rt, units)
}

fn path_normpath(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "_path_normpath", args, names, ["path"], 1, 1)?;
    let path = path_value(rt, value, "_path_normpath")?;
    let (text, data) = (Gc::<string::Str>::downcast(path), Gc::<bytes::Bytes>::downcast(path));
    let result = match path_units(text.as_ref(), data.as_ref()) {
        Units::Text(units) => {
            with_normalized(&units, u32::from(b'/'), u32::from(b'.'), |units| text_value(rt, units))
        }
        Units::Latin1(units) => with_normalized(units, b'/', b'.', |units| string::from_latin1(rt, units)),
        Units::Bytes(units) => with_normalized(units, b'/', b'.', |units| bytes::from_bytes(rt, units)),
    };
    // The units are borrowed from `path`, which an `__fspath__` result leaves otherwise unrooted.
    black_box(path);
    result
}

/// `('', root, tail)` of the path `value`.
fn split_parts(rt: &mut Rt, value: Value) -> PyResult<[Value; 3]> {
    let path = path_value(rt, value, "_path_splitroot_ex")?;
    let (text, data) = (Gc::<string::Str>::downcast(path), Gc::<bytes::Bytes>::downcast(path));
    let parts = match path_units(text.as_ref(), data.as_ref()) {
        Units::Text(units) => {
            let (root, tail) = split_root(&units, u32::from(b'/'));
            [text_value(rt, &[])?, text_value(rt, root)?, text_value(rt, tail)?]
        }
        Units::Latin1(units) => {
            let (root, tail) = split_root(units, b'/');
            [
                string::from_latin1(rt, &[])?,
                string::from_latin1(rt, root)?,
                string::from_latin1(rt, tail)?,
            ]
        }
        Units::Bytes(units) => {
            let (root, tail) = split_root(units, b'/');
            [
                bytes::from_bytes(rt, &[])?,
                bytes::from_bytes(rt, root)?,
                bytes::from_bytes(rt, tail)?,
            ]
        }
    };
    // As in `path_normpath`: `root` and `tail` are borrowed from `path`.
    black_box(path);
    Ok(parts)
}

/// `_path_splitroot_ex(path, /)` (a one-argument builtin since CPython 3.15).
fn path_splitroot_ex(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let parts = split_parts(rt, value)?;
    tuple::from_slice(rt, &parts)
}

/// An exact `str` or `bytes` path needs no `__fspath__`: the helpers run no Python on it and
/// allocate their results (leaf declarations, ADR 0223).
const PATH: &[objects::LeafArg] = &[objects::LeafArg::StrOrBytes];
/// What the helpers may do: allocate, raise (an argument count error).
const PATH_EFFECTS: objects::SigEffects = objects::SigEffects::ALLOCATES.union(objects::SigEffects::THROWS);

static METHODS: &[MethodDef] = &[
    MethodDef::method("_path_normpath", NativeFn::Keywords(path_normpath)).as_leaf_when(PATH_EFFECTS, PATH),
    MethodDef::method("_path_splitroot_ex", NativeFn::OneArg(path_splitroot_ex))
        .as_leaf_when(PATH_EFFECTS, PATH),
];
