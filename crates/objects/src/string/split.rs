use core::convert::Infallible;

use abi::Value;

use super::search::{DenseHits, Direction, Units, count_range, find_range, leftmost, occurrences, units};
use super::{Str, code_points, len, receiver, substring};
use crate::runtime::try_rooted;
use crate::{ErrArg, Exc, Gc, PyResult, Raised, Rt, Slot, list, number, tuple};

// Python's whitespace set restricted to Latin-1, not ASCII's isspace set.
const LATIN1_WHITESPACE: xutf::UnitSet =
    xutf::UnitSet::new(b"\t\n\x0b\x0c\r\x1c\x1d\x1e\x1f \x85\xa0");
const LATIN1_LINE_ENDS: xutf::UnitSet = xutf::UnitSet::new(b"\n\x0b\x0c\r\x1c\x1d\x1e\x85");

#[derive(Clone, Copy)]
enum Separator {
    Optional,
    Required,
}

fn separator(rt: &mut Rt, value: Value, policy: Separator) -> PyResult<Option<Gc<Str>>> {
    if matches!(policy, Separator::Optional) && (value.is_none() || value.is_missing()) {
        return Ok(None);
    }
    let Some(separator) = Gc::<Str>::downcast(value) else {
        let message = if matches!(policy, Separator::Optional) {
            format!("must be str or None, not {}", rt.type_name(value))
        } else {
            format!("must be str, not {}", rt.type_name(value))
        };
        return Err(rt.raise(Exc::TypeError, message));
    };
    if len(separator) == 0 {
        return Err(rt.raise(Exc::ValueError, "empty separator"));
    }
    Ok(Some(separator))
}

fn add_range(
    rt: &mut Rt,
    ranges: &mut Vec<(usize, usize)>,
    start: usize,
    end: usize,
) -> PyResult<()> {
    ranges
        .try_reserve(1)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    ranges.push((start, end));
    Ok(())
}

/// A new, exactly presized list of the substrings of `text` at code-point `ranges`.
fn range_list(rt: &mut Rt, text: Gc<Str>, ranges: &[(usize, usize)]) -> PyResult<Value> {
    let list = list::with_capacity(rt, ranges.len())?;
    for &(start, end) in ranges {
        let item = substring(rt, text, start, end)?;
        list::append(rt, list, item)?;
    }
    Ok(list.value(rt))
}

/// `text.split(None, maxsplit)` of a width-1 string from the left, `remaining` being the
/// split limit: one pass counts the whitespace-separated fields, a second fills the exactly
/// presized list. The last field the limit allows runs to the end of the text.
fn split_narrow_words(
    rt: &mut Rt,
    text: Gc<Str>,
    input: &[u8],
    remaining: usize,
) -> PyResult<Value> {
    let count = count_words(input).min(remaining.saturating_add(1));
    let list = list::with_capacity(rt, count)?;
    for (index, (start, field)) in LATIN1_WHITESPACE.fields::<xutf::Utf8>(input).enumerate() {
        let last = index == remaining;
        let end = if last {
            input.len()
        } else {
            start + field.len()
        };
        let item = super::narrow_substring(rt, text, input, start, end)?;
        list::append(rt, list, item)?;
        if last {
            break;
        }
    }
    Ok(list.value(rt))
}

/// The length of `text.split()` without making its list or fields.
pub fn split_word_count(text: Gc<Str>) -> usize {
    if let Some(input) = text.narrow() {
        return count_words(input);
    }
    let mut count = 0;
    let mut in_field = false;
    for point in code_points(text) {
        let field = !unicode::is_whitespace(point);
        count += usize::from(field && !in_field);
        in_field = field;
    }
    count
}

/// [`LATIN1_WHITESPACE`] membership without a table or branch, so loops over it vectorise.
#[inline(always)]
const fn latin1_space(unit: u8) -> bool {
    ((unit.wrapping_sub(b'\t') < 5) as u8
        | (unit.wrapping_sub(0x1C) < 5) as u8
        | (unit == 0x85) as u8
        | (unit == 0xA0) as u8)
        != 0
}

/// The number of maximal non-whitespace runs in Latin-1 `input`: the units that start one,
/// counted branch-free in blocks of 255 so the per-block sum fits a byte lane.
fn count_words(input: &[u8]) -> usize {
    let Some(&first) = input.first() else {
        return 0;
    };
    let mut count = usize::from(!latin1_space(first));
    for (before, after) in input.chunks(255).zip(input[1..].chunks(255)) {
        let starts = before
            .iter()
            .zip(after)
            .fold(0_u8, |sum, (&previous, &unit)| {
                sum + (u8::from(latin1_space(previous)) & u8::from(!latin1_space(unit)))
            });
        count += usize::from(starts);
    }
    count
}

/// The code-point ranges of `text.rsplit(None, maxsplit)` of a width-1 string, in text
/// order; the first range the limit `remaining` allows starts at the beginning.
fn rsplit_narrow_ranges(
    rt: &mut Rt,
    input: &[u8],
    mut remaining: usize,
) -> PyResult<Vec<(usize, usize)>> {
    let space = |unit: u8| LATIN1_WHITESPACE.contains(u32::from(unit));
    let mut ranges = Vec::new();
    let mut end = input.len();
    while end > 0 && space(input[end - 1]) {
        end -= 1;
    }
    while end > 0 {
        if remaining == 0 {
            add_range(rt, &mut ranges, 0, end)?;
            break;
        }
        let mut start = end;
        while start > 0 && !space(input[start - 1]) {
            start -= 1;
        }
        add_range(rt, &mut ranges, start, end)?;
        end = start;
        while end > 0 && space(input[end - 1]) {
            end -= 1;
        }
        remaining -= 1;
    }
    ranges.reverse();
    Ok(ranges)
}

/// The code-point ranges of `text.split(None, maxsplit)` or `text.rsplit(None, maxsplit)`
/// of a wider string, in text order, using the complete Unicode whitespace set.
#[inline(never)]
fn split_wide_ranges(
    rt: &mut Rt,
    text: Gc<Str>,
    maximum: usize,
    direction: Direction,
) -> PyResult<Vec<(usize, usize)>> {
    let mut ranges = Vec::new();
    let mut remaining = maximum;
    match direction {
        Direction::Forward => {
            let mut start = 0;
            while start < len(text) && unicode::is_whitespace(text.point(start)) {
                start += 1;
            }
            while start < len(text) {
                if remaining == 0 {
                    add_range(rt, &mut ranges, start, len(text))?;
                    break;
                }
                let mut end = start;
                while end < len(text) && !unicode::is_whitespace(text.point(end)) {
                    end += 1;
                }
                add_range(rt, &mut ranges, start, end)?;
                start = end;
                while start < len(text) && unicode::is_whitespace(text.point(start)) {
                    start += 1;
                }
                remaining -= 1;
            }
        }
        Direction::Reverse => {
            let mut end = len(text);
            while end > 0 && unicode::is_whitespace(text.point(end - 1)) {
                end -= 1;
            }
            while end > 0 {
                if remaining == 0 {
                    add_range(rt, &mut ranges, 0, end)?;
                    break;
                }
                let mut start = end;
                while start > 0 && !unicode::is_whitespace(text.point(start - 1)) {
                    start -= 1;
                }
                add_range(rt, &mut ranges, start, end)?;
                end = start;
                while end > 0 && unicode::is_whitespace(text.point(end - 1)) {
                    end -= 1;
                }
                remaining -= 1;
            }
            ranges.reverse();
        }
    }
    Ok(ranges)
}

fn split_method(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
    direction: Direction,
) -> PyResult<Value> {
    let method = match direction {
        Direction::Forward => "split",
        Direction::Reverse => "rsplit",
    };
    let args = super::methods::arguments(rt, args, kwnames, method, &["sep", "maxsplit"], 0, 0)?;
    let maximum = if args[1].is_missing() {
        -1
    } else {
        super::methods::ssize(rt, args[1])?
    };
    let sep = separator(rt, args[0], Separator::Optional)?;
    let remaining = if maximum < 0 {
        usize::MAX
    } else {
        maximum as usize
    };
    let text = receiver(this);
    let Some(sep) = sep else {
        let ranges = if let Some(input) = text.narrow() {
            if matches!(direction, Direction::Forward) || remaining == usize::MAX {
                // Without a limit, both directions cut at the same places.
                return split_narrow_words(rt, text, input, remaining);
            }
            rsplit_narrow_ranges(rt, input, remaining)?
        } else {
            split_wide_ranges(rt, text, remaining, direction)?
        };
        return range_list(rt, text, &ranges);
    };
    if matches!(direction, Direction::Forward) || (remaining == usize::MAX && len(sep) == 1) {
        // One-character separators never overlap, so without a limit both directions cut
        // at the same places.
        return split_cuts(rt, text, sep, remaining);
    }
    let ranges = rsplit_sep_ranges(rt, text, sep, remaining)?;
    range_list(rt, text, &ranges)
}

/// The code-point ranges of `text.rsplit(sep, maxsplit)` with a split limit `remaining` or a
/// longer separator, in text order.
#[inline(never)]
fn rsplit_sep_ranges(
    rt: &mut Rt,
    text: Gc<Str>,
    sep: Gc<Str>,
    mut remaining: usize,
) -> PyResult<Vec<(usize, usize)>> {
    let mut ranges = Vec::new();
    let mut end = len(text);
    if remaining > 0 {
        occurrences(text, sep, 0, len(text), Direction::Reverse, |found| {
            add_range(rt, &mut ranges, found + len(sep), end)?;
            end = found;
            remaining -= 1;
            Ok(remaining > 0)
        })?;
    }
    add_range(rt, &mut ranges, 0, end)?;
    ranges.reverse();
    Ok(ranges)
}

/// `text.split(sep, maxsplit)` from the left, `remaining` being the split limit: one
/// search pass counts the cuts, a second fills the exactly presized list.
fn split_cuts(rt: &mut Rt, text: Gc<Str>, sep: Gc<Str>, remaining: usize) -> PyResult<Value> {
    let cuts = count_cuts(text, sep, remaining);
    cut_list(rt, text, sep, cuts, true)
}

/// JavaScript's `text.split(sep, limit)` for a converted string separator and a nonzero
/// limit. The limit caps the number of pieces, not the number of cuts.
pub fn utf16_split(rt: &mut Rt, text: Gc<Str>, sep: Gc<Str>, limit: usize) -> PyResult<Value> {
    debug_assert_ne!(limit, 0);
    if len(sep) != 0 && text.width() <= 2 && sep.width() <= 2 {
        return split_literal(rt, text, sep, limit);
    }
    let size = super::utf16_len(text);
    if len(sep) == 0 {
        let count = size.min(limit);
        let out = list::with_capacity(rt, count)?;
        for at in 0..count {
            let unit = super::utf16_char_at(rt, text, at)?.expect("in-range UTF-16 unit");
            list::append(rt, out, unit)?;
        }
        return Ok(out.value(rt));
    }
    // A Latin-1 separator never matches a surrogate half, and a clean source
    // has no adjacent stored halves to combine when copying each piece.
    if sep.width() == 1 && super::utf16::is_clean(text) {
        return split_literal(rt, text, sep, limit);
    }
    let Some(mut found) = super::utf16_find::<false>(text, sep, 0) else {
        return list::from_slice(rt, &[text.value(rt)]);
    };
    let width = super::utf16_len(sep);
    let out = list::with_capacity(rt, 2.min(limit))?;
    let mut start = 0;
    loop {
        let piece = super::utf16_substring(rt, text, start, found)?;
        list::append(rt, out, piece)?;
        if list::len(out) >= limit { return Ok(out.value(rt)); }
        start = found + width;
        let Some(next) = super::utf16_find::<false>(text, sep, start) else { break };
        found = next;
    }
    let rest = super::utf16_substring(rt, text, start, size)?;
    list::append(rt, out, rest)?;
    Ok(out.value(rt))
}

fn split_literal(rt: &mut Rt, text: Gc<Str>, sep: Gc<Str>, limit: usize) -> PyResult<Value> {
    let cuts = count_cuts(text, sep, limit);
    cut_list(rt, text, sep, cuts, cuts < limit)
}

/// The number of non-overlapping occurrences of the nonempty `sep` in `text`, counted up
/// to `most`.
fn count_cuts(text: Gc<Str>, sep: Gc<Str>, most: usize) -> usize {
    if most == usize::MAX {
        return count_range(text, sep, 0, len(text));
    }
    let mut cuts = 0;
    let Ok(()) = leftmost::<Infallible>(text, sep, most, |_| {
        cuts += 1;
        Ok(())
    });
    cuts
}

/// A new, exactly presized list of the pieces of `text` before each of the first `cuts`
/// occurrences of the nonempty `sep` (as [`count_cuts`] counted them), then the remainder
/// of `text` when `rest`.
fn cut_list(rt: &mut Rt, text: Gc<Str>, sep: Gc<Str>, cuts: usize, rest: bool) -> PyResult<Value> {
    let list = list::with_capacity(rt, cuts + usize::from(rest))?;
    let start = if let (Some(units), Some(&[unit])) = (text.narrow(), sep.narrow()) {
        cut_units(rt, list, text, units, unit, cuts)?
    } else {
        let mut start = 0;
        leftmost(text, sep, cuts, |found| {
            let item = substring(rt, text, start, found)?;
            start = found + len(sep);
            list::append(rt, list, item)
        })?;
        start
    };
    if rest {
        let item = substring(rt, text, start, len(text))?;
        list::append(rt, list, item)?;
    }
    Ok(list.value(rt))
}

/// The commonest split, a one-unit separator in a width-1 `text` (its `units`): appends to
/// `list` the piece before each of the first `cuts` occurrences of `unit` and returns where
/// the remainder starts. The search and the pieces share one loop, with no call per piece;
/// the count already taken picks the search by how close the cuts are.
fn cut_units(
    rt: &mut Rt,
    list: Gc<list::List>,
    text: Gc<Str>,
    units: &[u8],
    unit: u8,
    cuts: usize,
) -> PyResult<usize> {
    /// One loop per search, each with the piece construction inlined.
    #[inline(always)]
    fn each(
        rt: &mut Rt,
        list: Gc<list::List>,
        text: Gc<Str>,
        units: &[u8],
        found: impl Iterator<Item = usize>,
    ) -> PyResult<usize> {
        let mut start = 0;
        for found in found {
            let item = super::narrow_substring(rt, text, units, start, found)?;
            start = found + 1;
            list::append(rt, list, item)?;
        }
        Ok(start)
    }
    if units.len() / (cuts + 1) < DenseHits::MEAN_GAP {
        each(rt, list, text, units, DenseHits::new(units, unit).take(cuts))
    } else {
        each(rt, list, text, units, memchr::memchr_iter(unit, units).take(cuts))
    }
}

/// Split from the left, preserving the whitespace/maxsplit special cases.
pub(super) fn split(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    split_method(rt, this, args, kwnames, Direction::Forward)
}
/// Split from the right, preserving the whitespace/maxsplit special cases.
pub(super) fn rsplit(rt: &mut Rt, this: Value, args: &[Value], kwnames: Value) -> PyResult<Value> {
    split_method(rt, this, args, kwnames, Direction::Reverse)
}

/// Split on Python's complete line-boundary set, pairing CRLF.
pub(super) fn splitlines(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    kwnames: Value,
) -> PyResult<Value> {
    let args = super::methods::arguments(rt, args, kwnames, "splitlines", &["keepends"], 0, 0)?;
    let keepends = !args[0].is_missing() && number::truthy(rt, args[0])?;
    let text = receiver(this);
    let mut ranges = Vec::new();
    match units(&text) {
        Units::Narrow(input) => {
            // Latin-1 is not UTF-8: in particular, NEL is the single unit 0x85.
            let mut start = 0;
            while let Some(offset) = LATIN1_LINE_ENDS.find::<xutf::Utf8>(&input[start..]) {
                let end = start + offset;
                let next = end
                    + if input[end] == b'\r' && input.get(end + 1) == Some(&b'\n') {
                        2
                    } else {
                        1
                    };
                add_range(rt, &mut ranges, start, if keepends { next } else { end })?;
                start = next;
            }
            if start < input.len() {
                add_range(rt, &mut ranges, start, input.len())?;
            }
        }
        Units::Two(input) => {
            for line in xutf::lines::<xutf::Utf16<false>>(input, xutf::LineEnds::Unicode) {
                let length = if keepends {
                    line.with_end().len()
                } else {
                    line.text().len()
                };
                add_range(rt, &mut ranges, line.at(), line.at() + length)?;
            }
        }
        Units::Four(input) => {
            for line in xutf::lines::<xutf::Utf32<false>>(input, xutf::LineEnds::Unicode) {
                let length = if keepends {
                    line.with_end().len()
                } else {
                    line.text().len()
                };
                add_range(rt, &mut ranges, line.at(), line.at() + length)?;
            }
        }
    }
    range_list(rt, text, &ranges)
}

fn partition_method(
    rt: &mut Rt,
    this: Value,
    value: Value,
    direction: Direction,
) -> PyResult<Value> {
    let sep = separator(rt, value, Separator::Required)?.expect("required separator");
    let text = receiver(this);
    let found = find_range(text, sep, 0, len(text), direction);
    try_rooted(rt, 3, |rt, slots| {
        if let Some(found) = found {
            slots.set(0, substring(rt, text, 0, found)?);
            slots.set(1, value);
            slots.set(2, substring(rt, text, found + len(sep), len(text))?);
        } else {
            slots.fill(rt.shared.get_mut().consts.empty_str);
            let index = match direction {
                Direction::Forward => 0,
                Direction::Reverse => 2,
            };
            slots.set(index, this);
        }
        tuple::from_slice(rt, slots)
    })
}
/// Partition at the first separator and return a rooted three-tuple.
pub(super) fn partition(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    partition_method(rt, this, value, Direction::Forward)
}
/// Partition at the last separator and return a rooted three-tuple.
pub(super) fn rpartition(rt: &mut Rt, this: Value, value: Value) -> PyResult<Value> {
    partition_method(rt, this, value, Direction::Reverse)
}

#[derive(Clone, Copy)]
enum Trim {
    Both,
    Left,
    Right,
}
fn trim(rt: &mut Rt, this: Value, args: &[Value], side: Trim) -> PyResult<Value> {
    let chars = args.first().copied().unwrap_or(Value::NONE);
    let chars = if chars.is_none() {
        None
    } else {
        Some(Gc::<Str>::downcast(chars).ok_or_else(|| {
            rt.raise(
                Exc::TypeError,
                match side {
                    Trim::Both => "strip arg must be None or str",
                    Trim::Left => "lstrip arg must be None or str",
                    Trim::Right => "rstrip arg must be None or str",
                },
            )
        })?)
    };
    let text = receiver(this);
    if let Some(input) = text.narrow() {
        let (start, end) = if let Some(chars) = chars {
            let mut removable = [false; 256];
            for cp in code_points(chars) {
                if let Some(slot) = removable.get_mut(cp as usize) {
                    *slot = true;
                }
            }
            let start = if matches!(side, Trim::Right) {
                0
            } else {
                input
                    .iter()
                    .position(|&unit| !removable[usize::from(unit)])
                    .unwrap_or(input.len())
            };
            let end = if matches!(side, Trim::Left) {
                input.len()
            } else {
                input[start..]
                    .iter()
                    .rposition(|&unit| !removable[usize::from(unit)])
                    .map_or(start, |index| start + index + 1)
            };
            (start, end)
        } else {
            let start = if matches!(side, Trim::Right) {
                0
            } else {
                LATIN1_WHITESPACE
                    .find_not::<xutf::Utf8>(input)
                    .unwrap_or(input.len())
            };
            let end = if matches!(side, Trim::Left) {
                input.len()
            } else {
                LATIN1_WHITESPACE
                    .rfind_not::<xutf::Utf8>(&input[start..])
                    .map_or(start, |index| start + index + 1)
            };
            (start, end)
        };
        return super::narrow_substring(rt, text, input, start, end);
    }
    let removable = |cp| {
        chars.map_or_else(
            || unicode::is_whitespace(cp),
            |chars| code_points(chars).any(|candidate| candidate == cp),
        )
    };
    let mut start = 0;
    let mut end = len(text);
    if !matches!(side, Trim::Right) {
        while start < end && removable(text.point(start)) {
            start += 1;
        }
    }
    if !matches!(side, Trim::Left) {
        while end > start && removable(text.point(end - 1)) {
            end -= 1;
        }
    }
    substring(rt, text, start, end)
}
/// Strip a character set or Python whitespace from both ends.
pub(super) fn strip(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, this, args, Trim::Both)
}
/// Strip a character set or Python whitespace from the left.
pub(super) fn lstrip(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, this, args, Trim::Left)
}
/// Strip a character set or Python whitespace from the right.
pub(super) fn rstrip(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    trim(rt, this, args, Trim::Right)
}

/// Materialize before type validation, keeping all intermediate elements GC-visible.
pub(super) fn join(rt: &mut Rt, this: Value, iterable: Value) -> PyResult<Value> {
    let separator = receiver(this);
    if let Some(text) = Gc::<Str>::exact(iterable) {
        if len(separator) == 0 || len(text) <= 1 {
            return super::exact(rt, text);
        }
        let length = len(separator)
            .checked_mul(len(text) - 1)
            .and_then(|n| n.checked_add(len(text)))
            .filter(|&n| isize::try_from(n).is_ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "join() result is too long for a Python string",
                )
            })?;
        let output = super::unfilled_allocation(
            rt,
            length,
            super::maximum_for(separator).max(super::maximum_for(text)),
        )?;
        let mut position = 0;
        for (index, cp) in code_points(text).enumerate() {
            if index > 0 {
                super::copy_into(output, position, separator);
                position += len(separator);
            }
            super::write_point(output, position, cp);
            position += 1;
        }
        return Ok(output.value(rt));
    }
    let mut items = Gc::<list::List>::exact(iterable);
    let tuple_items = Gc::<tuple::Tuple>::exact(iterable);
    if items.is_none() && tuple_items.is_none() {
        let materialized = list::from_slice(rt, &[])?;
        let materialized = Gc::<list::List>::downcast(materialized).expect("list constructor");
        match list::extend(rt, materialized, iterable) {
            Err(_)
                if rt.type_of(iterable).slot(Slot::Iter).is_none()
                    && rt.type_of(iterable).slot(Slot::GetItem).is_none()
                    && rt.catch(Exc::TypeError) =>
            {
                return Err(rt.raise(Exc::TypeError, "can only join an iterable"));
            }
            other => other?,
        }
        items = Some(materialized);
    }
    let (list_items, tuple_items) = (items, tuple_items);
    // Nothing below runs Python code, so the sequence cannot change between the two passes
    // and its items are read in place.
    let parts: &[Value] = match (&list_items, &tuple_items) {
        // SAFETY: no Python runs and the list is not touched until the result is built.
        (Some(items), _) => unsafe { list::items_slice(items) },
        (None, Some(items)) => tuple::as_slice(items),
        (None, None) => unreachable!("join materialised its iterable"),
    };
    join_parts(rt, separator, parts)
}

/// `str.join` for a trace: an exact str, list or tuple is read in place, so [`join`] runs no
/// Python (a non-str item raises its `TypeError`); any other iterable declines.
pub(super) fn trace_join(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[iterable] = args else {
        return None;
    };
    probe_join(rt, this, args, names).then(|| join(rt, this, iterable))
}

/// The probe of [`trace_join`]: one iterable that [`join`] reads in place (an exact str,
/// list or tuple), no keywords.
pub(super) fn probe_join(_rt: &mut Rt, _this: Value, args: &[Value], names: Value) -> bool {
    let &[iterable] = args else {
        return false;
    };
    names.is_none()
        && (Gc::<Str>::exact(iterable).is_some()
            || Gc::<list::List>::exact(iterable).is_some()
            || Gc::<tuple::Tuple>::exact(iterable).is_some())
}

/// Join a rooted sequence of items without iteration or Python callbacks.
///
/// The first
/// pass validates their string storage and sizes the result; the second copies it.
/// An empty result is canonical; a sole exact string is returned unchanged.
pub fn join_parts(rt: &mut Rt, separator: Gc<Str>, parts: &[Value]) -> PyResult<Value> {
    join_strs::<false, false>(rt, separator, parts)
        .unwrap_or_else(|index| Err(join_item_error(rt, index, parts[index])))
}

/// [`join_parts`] of strs (with `EXACT`, exact strs only), or `Err` with the index of the
/// first part that is not one, with nothing done.
///
/// With `UTF16` ([`super::join_utf16`]) a lone high surrogate ending one joined string and
/// a lone low surrogate starting the next become one astral code point. Only a string wider
/// than Latin-1 can hold a surrogate, which the sizing pass already knows, so Latin-1 joins
/// never look for one.
pub(super) fn join_strs<const UTF16: bool, const EXACT: bool>(
    rt: &mut Rt,
    separator: Gc<Str>,
    parts: &[Value],
) -> Result<PyResult<Value>, usize> {
    let part = |value: Value| {
        if EXACT {
            Gc::<Str>::exact(value)
        } else {
            Gc::<Str>::downcast(value)
        }
    };
    if let &[only] = parts {
        // One item: that string itself (an exact copy of a subclass instance).
        return part(only).map(|text| super::exact(rt, text)).ok_or(0);
    }
    if parts.is_empty() {
        return Ok(Ok(rt.shared.get_mut().consts.empty_str));
    }
    if len(separator) == 0
        && let Some(joined) = join_units(rt, parts)
    {
        return Ok(joined);
    }
    let separators = len(separator).checked_mul(parts.len() - 1);
    let mut length = 0_usize;
    let mut maximum = super::maximum_for(separator);
    for (index, &value) in parts.iter().enumerate() {
        let text = part(value).ok_or(index)?;
        // Lengths of live strings are at most `isize::MAX` each, so the sum of two fits.
        length = length.saturating_add(len(text));
        maximum = maximum.max(super::maximum_for(text));
    }
    Ok(join_sized::<UTF16>(rt, separator, parts, separators, length, maximum))
}

/// The join of the strs `parts`, whose lengths sum to `length` and whose widest code point
/// (the separator's included) is at most `maximum`; `separators` is the total length of the
/// separators, `None` on overflow.
fn join_sized<const UTF16: bool>(
    rt: &mut Rt,
    separator: Gc<Str>,
    parts: &[Value],
    separators: Option<usize>,
    length: usize,
    maximum: u32,
) -> PyResult<Value> {
    if UTF16 && maximum > 0xFF && super::join_pairs_surrogates(separator, parts) {
        // The parts and separator stay reachable from the caller's roots.
        return super::concat_utf16_sequence(rt, super::joined_sequence(separator, parts));
    }
    let Some(length) = separators
        .and_then(|separators| length.checked_add(separators))
        .filter(|&n| isize::try_from(n).is_ok())
    else {
        return Err(rt.raise(
            Exc::OverflowError,
            "join() result is too long for a Python string",
        ));
    };
    if length == 0 {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    let output = super::unfilled_allocation(rt, length, maximum)?;
    let separated = len(separator) != 0;
    let mut position = 0;
    for (index, &value) in parts.iter().enumerate() {
        if separated && index > 0 {
            super::copy_into(output, position, separator);
            position += len(separator);
        }
        let text = receiver(value);
        if let Some(point) = super::single_code_point(text) {
            // One character (a join of characters): a unit store, not a copy call.
            super::write_point(output, position, point);
            position += 1;
        } else {
            super::copy_into(output, position, text);
            position += len(text);
        }
    }
    Ok(output.value(rt))
}

/// The unit of an exact one-character str of width 1 (a character below U+0100).
#[inline(always)]
fn narrow_unit(value: Value) -> Option<u8> {
    let text = Gc::<Str>::exact(value)?;
    // SAFETY: a one-character string of width 1 holds one initialised byte.
    (text.length.get() == 1 && text.width() == 1).then(|| unsafe { text.payload().read() })
}

/// `"".join(parts)` of exact one-character strs below U+0100 (a join of characters), in one
/// pass over the parts. `None`, with nothing observable done, when any part is something
/// else.
fn join_units(rt: &mut Rt, parts: &[Value]) -> Option<PyResult<Value>> {
    // The first part decides before anything is allocated: a join of words declines here.
    narrow_unit(*parts.first()?)?;
    // One pass stores each unit as it checks its part, into a fresh Latin-1 string
    // published only once every part was one; the ASCII flag follows from the units seen.
    let output = match super::unfilled_allocation(rt, parts.len(), 255) {
        Ok(output) => output,
        Err(error) => return Some(Err(error)),
    };
    let data = output.payload().cast_mut();
    let mut seen = 0;
    for (position, &value) in parts.iter().enumerate() {
        // A later part of another kind abandons the unpublished string to the collector.
        let unit = narrow_unit(value)?;
        seen |= unit;
        // SAFETY: the fresh output holds `parts.len()` units of width 1.
        unsafe { data.add(position).write(unit) };
    }
    if seen < 0x80 {
        output.state.set(output.state.get() | super::ASCII);
    }
    Some(Ok(output.value(rt)))
}

/// `TypeError: sequence item N: expected str instance, X found`.
#[cold]
pub(super) fn join_item_error(rt: &mut Rt, index: usize, value: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format_args!(
            "sequence item {index}: expected str instance, {} found",
            rt.type_name(value)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{LATIN1_LINE_ENDS, LATIN1_WHITESPACE, count_words, latin1_space};

    #[test]
    fn latin1_classes_match_python_unicode_properties() {
        for cp in 0..=255 {
            assert_eq!(
                LATIN1_WHITESPACE.contains(cp),
                unicode::is_whitespace(cp),
                "{cp:#x}"
            );
            assert_eq!(
                latin1_space(cp as u8),
                unicode::is_whitespace(cp),
                "{cp:#x}"
            );
            assert_eq!(
                LATIN1_LINE_ENDS.contains(cp),
                unicode::is_linebreak(cp),
                "{cp:#x}"
            );
        }
    }

    #[test]
    fn word_counts_cross_blocks() {
        let mut input = Vec::new();
        for length in 0..600 {
            input.push(if length % 7 == 3 || length % 11 == 0 {
                b' '
            } else {
                b'x'
            });
            let expected = LATIN1_WHITESPACE.fields::<xutf::Utf8>(&input).count();
            assert_eq!(count_words(&input), expected, "{length}");
        }
        assert_eq!(count_words(b""), 0);
        assert_eq!(count_words(b"\x85\xa0 \t"), 0);
        assert_eq!(count_words(b"\xe9\x85\xa0a"), 2);
    }

    #[test]
    fn wide_lines_preserve_surrogates_and_pair_crlf() {
        let input = [0xd800u16, 13, 10, 0x2028, 0xdc00, 0x85];
        let lines: Vec<_> = xutf::lines::<xutf::Utf16<false>>(&input, xutf::LineEnds::Unicode)
            .map(|line| (line.at(), line.text().len(), line.with_end().len()))
            .collect();
        assert_eq!(lines, [(0, 1, 3), (3, 0, 1), (4, 1, 2)]);

        let input = [0x10000u32, 13, 10, 0x2029, 0xd800];
        let lines: Vec<_> = xutf::lines::<xutf::Utf32<false>>(&input, xutf::LineEnds::Unicode)
            .map(|line| (line.at(), line.text().len(), line.with_end().len()))
            .collect();
        assert_eq!(lines, [(0, 1, 3), (3, 0, 1), (4, 1, 1)]);
    }
}
