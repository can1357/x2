//! Shared incremental replacement-field parsing for formatting and the native `_string` module.

use core::ops::Range;

use abi::{RootRange, Value};

use super::TextOutput;
use super::spec::reserve;
use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::{attribute, container, int, repr, tuple};

#[derive(Clone, Copy)]
enum Numbering {
    Unused,
    Automatic(usize),
    Manual,
}

struct Context<'a> {
    args: &'a [Value],
    mapping: Value,
    map_only: bool,
    numbering: Numbering,
}

struct Field {
    name: Range<usize>,
    spec: Range<usize>,
    conversion: Option<u32>,
    expand_spec: bool,
}

struct Part {
    literal: Range<usize>,
    field: Option<Field>,
}

struct First {
    text: Range<usize>,
    numeric: Option<usize>,
    rest: usize,
}

struct Lookup {
    attribute: bool,
    key: Range<usize>,
    numeric: Option<usize>,
}

fn point(text: Gc<Str>, index: usize, end: usize) -> Option<u32> {
    (index < end).then(|| string::code_point_at(text, index))
}

fn take(text: Gc<Str>, cursor: &mut usize, end: usize) -> Option<u32> {
    let c = point(text, *cursor, end)?;
    *cursor += 1;
    Some(c)
}

fn text_value(rt: &mut Rt, text: Gc<Str>, range: Range<usize>) -> PyResult<Value> {
    if range.is_empty() {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    let points: Vec<u32> = range
        .map(|index| string::code_point_at(text, index))
        .collect();
    string::from_code_points(rt, &points)
}

fn parse_field(rt: &mut Rt, text: Gc<Str>, cursor: &mut usize, end: usize) -> PyResult<Field> {
    let start = *cursor;
    let mut delimiter = loop {
        match take(text, cursor, end) {
            Some(c @ (33 | 58 | 125)) => break c,
            Some(123) => return Err(rt.raise(Exc::ValueError, "unexpected '{' in field name")),
            Some(91) => {
                while let Some(c) = take(text, cursor, end) {
                    if c == 93 {
                        break;
                    }
                }
            }
            Some(_) => {}
            None => return Err(rt.raise(Exc::ValueError, "expected '}' before end of string")),
        }
    };
    let name = start..*cursor - 1;
    let mut conversion = None;
    if delimiter == 33 {
        conversion = Some(take(text, cursor, end).ok_or_else(|| {
            rt.raise(
                Exc::ValueError,
                "end of string while looking for conversion specifier",
            )
        })?);
        delimiter = take(text, cursor, end)
            .ok_or_else(|| rt.raise(Exc::ValueError, "unmatched '{' in format spec"))?;
        if !matches!(delimiter, 58 | 125) {
            return Err(rt.raise(Exc::ValueError, "expected ':' after conversion specifier"));
        }
    }
    if delimiter == 125 {
        return Ok(Field {
            name,
            spec: *cursor - 1..*cursor - 1,
            conversion,
            expand_spec: false,
        });
    }
    let spec_start = *cursor;
    let mut nested = 1_usize;
    let mut expand_spec = false;
    while let Some(c) = take(text, cursor, end) {
        match c {
            123 => {
                nested += 1;
                expand_spec = true;
            }
            125 => {
                nested -= 1;
                if nested == 0 {
                    return Ok(Field {
                        name,
                        spec: spec_start..*cursor - 1,
                        conversion,
                        expand_spec,
                    });
                }
            }
            _ => {}
        }
    }
    Err(rt.raise(Exc::ValueError, "unmatched '{' in format spec"))
}

fn parse_next(
    rt: &mut Rt,
    text: Gc<Str>,
    cursor: &mut usize,
    end: usize,
) -> PyResult<Option<Part>> {
    let start = *cursor;
    while let Some(c) = take(text, cursor, end) {
        if !matches!(c, 123 | 125) {
            continue;
        }
        let brace = *cursor - 1;
        if point(text, *cursor, end) == Some(c) {
            *cursor += 1;
            return Ok(Some(Part {
                literal: start..*cursor - 1,
                field: None,
            }));
        }
        if c == 125 {
            return Err(rt.raise(Exc::ValueError, "Single '}' encountered in format string"));
        }
        if *cursor == end {
            return Err(rt.raise(Exc::ValueError, "Single '{' encountered in format string"));
        }
        let field = parse_field(rt, text, cursor, end)?;
        return Ok(Some(Part {
            literal: start..brace,
            field: Some(field),
        }));
    }
    Ok((start < end).then_some(Part {
        literal: start..end,
        field: None,
    }))
}

/// Returns the next `_string.formatter_parser` tuple, advancing the code-point cursor even on errors.
pub fn formatter_parser_next(
    rt: &mut Rt,
    text: Gc<Str>,
    cursor: &mut usize,
) -> PyResult<Option<Value>> {
    let Some(part) = parse_next(rt, text, cursor, string::len(text))? else {
        return Ok(None);
    };
    let literal = text_value(rt, text, part.literal)?;
    let Some(field) = part.field else {
        return tuple::from_slice(rt, &[literal, Value::NONE, Value::NONE, Value::NONE]).map(Some);
    };
    let name = text_value(rt, text, field.name)?;
    let spec = text_value(rt, text, field.spec)?;
    let conversion = match field.conversion {
        Some(c) => string::from_code_points(rt, &[c])?,
        None => Value::NONE,
    };
    tuple::from_slice(rt, &[literal, name, spec, conversion]).map(Some)
}

fn field_number(rt: &mut Rt, text: Gc<Str>, range: Range<usize>) -> PyResult<Option<usize>> {
    if range.is_empty() {
        return Ok(None);
    }
    let mut value = 0_usize;
    for index in range {
        let Some(digit) = unicode::decimal(string::code_point_at(text, index)) else {
            return Ok(None);
        };
        value = value
            .checked_mul(10)
            .and_then(|n| n.checked_add(digit as usize))
            .filter(|n| isize::try_from(*n).is_ok())
            .ok_or_else(|| rt.raise(Exc::ValueError, "Too many decimal digits in format string"))?;
    }
    Ok(Some(value))
}

fn field_first(rt: &mut Rt, text: Gc<Str>, range: Range<usize>) -> PyResult<First> {
    let mut end = range.start;
    while point(text, end, range.end).is_some_and(|c| !matches!(c, 46 | 91)) {
        end += 1;
    }
    let first = range.start..end;
    let numeric = field_number(rt, text, first.clone())?;
    Ok(First {
        text: first,
        numeric,
        rest: end,
    })
}

fn field_key(
    rt: &mut Rt,
    text: Gc<Str>,
    range: Range<usize>,
    numeric: Option<usize>,
) -> PyResult<Value> {
    match numeric {
        Some(index) => int::from_i64(rt, index as i64),
        None => text_value(rt, text, range),
    }
}

/// Returns the first `_string.formatter_field_name_split` key and the code-point offset of its rest.
pub fn formatter_field_name_first(rt: &mut Rt, text: Gc<Str>) -> PyResult<(Value, usize)> {
    let first = field_first(rt, text, 0..string::len(text))?;
    let value = field_key(rt, text, first.text, first.numeric)?;
    Ok((value, first.rest))
}

fn field_next(
    rt: &mut Rt,
    text: Gc<Str>,
    cursor: &mut usize,
    end: usize,
) -> PyResult<Option<Lookup>> {
    let Some(marker) = take(text, cursor, end) else {
        return Ok(None);
    };
    let attribute = marker == 46;
    if !attribute && marker != 91 {
        return Err(rt.raise(
            Exc::ValueError,
            "Only '.' or '[' may follow ']' in format field specifier",
        ));
    }
    let start = *cursor;
    let key_end = if attribute {
        while point(text, *cursor, end).is_some_and(|c| !matches!(c, 46 | 91)) {
            *cursor += 1;
        }
        *cursor
    } else {
        loop {
            match take(text, cursor, end) {
                Some(93) => break,
                Some(_) => {}
                None => return Err(rt.raise(Exc::ValueError, "Missing ']' in format string")),
            }
        }
        *cursor - 1
    };
    if start == key_end {
        return Err(rt.raise(Exc::ValueError, "Empty attribute in format string"));
    }
    let key = start..key_end;
    let numeric = if attribute {
        None
    } else {
        field_number(rt, text, key.clone())?
    };
    Ok(Some(Lookup {
        attribute,
        key,
        numeric,
    }))
}

/// Returns the next `(is_attribute, key)` tuple, preserving CPython's post-error cursor behavior.
pub fn formatter_field_name_next(
    rt: &mut Rt,
    text: Gc<Str>,
    cursor: &mut usize,
) -> PyResult<Option<Value>> {
    let Some(part) = field_next(rt, text, cursor, string::len(text))? else {
        return Ok(None);
    };
    let key = field_key(rt, text, part.key, part.numeric)?;
    tuple::from_slice(rt, &[Value::from_bool(part.attribute), key]).map(Some)
}

/// Expands fields with CPython's readonly-result preservation for unchanged non-empty strings.
pub fn str_format(rt: &mut Rt, fmt: Gc<Str>, args: &[Value], kwargs: Value) -> PyResult<Value> {
    let mut roots = RootRange::new(args.as_ptr(), args.len());
    // SAFETY: the argument slice and this root node stay fixed until unlinked below.
    unsafe { rt.th.link_roots(&raw mut roots) };
    let result = {
        let mut context = Context {
            args,
            mapping: kwargs,
            map_only: false,
            numbering: Numbering::Unused,
        };
        render(rt, fmt, 0..string::len(fmt), &mut context, 2)
    };
    // SAFETY: linked above; this also runs on the exception path.
    unsafe { rt.th.unlink_roots(&raw mut roots) };
    result
}

/// Expands mapping fields, retaining a non-empty unchanged template and rejecting positional fields.
pub fn str_format_map(rt: &mut Rt, fmt: Gc<Str>, mapping: Value) -> PyResult<Value> {
    let mut context = Context {
        args: &[],
        mapping,
        map_only: true,
        numbering: Numbering::Unused,
    };
    render(rt, fmt, 0..string::len(fmt), &mut context, 2)
}

fn render(
    rt: &mut Rt,
    template: Gc<Str>,
    range: Range<usize>,
    context: &mut Context<'_>,
    depth: usize,
) -> PyResult<Value> {
    if depth == 0 {
        return Err(rt.raise(Exc::ValueError, "Max string recursion exceeded"));
    }
    rt.check_native_stack(" while formatting a string")?;
    let mut output = TextOutput::Empty;
    let mut cursor = range.start;
    while let Some(part) = parse_next(rt, template, &mut cursor, range.end)? {
        if !part.literal.is_empty() {
            if part.literal.start == 0 && part.literal.end == string::len(template) {
                let literal = template.value(rt);
                output.write_value(rt, literal)?;
            } else {
                let points = output.buffer(rt)?;
                reserve(rt, points, part.literal.len())?;
                points.extend(
                    part.literal
                        .map(|index| string::code_point_at(template, index)),
                );
            }
        }
        let Some(field) = part.field else {
            continue;
        };
        let mut value = lookup(rt, template, field.name, context)?;
        if let Some(conversion) = field.conversion {
            value = match conversion {
                115 => repr::to_str(rt, value)?,
                114 => repr::repr(rt, value)?,
                97 => repr::ascii(rt, value)?,
                _ => {
                    let c = char::from_u32(conversion).unwrap_or('\u{fffd}');
                    return Err(rt.raise(
                        Exc::ValueError,
                        format_args!("Unknown conversion specifier {c}"),
                    ));
                }
            };
        }
        let spec = if field.expand_spec {
            render(rt, template, field.spec, context, depth - 1)?
        } else {
            text_value(rt, template, field.spec)?
        };
        let text = repr::format(rt, value, spec)?;
        output.write_value(rt, text)?;
    }
    output.finish(rt)
}

fn lookup(
    rt: &mut Rt,
    text: Gc<Str>,
    field: Range<usize>,
    context: &mut Context<'_>,
) -> PyResult<Value> {
    let first = field_first(rt, text, field.clone())?;
    let positional = first.text.is_empty() || first.numeric.is_some();
    if positional && context.map_only {
        return Err(rt.raise(Exc::ValueError, "Format string contains positional fields"));
    }
    let mut value = if positional {
        let index = if let Some(index) = first.numeric {
            if matches!(context.numbering, Numbering::Automatic(_)) {
                return Err(rt.raise(
                    Exc::ValueError,
                    "cannot switch from automatic field numbering to manual field specification",
                ));
            }
            context.numbering = Numbering::Manual;
            index
        } else {
            let index = match context.numbering {
                Numbering::Unused => 0,
                Numbering::Automatic(index) => index,
                Numbering::Manual => return Err(rt.raise(
                    Exc::ValueError,
                    "cannot switch from manual field specification to automatic field numbering",
                )),
            };
            context.numbering = Numbering::Automatic(index + 1);
            index
        };
        context.args.get(index).copied().ok_or_else(|| {
            rt.raise(
                Exc::IndexError,
                format_args!("Replacement index {index} out of range for positional args tuple"),
            )
        })?
    } else {
        let key = text_value(rt, text, first.text)?;
        if context.mapping.is_missing() {
            return Err(rt.raise(Exc::KeyError, key));
        }
        container::getitem(rt, context.mapping, key)?
    };
    let mut cursor = first.rest;
    while let Some(part) = field_next(rt, text, &mut cursor, field.end)? {
        let key = field_key(rt, text, part.key, part.numeric)?;
        value = if part.attribute {
            attribute::getattr(rt, value, key)?
        } else {
            container::getitem(rt, value, key)?
        };
    }
    Ok(value)
}
