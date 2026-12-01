//! `_path_normpath` and `_path_splitroot_ex`, the native helpers `posixpath.normpath` and
//! `posixpath.splitroot` use: pure string operations on `str` or `bytes` (embedded NULs
//! allowed), with POSIX's rule that exactly two leading slashes are kept.

use super::*;

/// Installs the path helpers.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

/// A path's elements: code points of a `str`, the units of a Latin-1 `str` (one byte per
/// code point, the common case), or bytes.
enum Units {
    Text(Vec<u32>),
    Latin1(Vec<u8>),
    Bytes(Vec<u8>),
}

/// The `str`/`bytes` value of a `nonstrict` path argument (`os.PathLike` resolved).
fn path_units(rt: &mut Rt, value: Value, function: &str) -> PyResult<Units> {
    let value = if is_path(rt, value) {
        value
    } else if let Some(method) = fspath_method(rt, value)?.filter(|method| !method.is_none()) {
        call_fspath(rt, value, method)?
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}: path should be string, bytes or os.PathLike, not {}",
                rt.type_name(value)
            ),
        ));
    };
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        if let Some(units) = string::narrow_units(&text) {
            return Ok(Units::Latin1(units.to_vec()));
        }
        return Ok(Units::Text(string::code_points(text).collect()));
    }
    bytes::as_vec(value).map(Units::Bytes).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format!(
                "{function}: path should be string, bytes or os.PathLike, not {}",
                rt.type_name(value)
            ),
        )
    })
}

/// `posixpath.normpath` over `units` with separator `slash` and dot `dot`.
fn normalize<T: Copy + PartialEq>(units: &[T], slash: T, dot: T) -> Vec<T> {
    if units.is_empty() {
        return vec![dot];
    }
    let leading = units.iter().take_while(|&&unit| unit == slash).count();
    let initial = match leading {
        0 => 0,
        2 => 2,
        _ => 1,
    };
    let mut parts: Vec<&[T]> = Vec::new();
    for part in units.split(|&unit| unit == slash) {
        if part.is_empty() || part == [dot] {
            continue;
        }
        let parent = part == [dot, dot];
        if !parent || (initial == 0 && parts.is_empty()) || parts.last() == Some(&&[dot, dot][..]) {
            parts.push(part);
        } else if !parts.is_empty() {
            parts.pop();
        }
    }
    let mut result = vec![slash; initial];
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            result.push(slash);
        }
        result.extend_from_slice(part);
    }
    if result.is_empty() {
        result.push(dot);
    }
    result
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
    match path_units(rt, value, "_path_normpath")? {
        Units::Text(units) => text_value(rt, &normalize(&units, u32::from(b'/'), u32::from(b'.'))),
        Units::Latin1(units) => string::from_latin1(rt, &normalize(&units, b'/', b'.')),
        Units::Bytes(units) => bytes::from_bytes(rt, &normalize(&units, b'/', b'.')),
    }
}

/// `_path_splitroot_ex(path, /)` (a one-argument builtin since CPython 3.15).
fn path_splitroot_ex(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let mut parts = [Value::NONE; 3];
    match path_units(rt, value, "_path_splitroot_ex")? {
        Units::Text(units) => {
            let (root, tail) = split_root(&units, u32::from(b'/'));
            parts[0] = text_value(rt, &[])?;
            parts[1] = text_value(rt, root)?;
            parts[2] = text_value(rt, tail)?;
        }
        Units::Latin1(units) => {
            let (root, tail) = split_root(&units, b'/');
            parts[0] = string::from_latin1(rt, &[])?;
            parts[1] = string::from_latin1(rt, root)?;
            parts[2] = string::from_latin1(rt, tail)?;
        }
        Units::Bytes(units) => {
            let (root, tail) = split_root(&units, b'/');
            parts[0] = bytes::from_bytes(rt, &[])?;
            parts[1] = bytes::from_bytes(rt, root)?;
            parts[2] = bytes::from_bytes(rt, tail)?;
        }
    }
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
