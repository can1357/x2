use abi::Value;

use crate::{Exc, Gc, PyResult, Rt, Slot, int, number, tuple};

use super::{Builder, Str, code_points, exact, len, receiver, substring};

#[derive(Clone, Copy)]
/// Select the first or last occurrence without boolean mode parameters.
pub(super) enum Direction {
    /// Search from the beginning.
    Forward,
    /// Search from the end.
    Reverse,
}

/// A view of the PEP 393 payload as raw code units, never decoded as UTF.
pub(super) enum Units<'a> {
    Narrow(&'a [u8]),
    Two(&'a [u16]),
    Four(&'a [u32]),
}

pub(super) fn units(text: &Str) -> Units<'_> {
    let length = text.length.get();
    // SAFETY: the immutable payload is initialized and aligned for its width,
    // and the returned slice cannot outlive the string.
    unsafe {
        match text.width() {
            1 => Units::Narrow(core::slice::from_raw_parts(text.payload(), length)),
            2 => Units::Two(core::slice::from_raw_parts(text.payload().cast(), length)),
            _ => Units::Four(core::slice::from_raw_parts(text.payload().cast(), length)),
        }
    }
}

/// Search a code-point interval using raw-unit search for equal-width strings.
pub(super) fn find_range(
    text: Gc<Str>,
    needle: Gc<Str>,
    start: usize,
    end: usize,
    direction: Direction,
) -> Option<usize> {
    if start > end || end > len(text) || len(needle) > end - start {
        return None;
    }
    if let (Some(haystack), Some(needle)) = (text.narrow(), needle.narrow()) {
        let haystack = &haystack[start..end];
        return match direction {
            Direction::Forward => memchr::memmem::find(haystack, needle),
            Direction::Reverse => memchr::memmem::rfind(haystack, needle),
        }
        .map(|index| start + index);
    }
    macro_rules! wide_search {
        ($haystack:expr, $needle:expr, $encoding:ty) => {{
            let haystack = &$haystack[start..end];
            match direction {
                Direction::Forward => xutf::find::<$encoding>(haystack, $needle),
                Direction::Reverse => xutf::rfind::<$encoding>(haystack, $needle),
            }
            .map(|index| start + index)
        }};
    }
    match (units(&text), units(&needle)) {
        (Units::Two(haystack), Units::Two(needle)) => {
            return wide_search!(haystack, needle, xutf::Utf16<false>);
        }
        (Units::Four(haystack), Units::Four(needle)) => {
            return wide_search!(haystack, needle, xutf::Utf32<false>);
        }
        _ => {}
    }
    let matches = |index: usize| {
        (0..len(needle)).all(|offset| text.point(index + offset) == needle.point(offset))
    };
    let mut range = start..=end - len(needle);
    match direction {
        Direction::Forward => range.find(|&index| matches(index)),
        Direction::Reverse => range.rev().find(|&index| matches(index)),
    }
}

fn endpoint(rt: &mut Rt, value: Value, length: usize, default: usize) -> PyResult<usize> {
    if value.is_none() || value.is_missing() {
        return Ok(default);
    }
    if !value.is_int_or_bool()
        && !value.is_bigint()
        && rt.type_of(value).slot(Slot::Index).is_none()
    {
        return Err(rt.raise(
            Exc::TypeError,
            "slice indices must be integers or None or have an __index__ method",
        ));
    }
    let value = number::index_isize(rt, value, None)?;
    Ok(if value < 0 {
        value.saturating_add(length as isize).max(0) as usize
    } else {
        value as usize
    })
}

fn bounds(rt: &mut Rt, text: Gc<Str>, args: &[Value]) -> PyResult<(usize, usize)> {
    let start = endpoint(
        rt,
        args.get(1).copied().unwrap_or(Value::MISSING),
        len(text),
        0,
    )?;
    let end = endpoint(
        rt,
        args.get(2).copied().unwrap_or(Value::MISSING),
        len(text),
        len(text),
    )?
    .min(len(text));
    Ok((start, end))
}

fn needle(rt: &mut Rt, value: Value, method: &str) -> PyResult<Gc<Str>> {
    Gc::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "{method}() argument 1 must be str, not {}",
                super::argument_type(rt, value)
            ),
        )
    })
}

#[derive(Clone, Copy)]
enum Missing {
    Sentinel,
    Raise,
}

fn search(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    method: &str,
    direction: Direction,
    missing: Missing,
) -> PyResult<Value> {
    let text = receiver(this);
    let needle = needle(rt, args[0], method)?;
    let (start, end) = bounds(rt, text, args)?;
    let found = find_range(text, needle, start, end, direction);
    if matches!(missing, Missing::Raise) && found.is_none() {
        return Err(rt.raise(Exc::ValueError, "substring not found"));
    }
    int::from_i64(rt, found.map_or(-1, |index| index as i64))
}

/// Native find method.
pub(super) fn find(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(
        rt,
        this,
        args,
        "find",
        Direction::Forward,
        Missing::Sentinel,
    )
}
/// Native reverse-find method.
pub(super) fn rfind(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(
        rt,
        this,
        args,
        "rfind",
        Direction::Reverse,
        Missing::Sentinel,
    )
}
/// Native index method, raising for absent substrings.
pub(super) fn index(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, "index", Direction::Forward, Missing::Raise)
}
/// Native reverse-index method.
pub(super) fn rindex(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    search(rt, this, args, "rindex", Direction::Reverse, Missing::Raise)
}

/// Count non-overlapping matches, including empty-needle boundary semantics.
pub(super) fn count(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let text = receiver(this);
    let needle = needle(rt, args[0], "count")?;
    let (mut start, end) = bounds(rt, text, args)?;
    if start > end {
        return int::from_i64(rt, 0);
    }
    if len(needle) == 0 {
        return int::from_i64(rt, (end - start + 1) as i64);
    }
    let mut count = 0;
    while let Some(found) = find_range(text, needle, start, end, Direction::Forward) {
        count += 1;
        start = found + len(needle);
    }
    int::from_i64(rt, count)
}

fn affix_matches(
    text: Gc<Str>,
    affix: Gc<Str>,
    start: usize,
    end: usize,
    direction: Direction,
) -> bool {
    if start > end || len(affix) > end - start {
        return false;
    }
    let offset = match direction {
        Direction::Forward => start,
        Direction::Reverse => end - len(affix),
    };
    (0..len(affix)).all(|index| text.point(offset + index) == affix.point(index))
}

fn affix(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    method: &str,
    direction: Direction,
) -> PyResult<Value> {
    let text = receiver(this);
    let (start, end) = bounds(rt, text, args)?;
    if let Some(affixes) = Gc::<tuple::Tuple>::downcast(args[0]) {
        for index in 0..tuple::len(affixes) {
            let key = int::from_i64(rt, index as i64)?;
            let value = tuple::getitem(rt, affixes, key)?;
            let Some(affix) = Gc::<Str>::downcast(value) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "tuple for {method} must only contain str, not {}",
                        rt.type_name(value)
                    ),
                ));
            };
            if affix_matches(text, affix, start, end, direction) {
                return Ok(Value::TRUE);
            }
        }
        return Ok(Value::FALSE);
    }
    let Some(affix) = Gc::<Str>::downcast(args[0]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "{method} first arg must be str or a tuple of str, not {}",
                rt.type_name(args[0])
            ),
        ));
    };
    Ok(Value::from_bool(affix_matches(
        text, affix, start, end, direction,
    )))
}
/// Test a prefix or a lazily validated tuple of prefixes.
pub(super) fn startswith(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    affix(rt, this, args, "startswith", Direction::Forward)
}
/// Test a suffix or a lazily validated tuple of suffixes.
pub(super) fn endswith(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    affix(rt, this, args, "endswith", Direction::Reverse)
}

fn remove(rt: &mut Rt, this: Value, value: Value, direction: Direction) -> PyResult<Value> {
    let text = receiver(this);
    let method = match direction {
        Direction::Forward => "removeprefix",
        Direction::Reverse => "removesuffix",
    };
    let affix = Gc::<Str>::downcast(value).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "{method}() argument must be str, not {}",
                super::argument_type(rt, value)
            ),
        )
    })?;
    if affix_matches(text, affix, 0, len(text), direction) {
        match direction {
            Direction::Forward => substring(rt, text, len(affix), len(text)),
            Direction::Reverse => substring(rt, text, 0, len(text) - len(affix)),
        }
    } else {
        exact(rt, text)
    }
}
/// Remove one matching prefix.
pub(super) fn removeprefix(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    remove(rt, this, value, Direction::Forward)
}
/// Remove one matching suffix, without treating an empty suffix as a slice endpoint.
pub(super) fn removesuffix(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    remove(rt, this, value, Direction::Reverse)
}

/// Replace disjoint occurrences, accepting count as a positional or keyword argument.
pub(super) fn replace(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    let args =
        super::methods::arguments(rt, args, kwnames, "replace", &["old", "new", "count"], 2, 2)?;
    let old = needle(rt, args[0], "replace")?;
    let new = Gc::<Str>::downcast(args[1]).ok_or_else(|| {
        rt.raise(
            Exc::TypeError,
            format_args!(
                "replace() argument 2 must be str, not {}",
                super::argument_type(rt, args[1])
            ),
        )
    })?;
    let maximum = if args[2].is_missing() {
        -1
    } else {
        super::methods::ssize(rt, args[2])?
    };
    let mut remaining = if maximum < 0 {
        usize::MAX
    } else {
        maximum as usize
    };
    let text = receiver(this);
    if remaining == 0 || super::eq(old, new) {
        return exact(rt, text);
    }
    let first = if len(old) == 0 {
        None
    } else {
        find_range(text, old, 0, len(text), Direction::Forward)
    };
    if len(old) != 0 && first.is_none() {
        return exact(rt, text);
    }
    let mut result = Builder::new();
    if len(old) == 0 {
        for position in 0..=len(text) {
            if remaining > 0 {
                result.extend(rt, code_points(new))?;
                remaining -= 1;
            }
            if position < len(text) {
                result.push(rt, text.point(position))?;
            }
        }
    } else {
        let mut position = 0;
        let mut next = first;
        while remaining > 0 {
            let Some(found) = next else {
                break;
            };
            result.extend(rt, (position..found).map(|index| text.point(index)))?;
            result.extend(rt, code_points(new))?;
            position = found + len(old);
            remaining -= 1;
            if remaining > 0 {
                next = find_range(text, old, position, len(text), Direction::Forward);
            }
        }
        result.extend(rt, (position..len(text)).map(|index| text.point(index)))?;
    }
    result.finish(rt)
}
