//! Byte-oriented search and transformations shared by both byte families.

use core::ops::Deref;
use core::slice;

use abi::{ObjKind, Value};

use crate::string::Str;
use crate::tuple::Tuple;
use crate::{
    BuiltinType, Exc, Gc, PyResult, Rt, Slot, Type, container, int, list, number, string, tuple,
    typeops,
};

use super::{
    ArgumentBuffer, ByteArray, View, alloc_bytes, array_new, bind, buffer, build, build_uninit,
    byte_vec, c_int, from_bytes, push_hex, receiver, reserve, result_like, ssize,
};

#[derive(Clone, Copy)]
pub(super) enum Direction {
    Forward,
    Reverse,
}

pub(super) fn find_bytes(haystack: &[u8], needle: &[u8], direction: Direction) -> Option<usize> {
    if let &[byte] = needle {
        return match direction {
            Direction::Forward => memchr::memchr(byte, haystack),
            Direction::Reverse => memchr::memrchr(byte, haystack),
        };
    }
    match direction {
        Direction::Forward => xutf::find::<xutf::Utf8>(haystack, needle),
        Direction::Reverse => xutf::rfind::<xutf::Utf8>(haystack, needle),
    }
}

#[cfg(test)]
mod tests {
    use super::{Direction, find_bytes};

    #[test]
    fn raw_byte_search_handles_empty_overlapping_and_non_utf8() {
        let data = b"\xffa\xffa\xff";
        assert_eq!(find_bytes(data, b"", Direction::Forward), Some(0));
        assert_eq!(find_bytes(data, b"", Direction::Reverse), Some(data.len()));
        assert_eq!(find_bytes(data, b"\xffa\xff", Direction::Forward), Some(0));
        assert_eq!(find_bytes(data, b"\xffa\xff", Direction::Reverse), Some(2));
        assert_eq!(
            find_bytes(data, b"\xffa\xffa\xffx", Direction::Forward),
            None
        );
    }
}

pub(super) enum Needle {
    Byte(u8),
    Buffer(ArgumentBuffer),
}
impl Deref for Needle {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Byte(b) => slice::from_ref(b),
            Self::Buffer(view) => view.data(),
        }
    }
}
pub(super) fn needle(rt: &mut Rt, value: Value) -> PyResult<Needle> {
    if super::has_buffer(rt, value)? {
        return Ok(Needle::Buffer(buffer(rt, value)?));
    }
    if value.is_int_or_bool() || value.is_bigint() || rt.type_of(value).slot(Slot::Index).is_some()
    {
        return super::byte(rt, value).map(Needle::Byte);
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "argument should be integer or bytes-like object, not '{}'",
            rt.type_name(value)
        ),
    ))
}

fn bound(rt: &mut Rt, value: Value) -> PyResult<isize> {
    if !value.is_int_or_bool()
        && !value.is_bigint()
        && rt.type_of(value).slot(Slot::Index).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            "slice indices must be integers or have an __index__ method",
        ));
    }
    number::index_isize(rt, value, None)
}
fn raw_bounds(rt: &mut Rt, args: &[Value]) -> PyResult<(isize, isize)> {
    let start = if args.len() < 2 || args[1].is_none() {
        0
    } else {
        bound(rt, args[1])?
    };
    let stop = if args.len() < 3 || args[2].is_none() {
        isize::MAX
    } else {
        bound(rt, args[2])?
    };
    Ok((start, stop))
}
fn normalized_bounds(len: usize, (start, stop): (isize, isize)) -> (usize, usize) {
    let normalize = |n: isize| {
        if n < 0 {
            len.saturating_sub(n.unsigned_abs())
        } else {
            n as usize
        }
    };
    (normalize(start), normalize(stop).min(len))
}
fn bounds(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<(usize, usize)> {
    let raw = raw_bounds(rt, args)?;
    Ok(normalized_bounds(receiver(this).len(), raw))
}

/// The positional bounds that are safe to consume on a trace. Never call `__index__`
/// while a view of the receiver or needle is borrowed.
fn immediate_bounds(args: &[Value]) -> Option<(isize, isize)> {
    let bound = |value: Value, default| {
        if value.is_none() {
            Some(default)
        } else if value.is_int_or_bool() {
            isize::try_from(value.as_int()).ok()
        } else {
            None
        }
    };
    match args {
        [] => Some((0, isize::MAX)),
        &[start] => Some((bound(start, 0)?, isize::MAX)),
        &[start, stop] => Some((bound(start, 0)?, bound(stop, isize::MAX)?)),
        _ => None,
    }
}

fn find_in(view: View, needle: &[u8], raw: (isize, isize), direction: Direction) -> Option<usize> {
    let data = view.data();
    let (start, stop) = normalized_bounds(data.len(), raw);
    find_bytes(data.get(start..stop)?, needle, direction).map(|offset| offset + start)
}

#[derive(Clone, Copy)]
enum SearchResult {
    Optional,
    Required,
}
fn search(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    direction: Direction,
    result: SearchResult,
) -> PyResult<Value> {
    let raw = raw_bounds(rt, args)?;
    let needle = needle(rt, args[0])?;
    let found = find_in(receiver(this), &needle, raw, direction);
    match found {
        Some(n) => int::from_i64(rt, n as i64),
        None if matches!(result, SearchResult::Required) => {
            Err(rt.raise(Exc::ValueError, "subsection not found"))
        }
        None => int::from_i64(rt, -1),
    }
}
pub(super) fn trace_find(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    if !names.is_none() {
        return None;
    }
    let (&arg, bounds) = args.split_first()?;
    let raw = immediate_bounds(bounds)?;
    let byte;
    let view;
    let needle = if arg.is_int_or_bool() {
        byte = u8::try_from(arg.as_int()).ok()?;
        slice::from_ref(&byte)
    } else {
        view = View::exact(rt, arg)?;
        view.data()
    };
    let found = find_in(receiver(this), needle, raw, Direction::Forward);
    Some(int::from_i64(rt, found.map_or(-1, |n| n as i64)))
}

pub(super) fn find(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trace_find(rt, this, args, Value::NONE)
        .unwrap_or_else(|| search(rt, this, args, Direction::Forward, SearchResult::Optional))
}
pub(super) fn rfind(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, Direction::Reverse, SearchResult::Optional)
}
pub(super) fn index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, Direction::Forward, SearchResult::Required)
}
pub(super) fn rindex(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, Direction::Reverse, SearchResult::Required)
}
pub(super) fn count(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let raw = raw_bounds(rt, args)?;
    let needle = needle(rt, args[0])?;
    let view = receiver(this);
    let (start, stop) = normalized_bounds(view.len(), raw);
    if start > stop {
        return int::from_i64(rt, 0);
    }
    let data = &view.data()[start..stop];
    let count = if needle.is_empty() {
        data.len() + 1
    } else {
        let mut count = 0;
        let mut pos = 0;
        while let Some(n) = find_bytes(&data[pos..], &needle, Direction::Forward) {
            count += 1;
            pos += n + needle.len();
        }
        count
    };
    int::from_i64(rt, count as i64)
}
fn affix_matches(
    rt: &mut Rt,
    this: Value,
    affix: Value,
    start: usize,
    stop: usize,
    direction: Direction,
) -> PyResult<bool> {
    let affix = buffer(rt, affix)?;
    if start > stop {
        return Ok(false);
    }
    let view = receiver(this);
    let data = &view.data()[start..stop];
    Ok(match direction {
        Direction::Forward => data.starts_with(affix.data()),
        Direction::Reverse => data.ends_with(affix.data()),
    })
}
fn affix(rt: &mut Rt, this: Value, args: &[Value], direction: Direction) -> PyResult<Value> {
    let (start, stop) = bounds(rt, this, args)?;
    if let Some(items) = Gc::<Tuple>::downcast(args[0]) {
        for i in 0..tuple::len(items) {
            if affix_matches(rt, this, tuple::item(items, i), start, stop, direction)? {
                return Ok(Value::TRUE);
            }
        }
        return Ok(Value::FALSE);
    }
    if !super::has_buffer(rt, args[0])? {
        let method = match direction {
            Direction::Forward => "startswith",
            Direction::Reverse => "endswith",
        };
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{method} first arg must be bytes or a tuple of bytes, not {}",
                rt.type_name(args[0])
            ),
        ));
    }
    affix_matches(rt, this, args[0], start, stop, direction).map(Value::from_bool)
}
pub(super) fn trace_startswith(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    if !names.is_none() {
        return None;
    }
    let (&arg, bounds) = args.split_first()?;
    let raw = immediate_bounds(bounds)?;
    let affix = View::exact(rt, arg)?;
    let view = receiver(this);
    let data = view.data();
    let (start, stop) = normalized_bounds(data.len(), raw);
    let matches = data.get(start..stop).is_some_and(|s| s.starts_with(affix.data()));
    Some(Ok(Value::from_bool(matches)))
}

pub(super) fn startswith(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trace_startswith(rt, this, args, Value::NONE)
        .unwrap_or_else(|| affix(rt, this, args, Direction::Forward))
}
pub(super) fn endswith(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    affix(rt, this, args, Direction::Reverse)
}
fn remove_affix(rt: &mut Rt, this: Value, affix: Value, direction: Direction) -> PyResult<Value> {
    let affix = buffer(rt, affix)?;
    let view = receiver(this);
    let data = view.data();
    let trimmed = match direction {
        Direction::Forward => data.strip_prefix(affix.data()).unwrap_or(data),
        Direction::Reverse => data.strip_suffix(affix.data()).unwrap_or(data),
    };
    result_like(rt, this, trimmed)
}
pub(super) fn removeprefix(rt: &mut Rt, this: Value, affix: Value) -> PyResult<Value> {
    remove_affix(rt, this, affix, Direction::Forward)
}
pub(super) fn removesuffix(rt: &mut Rt, this: Value, affix: Value) -> PyResult<Value> {
    remove_affix(rt, this, affix, Direction::Reverse)
}

const fn whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 11 | 12)
}
#[derive(Clone, Copy)]
enum Trim {
    Both,
    Left,
    Right,
}
fn trim(rt: &mut Rt, this: Value, args: &[Value], mode: Trim) -> PyResult<Value> {
    let chars = if args.is_empty() || args[0].is_none() {
        None
    } else {
        Some(buffer(rt, args[0])?)
    };
    let view = receiver(this);
    let data = view.data();
    if chars.is_none() {
        let set = xutf::UnitSet::ASCII_WHITESPACE;
        let trimmed = match mode {
            Trim::Both => set.trim::<xutf::Utf8>(data),
            Trim::Left => set.trim_start::<xutf::Utf8>(data),
            Trim::Right => set.trim_end::<xutf::Utf8>(data),
        };
        return result_like(rt, this, trimmed);
    }
    let chars = chars.as_ref().unwrap().data();
    let is_trim = |b: u8| chars.contains(&b);
    let mut start = 0;
    let mut stop = data.len();
    if !matches!(mode, Trim::Right) {
        while start < stop && is_trim(data[start]) {
            start += 1;
        }
    }
    if !matches!(mode, Trim::Left) {
        while stop > start && is_trim(data[stop - 1]) {
            stop -= 1;
        }
    }
    result_like(rt, this, &data[start..stop])
}
pub(super) fn strip(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, this, args, Trim::Both)
}
pub(super) fn lstrip(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, this, args, Trim::Left)
}
pub(super) fn rstrip(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, this, args, Trim::Right)
}

#[derive(Clone, Copy)]
enum Case {
    Upper,
    Lower,
    Title,
    Capitalize,
    Swap,
}
/// `b` at index `i` as `mode` maps it, `previous` telling whether the byte before is a letter.
const fn case_byte(mode: Case, b: u8, i: usize, previous: bool) -> u8 {
    match mode {
        Case::Upper => b.to_ascii_uppercase(),
        Case::Lower => b.to_ascii_lowercase(),
        Case::Title if !previous => b.to_ascii_uppercase(),
        Case::Capitalize if i == 0 => b.to_ascii_uppercase(),
        Case::Title | Case::Capitalize => b.to_ascii_lowercase(),
        Case::Swap if b.is_ascii_uppercase() => b.to_ascii_lowercase(),
        Case::Swap => b.to_ascii_uppercase(),
    }
}
fn case(rt: &mut Rt, this: Value, mode: Case) -> PyResult<Value> {
    let view = receiver(this);
    let data = view.data();
    let mut previous = false;
    let first = data.iter().enumerate().position(|(i, &b)| {
        let changed = case_byte(mode, b, i, previous) != b;
        previous = b.is_ascii_alphabetic();
        changed
    });
    let Some(first) = first else {
        return result_like(rt, this, data);
    };
    // SAFETY: the unchanged prefix and the mapped rest write all `data.len()` bytes.
    unsafe {
        build_uninit(rt, this, data.len(), |out| {
            let (head, tail) = out.split_at_mut(first);
            head.write_copy_of_slice(&data[..first]);
            let mut previous = first > 0 && data[first - 1].is_ascii_alphabetic();
            for ((i, &b), slot) in data.iter().enumerate().skip(first).zip(tail) {
                slot.write(case_byte(mode, b, i, previous));
                previous = b.is_ascii_alphabetic();
            }
        })
    }
}
/// `upper` (`UPPER`) or `lower`: each byte maps alone, so the scan for the first change and
/// the copy are branch-free loops over the whole buffer.
fn simple_case<const UPPER: bool>(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(this);
    let data = view.data();
    let changes = |b: &u8| if UPPER { b.is_ascii_lowercase() } else { b.is_ascii_uppercase() };
    let Some(first) = data.iter().position(changes) else {
        return result_like(rt, this, data);
    };
    // SAFETY: the unchanged prefix and the mapped rest write all `data.len()` bytes.
    unsafe {
        build_uninit(rt, this, data.len(), |out| {
            let (head, tail) = out.split_at_mut(first);
            head.write_copy_of_slice(&data[..first]);
            for (slot, &b) in tail.iter_mut().zip(&data[first..]) {
                slot.write(if UPPER { b.to_ascii_uppercase() } else { b.to_ascii_lowercase() });
            }
        })
    }
}
pub(super) fn upper(rt: &mut Rt, this: Value) -> PyResult<Value> {
    simple_case::<true>(rt, this)
}
pub(super) fn lower(rt: &mut Rt, this: Value) -> PyResult<Value> {
    simple_case::<false>(rt, this)
}
macro_rules! case_methods { ($($f:ident => $c:ident),*) => { $(pub(super) fn $f(rt: &mut Rt, this: Value) -> PyResult<Value> { case(rt, this, Case::$c) })* }; }
case_methods!(title => Title, capitalize => Capitalize, swapcase => Swap);
macro_rules! predicates { ($($f:ident => $pred:expr),*) => { $(
pub(super) fn $f(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(this); let data = view.data(); Ok(Value::from_bool(!data.is_empty() && data.iter().copied().all($pred)))
})* }; }
predicates!(isalpha => |b: u8| b.is_ascii_alphabetic(), isdigit => |b: u8| b.is_ascii_digit(),
    isalnum => |b: u8| b.is_ascii_alphanumeric(), isspace => whitespace);
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn isascii(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(Value::from_bool(receiver(this).data().is_ascii()))
}
fn cased(this: Value, case: Case) -> Value {
    let view = receiver(this);
    let data = view.data();
    Value::from_bool(
        data.iter().any(u8::is_ascii_alphabetic)
            && data.iter().all(|b| {
                if matches!(case, Case::Upper) {
                    !b.is_ascii_lowercase()
                } else {
                    !b.is_ascii_uppercase()
                }
            }),
    )
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn islower(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(cased(this, Case::Lower))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn isupper(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(cased(this, Case::Upper))
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "Native method callbacks share the fallible PyResult ABI."
)]
pub(super) fn istitle(_rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = receiver(this);
    let mut previous = false;
    let mut seen = false;
    for &b in view.data() {
        if b.is_ascii_alphabetic() {
            if b.is_ascii_uppercase() == previous {
                return Ok(Value::FALSE);
            }
            seen = true;
            previous = true;
        } else {
            previous = false;
        }
    }
    Ok(Value::from_bool(seen))
}

/// The parts of a split or `splitlines`, appended to `out` as each is found: no span vector
/// beside the list (a split into millions of parts kept one of 16 bytes per part).
struct Parts {
    this: Value,
    out: Value,
    list: Gc<list::List>,
    count: usize,
}

impl Parts {
    fn new(rt: &mut Rt, this: Value) -> PyResult<Self> {
        let out = list::from_slice(rt, &[])?;
        let list = Gc::<list::List>::downcast(out).expect("fresh list");
        Ok(Self {
            this,
            out,
            list,
            count: 0,
        })
    }

    /// Appends `this[start..end]` (the receiver's type, as `result_like` makes it).
    fn push(&mut self, rt: &mut Rt, start: usize, end: usize) -> PyResult<()> {
        let item = result_like(rt, self.this, &receiver(self.this).data()[start..end])?;
        list::append(rt, self.list, item)?;
        self.count += 1;
        Ok(())
    }
}
fn split_impl(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kw: Value,
    direction: Direction,
) -> PyResult<Value> {
    let function = match direction {
        Direction::Forward => "split",
        Direction::Reverse => "rsplit",
    };
    let a = bind(
        rt,
        function,
        args,
        kw,
        ["sep", "maxsplit"],
        2,
        [Value::NONE, Value::MISSING],
    )?;
    let max = if a[1].is_missing() {
        -1
    } else {
        ssize(rt, a[1])?
    };
    let limit = if max < 0 { usize::MAX } else { max as usize };
    let sep = if a[0].is_none() {
        None
    } else {
        Some(buffer(rt, a[0])?)
    };
    if sep.as_ref().is_some_and(|v| v.len() == 0) {
        return Err(rt.raise(Exc::ValueError, "empty separator"));
    }
    // The receiver is rooted by the caller, and no Python runs below: a bytearray's storage
    // neither moves nor changes while the parts are built, so `data` stays valid.
    let view = receiver(this);
    let data = view.data();
    let mut parts = Parts::new(rt, this)?;
    match direction {
        Direction::Forward => {
            let mut pos = 0;
            if let Some(sep) = sep {
                while parts.count < limit {
                    let Some(n) = find_bytes(&data[pos..], sep.data(), Direction::Forward) else {
                        break;
                    };
                    parts.push(rt, pos, pos + n)?;
                    pos += n + sep.len();
                }
                parts.push(rt, pos, data.len())?;
            } else {
                let ws = xutf::UnitSet::ASCII_WHITESPACE;
                pos += ws
                    .find_not::<xutf::Utf8>(&data[pos..])
                    .unwrap_or(data.len() - pos);
                while pos < data.len() {
                    let start = pos;
                    if parts.count == limit {
                        parts.push(rt, start, data.len())?;
                        break;
                    }
                    pos += ws
                        .find::<xutf::Utf8>(&data[pos..])
                        .unwrap_or(data.len() - pos);
                    parts.push(rt, start, pos)?;
                    pos += ws
                        .find_not::<xutf::Utf8>(&data[pos..])
                        .unwrap_or(data.len() - pos);
                }
            }
        }
        Direction::Reverse => {
            let mut end = data.len();
            if let Some(sep) = sep {
                while parts.count < limit {
                    let Some(n) = find_bytes(&data[..end], sep.data(), Direction::Reverse) else {
                        break;
                    };
                    parts.push(rt, n + sep.len(), end)?;
                    end = n;
                }
                parts.push(rt, 0, end)?;
            } else {
                let ws = xutf::UnitSet::ASCII_WHITESPACE;
                end = ws
                    .rfind_not::<xutf::Utf8>(&data[..end])
                    .map_or(0, |i| i + 1);
                while end > 0 {
                    let stop = end;
                    if parts.count == limit {
                        parts.push(rt, 0, stop)?;
                        break;
                    }
                    end = ws.rfind::<xutf::Utf8>(&data[..end]).map_or(0, |i| i + 1);
                    parts.push(rt, end, stop)?;
                    end = ws
                        .rfind_not::<xutf::Utf8>(&data[..end])
                        .map_or(0, |i| i + 1);
                }
            }
            list::reverse_range(rt, parts.list, 0, parts.count);
        }
    }
    Ok(parts.out)
}
pub(super) fn split(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    split_impl(rt, this, args, kw, Direction::Forward)
}
pub(super) fn rsplit(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    split_impl(rt, this, args, kw, Direction::Reverse)
}
pub(super) fn splitlines(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let a = bind(rt, "splitlines", args, kw, ["keepends"], 1, [Value::FALSE])?;
    let keep = number::truthy(rt, a[0])?;
    // As in `split_impl`: no Python runs while the parts are built.
    let view = receiver(this);
    let data = view.data();
    let mut parts = Parts::new(rt, this)?;
    for line in xutf::lines::<xutf::Utf8>(data, xutf::LineEnds::Universal) {
        let len = if keep {
            line.with_end().len()
        } else {
            line.text().len()
        };
        parts.push(rt, line.at(), line.at() + len)?;
    }
    Ok(parts.out)
}
fn partition_impl(rt: &mut Rt, this: Value, sep: Value, direction: Direction) -> PyResult<Value> {
    let separator = sep;
    let sep = buffer(rt, sep)?;
    if sep.len() == 0 {
        return Err(rt.raise(Exc::ValueError, "empty separator"));
    }
    let view = receiver(this);
    let len = view.len();
    let found = find_bytes(view.data(), sep.data(), direction);
    let spans = match found {
        Some(n) => [(0, n), (n, n + sep.len()), (n + sep.len(), len)],
        None => match direction {
            Direction::Forward => [(0, len), (len, len), (len, len)],
            Direction::Reverse => [(0, 0), (0, 0), (0, len)],
        },
    };
    let a = result_like(rt, this, &view.data()[spans[0].0..spans[0].1])?;
    let b = if found.is_some() && matches!(view, View::Bytes(_)) {
        separator
    } else {
        result_like(rt, this, &view.data()[spans[1].0..spans[1].1])?
    };
    let c = result_like(rt, this, &view.data()[spans[2].0..spans[2].1])?;
    tuple::from_slice(rt, &[a, b, c])
}

pub(super) fn trace_join(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[items] = args else {
        return None;
    };
    if !names.is_none() {
        return None;
    }
    join_exact(rt, this, items).transpose()
}

pub(super) fn partition(rt: &mut Rt, this: Value, sep: Value) -> PyResult<Value> {
    partition_impl(rt, this, sep, Direction::Forward)
}
pub(super) fn rpartition(rt: &mut Rt, this: Value, sep: Value) -> PyResult<Value> {
    partition_impl(rt, this, sep, Direction::Reverse)
}
/// `bytes.join` of an exact list or tuple of exact `bytes`: sized in one pass and copied
/// once into the result. `None` for anything else, which takes the general path.
fn join_exact(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Option<Value>> {
    let View::Bytes(separator) = receiver(this) else {
        return Ok(None);
    };
    let tuple = Gc::<Tuple>::exact(iterable);
    let list = Gc::<list::List>::exact(iterable);
    let parts = match (&tuple, &list) {
        (Some(items), _) => tuple::as_slice(items),
        // SAFETY: sizing and copying do not run Python or mutate the list.
        (None, Some(items)) => unsafe { list::items_slice(items) },
        (None, None) => return Ok(None),
    };
    let count = parts.len();
    let separator = super::as_bytes(&separator);
    let mut size = separator.len().checked_mul(count.saturating_sub(1));
    for &value in parts {
        if !rt.is_exact(value, BuiltinType::Bytes) {
            return Ok(None);
        }
        if count == 1 {
            // CPython returns a lone exact `bytes` item itself.
            return Ok(Some(value));
        }
        let chunk = Gc::<super::Bytes>::downcast(value).expect("exact bytes");
        size = size.and_then(|size| size.checked_add(super::as_bytes(&chunk).len()));
    }
    let size = size.ok_or_else(|| rt.raise(Exc::OverflowError, "join() result is too long"))?;
    // SAFETY: the rooted list or tuple cannot change between sizing and copying because
    // nothing runs Python. The separators and chunks fill exactly `size` bytes.
    let result = unsafe {
        super::from_fn_uninit(rt, size, |out| {
            let mut at = 0;
            let mut append = |data: &[u8]| {
                out[at..at + data.len()].write_copy_of_slice(data);
                at += data.len();
            };
            let chunk = |value| Gc::<super::Bytes>::downcast(value).expect("exact bytes");
            if separator.is_empty() {
                for &value in parts {
                    append(super::as_bytes(&chunk(value)));
                }
            } else if let Some((&first, rest)) = parts.split_first() {
                append(super::as_bytes(&chunk(first)));
                for &value in rest {
                    append(separator);
                    append(super::as_bytes(&chunk(value)));
                }
            }
        })
    };
    core::hint::black_box(iterable);
    core::hint::black_box(this);
    result.map(Some)
}

pub(super) fn join(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    if let Some(result) = join_exact(rt, this, iterable)? {
        return Ok(result);
    }
    // `PySequence_Fast(iterable, "can only join an iterable")`, as `str.join` words it.
    let iterator = match container::iter(rt, iterable) {
        Err(_)
            if rt.type_of(iterable).slot(Slot::Iter).is_none()
                && rt.type_of(iterable).slot(Slot::GetItem).is_none()
                && rt.catch(Exc::TypeError) =>
        {
            return Err(rt.raise(Exc::TypeError, "can only join an iterable"));
        }
        other => other?,
    };
    let parts = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(parts).expect("fresh list");
    list::extend_iterator(rt, items, iterable, iterator)?;
    let count = list::len(items);
    let mut chunks = Vec::with_capacity(count);
    let view = receiver(this);
    let mut size = view
        .len()
        .checked_mul(count.saturating_sub(1))
        .ok_or_else(|| rt.raise(Exc::OverflowError, "join() result is too long"))?;
    for i in 0..count {
        let key = int::from_i64(rt, i as i64)?;
        let item = list::getitem(rt, items, key)?;
        let Ok(part) = buffer(rt, item) else {
            rt.clear_exception();
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "sequence item {i}: expected a bytes-like object, {} found",
                    rt.type_name(item)
                ),
            ));
        };
        size = size
            .checked_add(part.len())
            .ok_or_else(|| rt.raise(Exc::OverflowError, "join() result is too long"))?;
        chunks.push(part.data().to_vec());
    }
    let mut out = Vec::new();
    out.try_reserve_exact(size)
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    for (i, chunk) in chunks.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(view.data());
        }
        out.extend_from_slice(chunk);
    }
    result_like(rt, this, &out)
}
/// `replace(old, new, /, count=-1)` (3.15: `count` may be passed by keyword).
pub(super) fn replace(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let keywords = typeops::keyword_count(kw);
    let positional = args.len() - keywords;
    if args.len() > 3 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("replace() takes at most 3 arguments ({} given)", args.len()),
        ));
    }
    if positional < 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!("replace() takes at least 2 positional arguments ({positional} given)"),
        ));
    }
    let mut count = args.get(2).copied().filter(|_| positional == 3);
    if let Some(names) = Gc::<Tuple>::downcast(kw) {
        for index in 0..keywords {
            let name = Gc::<Str>::downcast(tuple::item(names, index)).expect("keyword names");
            if name.to_string() != "count" {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("replace() got an unexpected keyword argument '{}'", *name),
                ));
            }
            count = Some(args[positional + index]);
        }
    }
    let a = [args[0], args[1]];
    let count = match count {
        Some(count) => ssize(rt, count)?,
        None => -1,
    };
    let limit = if count < 0 {
        usize::MAX
    } else {
        count as usize
    };
    let old = buffer(rt, a[0])?;
    let new = buffer(rt, a[1])?;
    let view = receiver(this);
    let data = view.data();
    let changes = if old.data() == new.data() {
        // Replacing anything by itself changes nothing.
        0
    } else if old.len() == 0 {
        limit.min(data.len() + 1)
    } else {
        let mut pos = 0;
        let mut count = 0;
        while count < limit {
            let Some(found) = find_bytes(&data[pos..], old.data(), Direction::Forward) else {
                break;
            };
            pos += found + old.len();
            count += 1;
        }
        count
    };
    if changes == 0 {
        return result_like(rt, this, data);
    }
    let len = new
        .len()
        .checked_mul(changes)
        .and_then(|n| n.checked_add(data.len() - old.len() * changes))
        .filter(|n| isize::try_from(*n).is_ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "replace bytes is too long"))?;
    build(rt, this, len, |out| {
        let mut written = 0;
        let mut copy = |part: &[u8]| {
            out[written..written + part.len()].copy_from_slice(part);
            written += part.len();
        };
        let mut pos = 0;
        if old.len() == 0 {
            for _ in 0..changes {
                copy(new.data());
                if pos < data.len() {
                    copy(&data[pos..=pos]);
                    pos += 1;
                }
            }
        } else {
            for _ in 0..changes {
                let found = find_bytes(&data[pos..], old.data(), Direction::Forward)
                    .expect("counted match");
                copy(&data[pos..pos + found]);
                copy(new.data());
                pos += found + old.len();
            }
        }
        copy(&data[pos..]);
    })
}

#[derive(Clone, Copy)]
enum Align {
    Left,
    Right,
    Center,
}
fn justify(rt: &mut Rt, this: Value, args: &[Value], align: Align) -> PyResult<Value> {
    let function = match align {
        Align::Left => "ljust",
        Align::Right => "rjust",
        Align::Center => "center",
    };
    let width = ssize(rt, args[0])?.max(0) as usize;
    let fill = if args.len() == 1 {
        b' '
    } else {
        let Some(view) = View::of(args[1]) else {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{function}() argument 2 must be a byte string of length 1, not {}",
                    rt.arg_type_name(args[1])
                ),
            ));
        };
        if view.len() != 1 {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{function}(): argument 2 must be a byte string of length 1, not a {} \
                     object of length {}",
                    rt.type_name(args[1]),
                    view.len()
                ),
            ));
        }
        view.data()[0]
    };
    let view = receiver(this);
    let pad = width.saturating_sub(view.len());
    if pad == 0 {
        return result_like(rt, this, view.data());
    }
    let left = match align {
        Align::Left => 0,
        Align::Right => pad,
        Align::Center => pad / 2 + (pad & width & 1),
    };
    let n = view.len() + pad;
    build(rt, this, n, |out| {
        out.fill(fill);
        out[left..left + view.len()].copy_from_slice(view.data());
    })
}
pub(super) fn center(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    justify(rt, this, args, Align::Center)
}
pub(super) fn ljust(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    justify(rt, this, args, Align::Left)
}
pub(super) fn rjust(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    justify(rt, this, args, Align::Right)
}
pub(super) fn zfill(rt: &mut Rt, this: Value, width: Value) -> PyResult<Value> {
    let width = ssize(rt, width)?.max(0) as usize;
    let view = receiver(this);
    let data = view.data();
    let pad = width.saturating_sub(data.len());
    if pad == 0 {
        return result_like(rt, this, data);
    }
    let sign = usize::from(data.first().is_some_and(|b| matches!(b, b'+' | b'-')));
    build(rt, this, data.len() + pad, |out| {
        out[..sign].copy_from_slice(&data[..sign]);
        out[sign..sign + pad].fill(b'0');
        out[sign + pad..].copy_from_slice(&data[sign..]);
    })
}
pub(super) fn expandtabs(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let a = bind(rt, "expandtabs", args, kw, ["tabsize"], 1, [Value::MISSING])?;
    let size = if a[0].is_missing() {
        8
    } else {
        c_int(rt, a[0])?
    }
    .max(0) as usize;
    let view = receiver(this);
    let data = view.data();
    let mut len = 0_usize;
    let mut tabs = false;
    let counted = expand_tabs(data, size, |run, spaces| {
        tabs |= spaces.is_some();
        len = len.checked_add(run.len())?.checked_add(spaces.unwrap_or(0))?;
        isize::try_from(len).is_ok().then_some(())
    });
    if counted.is_none() {
        return Err(rt.raise(Exc::OverflowError, "result too long"));
    }
    if !tabs {
        return result_like(rt, this, data);
    }
    // SAFETY: the same walk writes exactly the `len` bytes it counted above.
    unsafe {
        build_uninit(rt, this, len, |out| {
            let mut at = 0;
            expand_tabs(data, size, |run, spaces| {
                out[at..at + run.len()].write_copy_of_slice(run);
                at += run.len();
                for slot in &mut out[at..at + spaces.unwrap_or(0)] {
                    slot.write(b' ');
                }
                at += spaces.unwrap_or(0);
                Some(())
            });
        })
    }
}
/// Walks `expandtabs(size)` of `data` until `emit` returns `None`: each run before a tab (line
/// ends included) with `Some` of the spaces replacing that tab, then the rest with `None`.
fn expand_tabs(
    data: &[u8],
    size: usize,
    mut emit: impl FnMut(&[u8], Option<usize>) -> Option<()>,
) -> Option<()> {
    const TAB: xutf::UnitSet = xutf::UnitSet::new(b"\t");
    const LINE_END: xutf::UnitSet = xutf::UnitSet::new(b"\r\n");
    let mut column = 0;
    let mut rest = data;
    while let Some(tab) = TAB.find::<xutf::Utf8>(rest) {
        let run = &rest[..tab];
        column = match LINE_END.rfind::<xutf::Utf8>(run) {
            Some(end) => run.len() - end - 1,
            None => column + run.len(),
        };
        let spaces = if size == 0 { 0 } else { size - column % size };
        column += spaces;
        emit(run, Some(spaces))?;
        rest = &rest[tab + 1..];
    }
    emit(rest, None)
}

pub(super) fn maketrans(rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    let from = buffer(rt, args[0])?;
    let to = buffer(rt, args[1])?;
    if from.len() != to.len() {
        return Err(rt.raise(Exc::ValueError, "maketrans arguments must have same length"));
    }
    let mut table = [0_u8; 256];
    for (i, b) in table.iter_mut().enumerate() {
        *b = i as u8;
    }
    for (&a, &b) in from.data().iter().zip(to.data()) {
        table[usize::from(a)] = b;
    }
    from_bytes(rt, &table)
}
pub(super) fn translate(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    if args.is_empty() {
        return Err(rt.raise(
            Exc::TypeError,
            "translate() takes at least 1 positional argument (0 given)",
        ));
    }
    let a = bind(
        rt,
        "translate",
        args,
        kw,
        ["table", "delete"],
        2,
        [Value::MISSING, Value::MISSING],
    )?;
    if a[0].is_missing() {
        return Err(rt.raise(
            Exc::TypeError,
            "translate() missing required argument 'table' (pos 1)",
        ));
    }
    let table = if a[0].is_none() {
        None
    } else {
        Some(buffer(rt, a[0])?)
    };
    if table.as_ref().is_some_and(|v| v.len() != 256) {
        return Err(rt.raise(
            Exc::ValueError,
            "translation table must be 256 characters long",
        ));
    }
    let delete = if a[1].is_missing() {
        None
    } else {
        Some(buffer(rt, a[1])?)
    };
    let view = receiver(this);
    // One table lookup per byte: the translation (identity without a table) and whether the
    // byte is deleted.
    let mut map = [0_u8; 256];
    match &table {
        Some(table) => map.copy_from_slice(table.data()),
        None => {
            for (slot, b) in map.iter_mut().zip(0..=u8::MAX) {
                *slot = b;
            }
        }
    }
    let mut deleted = [false; 256];
    if let Some(delete) = &delete {
        for &b in delete.data() {
            deleted[usize::from(b)] = true;
        }
    }
    let input = view.data();
    let changed = |&b: &u8| deleted[usize::from(b)] || map[usize::from(b)] != b;
    let Some(first) = input.iter().position(changed) else {
        return result_like(rt, this, input);
    };
    if delete.is_some() && Gc::<ByteArray>::downcast(this).is_some() {
        let out = rt.alloc::<ByteArray>(rt.ty(BuiltinType::ByteArray), size_of::<ByteArray>())?;
        reserve(rt, out, input.len())?;
        let data = out.data.get();
        // SAFETY: the unchanged prefix fits the fresh storage, which nothing else refers to.
        unsafe { core::ptr::copy_nonoverlapping(input.as_ptr(), data, first) };
        let mut len = first;
        for &b in &input[first..] {
            let i = usize::from(b);
            if !deleted[i] {
                // SAFETY: each input byte writes at most one byte into fresh storage.
                unsafe { data.add(len).write(map[i]) };
                len += 1;
            }
        }
        if len == 0 {
            out.discard(rt);
        } else {
            out.set_len(len);
        }
        core::hint::black_box(this);
        return Ok(out.value(rt));
    }
    let rest = &input[first..];
    let len = if delete.is_some() {
        first + rest.iter().filter(|&&b| !deleted[usize::from(b)]).count()
    } else {
        input.len()
    };
    // SAFETY: the unchanged prefix and the translated rest write all `len` bytes.
    unsafe {
        build_uninit(rt, this, len, |out| {
            let (head, tail) = out.split_at_mut(first);
            head.write_copy_of_slice(&input[..first]);
            if delete.is_some() {
                let kept = rest.iter().filter(|&&b| !deleted[usize::from(b)]);
                for (slot, &b) in tail.iter_mut().zip(kept) {
                    slot.write(map[usize::from(b)]);
                }
            } else {
                for (slot, &b) in tail.iter_mut().zip(rest) {
                    slot.write(map[usize::from(b)]);
                }
            }
        })
    }
}
enum HexInput {
    Text(Gc<Str>),
    Binary(ArgumentBuffer),
}
impl HexInput {
    fn len(&self) -> usize {
        match self {
            Self::Text(s) => string::len(*s),
            Self::Binary(v) => v.len(),
        }
    }
    fn at(&self, index: usize) -> u32 {
        match self {
            Self::Text(s) => string::code_point_at(*s, index),
            Self::Binary(v) => u32::from(v.data()[index]),
        }
    }
}
/// Hex digit values by byte, 0xff for anything else: no branch on the digit's case.
const HEX_VALUES: [u8; 256] = {
    let mut table = [0xff_u8; 256];
    let mut byte: u8 = 0;
    loop {
        table[byte as usize] = match byte {
            b'0'..=b'9' => byte - b'0',
            b'A'..=b'F' => byte - b'A' + 10,
            b'a'..=b'f' => byte - b'a' + 10,
            _ => 0xff,
        };
        if byte == u8::MAX {
            break;
        }
        byte += 1;
    }
    table
};
pub(super) fn fromhex(rt: &mut Rt, class: Value, source: Value) -> PyResult<Value> {
    let data = if let Some(text) = Gc::<Str>::downcast(source) {
        HexInput::Text(text)
    } else if super::has_buffer(rt, source)? {
        HexInput::Binary(buffer(rt, source)?)
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "fromhex() argument must be str or bytes-like, not {}",
                rt.type_name(source)
            ),
        ));
    };
    let digit = |cp: u32| match cp {
        48..=57 => Some((cp - 48) as u8),
        65..=70 => Some((cp - 55) as u8),
        97..=102 => Some((cp - 87) as u8),
        _ => None,
    };
    // Latin-1 text and binary input are read as bytes, without a width dispatch per digit.
    let units = match &data {
        HexInput::Text(text) => string::narrow_units(text),
        HexInput::Binary(buffer) => Some(buffer.data()),
    };
    // A short run of digit pairs without whitespace into an exact `bytes`, the common call:
    // decoded on the stack, with no buffer of its own.
    const SHORT: usize = 256;
    if let Some(units) = units
        && units.len() % 2 == 0
        && units.len() <= 2 * SHORT
        && Gc::<Type>::downcast(class) == Some(rt.ty(BuiltinType::Bytes))
    {
        let mut scratch = [0_u8; SHORT];
        let mut whole = true;
        for (slot, pair) in scratch.iter_mut().zip(units.as_chunks::<2>().0) {
            let (high, low) = (HEX_VALUES[usize::from(pair[0])], HEX_VALUES[usize::from(pair[1])]);
            if (high | low) > 15 {
                whole = false;
                break;
            }
            *slot = (high << 4) | low;
        }
        if whole {
            return from_bytes(rt, &scratch[..units.len() / 2]);
        }
    }
    let mut out = byte_vec(rt, data.len() / 2)?;
    let at = |index: usize| match units {
        Some(units) => u32::from(units[index]),
        None => data.at(index),
    };
    let mut i = 0;
    // Pairs of hex digits without whitespace, the common case, in a tight loop; anything
    // else continues below one code point at a time.
    if let Some(units) = units {
        while let [high, low, ..] = units[i..] {
            let (high, low) = (HEX_VALUES[usize::from(high)], HEX_VALUES[usize::from(low)]);
            if (high | low) > 15 {
                break;
            }
            out.push((high << 4) | low);
            i += 2;
        }
    }
    while i < data.len() {
        let cp = at(i);
        if cp < 128 && whitespace(cp as u8) {
            i += 1;
            continue;
        }
        let Some(high) = digit(cp) else {
            return Err(rt.raise(
                Exc::ValueError,
                format_args!("non-hexadecimal number found in fromhex() arg at position {i}"),
            ));
        };
        i += 1;
        if i >= data.len() {
            // CPython's `_PyBytes_FromHex`: a high digit with nothing after it.
            return Err(rt.raise(
                Exc::ValueError,
                "fromhex() arg must contain an even number of hexadecimal digits",
            ));
        }
        let Some(low) = digit(at(i)) else {
            return Err(rt.raise(
                Exc::ValueError,
                format_args!("non-hexadecimal number found in fromhex() arg at position {i}"),
            ));
        };
        out.push((high << 4) | low);
        i += 1;
    }
    let ty = Gc::<Type>::downcast(class).expect("class receiver");
    if ty.layout().kind == Some(ObjKind::ByteArray) {
        array_new(rt, ty, &out)
    } else if ty == rt.ty(BuiltinType::Bytes) {
        from_bytes(rt, &out)
    } else {
        alloc_bytes(rt, ty, &out)
    }
}
pub(super) fn hex(rt: &mut Rt, this: Value, args: &[Value], kw: Value) -> PyResult<Value> {
    let a = bind(
        rt,
        "hex",
        args,
        kw,
        ["sep", "bytes_per_sep"],
        2,
        [Value::MISSING; 2],
    )?;
    let group = if a[1].is_missing() {
        1
    } else {
        ssize(rt, a[1])?
    };
    let sep = if a[0].is_missing() {
        None
    } else {
        // CPython's `_Py_strhex_impl` order: the length (any sized object), then the type.
        if container::len(rt, a[0])? != 1 {
            return Err(rt.raise(Exc::ValueError, "sep must be length 1."));
        }
        // A subclass's `__len__` may disagree with the storage: read the first unit only
        // when it exists.
        let cp = if let Some(text) = Gc::<Str>::downcast(a[0]) {
            if string::len(text) == 0 {
                return Err(rt.raise(Exc::ValueError, "sep must be length 1."));
            }
            string::code_point_at(text, 0)
        } else if let Some(view) = View::of(a[0])
            && matches!(view, View::Bytes(_))
        {
            let Some(&first) = view.data().first() else {
                return Err(rt.raise(Exc::ValueError, "sep must be length 1."));
            };
            u32::from(first)
        } else {
            return Err(rt.raise(Exc::TypeError, "sep must be str or bytes."));
        };
        if cp > 127 {
            return Err(rt.raise(Exc::ValueError, "sep must be ASCII."));
        }
        Some(char::from(cp as u8))
    };
    let view = receiver(this);
    if sep.is_none() || group == 0 {
        let length = view
            .len()
            .checked_mul(2)
            .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
        let result = string::from_ascii_fn(rt, length, |out| {
            // Within both lengths, as the pairwise loop this replaced was.
            let data = view.data();
            let count = data.len().min(out.len() / 2);
            crate::hex::encode_lower(&data[..count], &mut out[..count * 2]);
        });
        core::hint::black_box(this);
        return result;
    }
    let mut out = String::with_capacity(view.len() * 3);
    for (i, &b) in view.data().iter().enumerate() {
        if i > 0
            && group != 0
            && let Some(sep) = sep
        {
            let n = if group > 0 { view.len() - i } else { i };
            if n % group.unsigned_abs() as usize == 0 {
                out.push(sep);
            }
        }
        push_hex(&mut out, b);
    }
    string::from_str(rt, &out)
}
