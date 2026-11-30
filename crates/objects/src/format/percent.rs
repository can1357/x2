//! The old-style text and binary interpolation protocols.

use core::fmt;
use core::hint::cold_path;
use core::iter::repeat_n;

use abi::{Kind, Value};

use super::spec::{Spec, pad, signed_digits};
use super::{
    TextOutput, decimal_digits, float_digits, integer_float, return_scratch, take_scratch,
};
use crate::call::call_slot;
use crate::error::{ErrArg, Exc, PyResult, Raised};
use crate::layout::Gc;
use crate::names::Slot;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::TypeFlags;
use crate::{bytes, container, int, number, repr, typeops};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Domain {
    Text,
    Binary,
}

/// Where a conversion's argument came from, for CPython 3.15's `format argument …:` prefix.
#[derive(Clone, Copy)]
enum Source {
    /// The one non-tuple argument: `format argument`.
    Single,
    /// The 1-based position in the argument tuple: `format argument 2`.
    Index(usize),
    /// A mapping key: `format argument 'a'` (its repr).
    Key(Value),
}

/// Raises `exc` with `format argument <source>: <message>`.
/// `%T` in CPython's format messages: the argument's fully qualified type name.
fn type_label(rt: &mut Rt, value: Value) -> PyResult<String> {
    let ty = rt.type_of(value);
    typeops::fully_qualified_name(rt, ty)
}

fn argument_error(rt: &mut Rt, source: Source, exc: Exc, message: fmt::Arguments<'_>) -> Raised {
    let label = match source {
        Source::Single => String::new(),
        Source::Index(position) => format!(" {position}"),
        Source::Key(key) => match repr::repr(rt, key) {
            Ok(text) => format!(" {}", *Gc::<Str>::downcast(text).expect("repr returns str")),
            Err(raised) => return raised,
        },
    };
    rt.raise(exc, format_args!("format argument{label}: {message}"))
}

struct Arguments {
    original: Value,
    tuple: Option<Gc<Tuple>>,
    position: usize,
    single: Option<Value>,
    mapping: bool,
    /// Whether a directive used a parenthesised mapping key (later ones must too).
    keyed: bool,
}

impl Arguments {
    fn new(rt: &Rt, value: Value, domain: Domain) -> Self {
        let tuple = Gc::<Tuple>::downcast(value);
        let excluded = rt.has_type_flags(value, TypeFlags::STR_SUBCLASS)
            || domain == Domain::Binary
                && rt
                    .type_of(value)
                    .flags()
                    .intersects(TypeFlags::BYTES_SUBCLASS.union(TypeFlags::BYTEARRAY_SUBCLASS));
        let mapping =
            tuple.is_none() && !excluded && rt.type_of(value).slot(Slot::GetItem).is_some();
        Self {
            original: value,
            tuple,
            position: 0,
            single: Some(value),
            mapping,
            keyed: false,
        }
    }

    /// How many positional arguments there are: the tuple's length, else one.
    fn count(&self) -> usize {
        self.tuple.map_or(1, tuple::len)
    }

    fn next(&mut self, rt: &mut Rt) -> PyResult<(Value, Source)> {
        if let Some(tuple) = self.tuple {
            if self.position < tuple::len(tuple) {
                let value = tuple::item(tuple, self.position);
                self.position += 1;
                return Ok((value, Source::Index(self.position)));
            }
        } else if let Some(value) = self.single.take() {
            return Ok((value, Source::Single));
        }
        Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "not enough arguments for format string (got {})",
                self.count()
            ),
        ))
    }

    fn finish(&self, rt: &mut Rt, domain: Domain) -> PyResult<()> {
        let (required, remaining) = self.tuple.map_or_else(
            || {
                (
                    usize::from(self.single.is_none()),
                    !self.mapping && self.single.is_some(),
                )
            },
            |t| (self.position, self.position < tuple::len(t)),
        );
        if remaining {
            let kind = if domain == Domain::Text {
                "string"
            } else {
                "bytes"
            };
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "not all arguments converted during {kind} formatting (required {required}, \
                     got {})",
                    self.count()
                ),
            ));
        }
        Ok(())
    }
}

/// Interpolates a text percent template with tuple, single-value or mapping arguments.
pub fn percent_str(rt: &mut Rt, fmt: Gc<Str>, args: Value) -> PyResult<Value> {
    let has_directive = string::narrow_units(&fmt).map_or_else(
        || string::code_points(fmt).any(|c| c == 37),
        |units| units.contains(&b'%'),
    );
    if !has_directive {
        Arguments::new(rt, args, Domain::Text).finish(rt, Domain::Text)?;
        return Ok(if string::len(fmt) == 0 {
            rt.shared.get_mut().consts.empty_str
        } else {
            fmt.value(rt)
        });
    }
    if let Some(text) = sole_text(fmt, args) {
        return Ok(if string::len(text) == 0 {
            rt.shared.get_mut().consts.empty_str
        } else {
            text.value(rt)
        });
    }
    if let Some(result) = percent_narrow(rt, fmt, args) {
        return result;
    }
    let mut template = take_scratch(rt);
    template.extend(string::code_points(fmt));
    let output = interpolate(rt, &template, args, Domain::Text);
    return_scratch(rt, template);
    output?.finish(rt)
}

/// The exact str `s` of `"%s" % s` or `"%s" % (s,)`: the result is `s` itself, as CPython's
/// writer adopts a sole str operand; `None` for any other template or argument (a subclass
/// runs its `__str__`).
fn sole_text(fmt: Gc<Str>, args: Value) -> Option<Gc<Str>> {
    if string::narrow_units(&fmt)? != b"%s".as_slice() {
        return None;
    }
    let argument = match Gc::<Tuple>::downcast(args) {
        Some(items) if tuple::len(items) == 1 => tuple::item(items, 0),
        Some(_) => return None,
        None => args,
    };
    Gc::<Str>::exact(argument)
}

/// A record-time percent plan part. Fields consume arguments in order.
pub enum PercentPart {
    /// Template text copied as is, as code points.
    Literal(Vec<u32>),
    /// The next argument, an exact str, inserted unpadded.
    Text,
    /// The next argument formatted by this compact spec word.
    Format(u64),
}

/// Compiles a constant text template for exact positional argument kinds. Unsupported
/// directives, arguments and arities stay with the interpreter's percent formatter.
pub fn percent_plan(
    template: Gc<Str>,
    args: &[Value],
    digit_limit: usize,
) -> Option<Vec<PercentPart>> {
    let points: Vec<_> = string::code_points(template).collect();
    if !points.contains(&37) {
        // The interpreter can return the template itself.
        return None;
    }
    let mut parts = Vec::new();
    let mut literal = Vec::new();
    let mut at = 0;
    let mut args_left = args.iter();
    let mut minimum = 0_usize;
    let mut non_text = false;
    while let Some(&point) = points.get(at) {
        at += 1;
        if point != 37 || points.get(at) == Some(&37) {
            at += usize::from(point == 37);
            literal.push(point);
            minimum = minimum.saturating_add(1);
            non_text = true;
            continue;
        }
        let mut spec = Spec::empty(0);
        let (left, zero) = flags(&points, &mut at, &mut spec);
        spec.width = scan_decimal(&points, &mut at)?;
        if points.get(at) == Some(&46) {
            at += 1;
            spec.precision = Some(scan_decimal(&points, &mut at)?);
        }
        if points.get(at).is_some_and(|c| matches!(c, 104 | 108 | 76)) {
            at += 1;
        }
        let kind = *points.get(at)?;
        at += 1;
        let arg = args_left.next()?.kind();
        if !literal.is_empty() {
            parts.push(PercentPart::Literal(core::mem::take(&mut literal)));
        }
        spec.kind = match (kind, arg) {
            (115, Kind::Str) => {
                // Percent string padding ignores every flag except '-'.
                spec.sign = None;
                spec.alternate = false;
                115
            }
            (100 | 105 | 117, Kind::Int | Kind::BigInt) => 100,
            (111 | 120 | 88, Kind::Int | Kind::BigInt)
            | (101 | 69 | 102 | 70 | 103 | 71, Kind::Int | Kind::BigInt | Kind::Float) => kind,
            _ => return None,
        };
        set_padding(&mut spec, left, zero && kind != 115);
        minimum = minimum.saturating_add(spec.width.max(usize::from(kind != 115)));
        non_text |= kind != 115;
        parts.push(
            if kind == 115 && spec.width == 0 && spec.precision.is_none() {
                PercentPart::Text
            } else {
                PercentPart::Format(super::compact::percent_word(&spec, arg)?)
            },
        );
    }
    if !literal.is_empty() {
        parts.push(PercentPart::Literal(literal));
    }
    // The general writer can return a sole nonempty text operand verbatim. Its zero-
    // and one-character results can also be cached, unlike those of the narrow writer.
    if args_left.next().is_some() || !non_text {
        return None;
    }
    if minimum < 2 {
        if args.iter().any(|arg| !arg.is_int()) || (digit_limit != 0 && digit_limit < 20) {
            return None;
        }
        let units = string::narrow_units(&template)?;
        let mut cursor = 0;
        while cursor < units.len() {
            narrow_step(units, &mut cursor)?;
        }
    }
    Some(parts)
}

/// One conversion the narrow fast path supports: `%s`, `%d`, `%i`, `%x`, `%X` or `%o`, with
/// the `-` and `0` flags and a decimal width.
#[derive(Clone, Copy)]
struct NarrowSpec {
    left: bool,
    zero: bool,
    width: usize,
    kind: u8,
}

/// One step of a narrow template: a literal run, `%%`, or a conversion.
#[derive(Clone, Copy)]
enum NarrowStep {
    Literal(usize, usize),
    Percent,
    Convert(NarrowSpec),
}

/// Parses the template step at `*at` (a literal run, or the `%` directive starting there);
/// `None` for anything outside the fast path's subset (precision, `*`, mapping keys, other
/// flags or conversion types, a trailing `%`).
fn narrow_step(units: &[u8], at: &mut usize) -> Option<NarrowStep> {
    let start = *at;
    if units[start] != b'%' {
        let run = units[start..]
            .iter()
            .position(|&unit| unit == b'%')
            .unwrap_or(units.len() - start);
        *at = start + run;
        return Some(NarrowStep::Literal(start, start + run));
    }
    let mut cursor = start + 1;
    if *units.get(cursor)? == b'%' {
        *at = cursor + 1;
        return Some(NarrowStep::Percent);
    }
    let mut spec = NarrowSpec {
        left: false,
        zero: false,
        width: 0,
        kind: 0,
    };
    loop {
        match *units.get(cursor)? {
            b'-' => spec.left = true,
            b'0' => spec.zero = true,
            _ => break,
        }
        cursor += 1;
    }
    while let Some(digit) = units.get(cursor).filter(|unit| unit.is_ascii_digit()) {
        spec.width = spec
            .width
            .checked_mul(10)?
            .checked_add(usize::from(digit - b'0'))?;
        cursor += 1;
    }
    spec.kind = *units.get(cursor)?;
    if !matches!(spec.kind, b's' | b'd' | b'i' | b'x' | b'X' | b'o') || spec.width > 1 << 20 {
        return None;
    }
    *at = cursor + 1;
    Some(NarrowStep::Convert(spec))
}

/// What one fast-path conversion produces: an exact Latin-1 string (`%s`), or an immediate
/// int's decimal text, sign included.
#[derive(Clone, Copy)]
enum NarrowPiece<'a> {
    Text(Gc<Str>),
    Digits(&'a [u8]),
}

/// The piece `value` gives under `spec`, without Python: `%s` of an exact Latin-1 `str` or an
/// immediate int, `%d`/`%i` of an immediate int in decimal, `%x`/`%X`/`%o` in hexadecimal or
/// octal (bools take the general path).
fn narrow_piece(value: Value, spec: NarrowSpec, buffer: &mut [u8; 24]) -> Option<NarrowPiece<'_>> {
    if spec.kind == b's'
        && let Some(text) = Gc::<Str>::exact(value)
    {
        return (string::maximum_for(text) <= 255).then_some(NarrowPiece::Text(text));
    }
    if !value.is_int() {
        return None;
    }
    let value = value.as_int();
    let digits = match spec.kind {
        b'x' | b'X' | b'o' => power_of_two_ascii(value, spec.kind, buffer),
        _ => int::decimal_ascii(value, buffer.last_chunk_mut::<20>()?),
    };
    Some(NarrowPiece::Digits(digits))
}

/// `value` in hexadecimal (`kind` `x` lower case, `X` upper case) or octal (`o`), with a
/// leading `-` when negative and no prefix: what `%x`, `%X` and `%o` write without flags.
fn power_of_two_ascii(value: i64, kind: u8, buffer: &mut [u8; 24]) -> &[u8] {
    let (shift, mask, letters) = match kind {
        b'o' => (3, 7, b"01234567".as_slice()),
        b'X' => (4, 15, b"0123456789ABCDEF".as_slice()),
        _ => (4, 15, b"0123456789abcdef".as_slice()),
    };
    let mut at = buffer.len();
    let mut magnitude = value.unsigned_abs();
    loop {
        at -= 1;
        buffer[at] = letters[(magnitude & mask) as usize];
        magnitude >>= shift;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        at -= 1;
        buffer[at] = b'-';
    }
    &buffer[at..]
}

/// `template % args` for a Latin-1 template whose directives are only `%%` and `%s`/`%d`/`%i`
/// (flags `-`/`0`, a width) and whose arguments, an exact tuple of them or one non-tuple
/// value, are exact Latin-1 strings or immediate ints. One pass sizes the result and writes
/// it into a stack buffer, copied into one exact allocation; a result too long for the
/// buffer is written by a second pass instead. `None` when anything needs the general
/// interpolator (an unsupported directive or argument, a count mismatch, a digit limit
/// below 20 digits); nothing has run and nothing was allocated then.
fn percent_narrow(rt: &mut Rt, fmt: Gc<Str>, args: Value) -> Option<PyResult<Value>> {
    let units = string::narrow_units(&fmt)?;
    let tuple = Gc::<Tuple>::exact(args);
    if tuple.is_none() && !(args.is_int() || args.is_str()) {
        return None;
    }
    if rt.shared.get_mut().int_max_str_digits != 0 && rt.shared.get_mut().int_max_str_digits < 20 {
        cold_path();
        return None;
    }
    let count = tuple.map_or(1, tuple::len);
    let argument = |index: usize| tuple.map_or(args, |items| tuple::item(items, index));
    let mut buffer = [0_u8; 24];
    let mut length = 0_usize;
    let mut maximum = if string::is_ascii(fmt) { 127 } else { 255 };
    // Short results are written here while sizing, so the template is parsed only once.
    let mut staged = Staged::new();
    let mut used = 0;
    let mut at = 0;
    while at < units.len() {
        let piece = match narrow_step(units, &mut at)? {
            NarrowStep::Literal(start, end) => {
                staged.put(&units[start..end]);
                end - start
            }
            NarrowStep::Percent => {
                staged.put(b"%");
                1
            }
            NarrowStep::Convert(spec) => {
                if used == count {
                    cold_path();
                    return None;
                }
                let value = argument(used);
                used += 1;
                let piece = narrow_piece(value, spec, &mut buffer)?;
                if let NarrowPiece::Text(text) = piece {
                    maximum = maximum.max(string::maximum_for(text));
                }
                write_piece(&mut staged, spec, piece)
            }
        };
        length = length.checked_add(piece)?;
    }
    if used != count {
        cold_path();
        return None;
    }
    let output = match string::unfilled_allocation(rt, length, maximum) {
        Ok(output) => output,
        Err(raised) => {
            cold_path();
            return Some(Err(raised));
        }
    };
    if let Some(units) = staged.units() {
        string::write_latin1(output, 0, units);
        return Some(Ok(output.value(rt)));
    }
    // Too long to stage: a second pass writes into the string. Nothing below allocates or
    // runs Python: the template and arguments are as validated.
    let mut sink = Direct {
        output,
        position: 0,
    };
    let mut used = 0;
    let mut at = 0;
    while at < units.len() {
        match narrow_step(units, &mut at).expect("validated template") {
            NarrowStep::Literal(start, end) => sink.put(&units[start..end]),
            NarrowStep::Percent => sink.put(b"%"),
            NarrowStep::Convert(spec) => {
                let value = argument(used);
                used += 1;
                let piece = narrow_piece(value, spec, &mut buffer).expect("validated argument");
                write_piece(&mut sink, spec, piece);
            }
        }
    }
    debug_assert_eq!(sink.position, length);
    Some(Ok(output.value(rt)))
}

/// Where the fast path writes Latin-1 output.
trait Latin1Sink {
    /// Appends `units`.
    fn put(&mut self, units: &[u8]);
    /// Appends `count` copies of `unit`.
    fn fill(&mut self, unit: u8, count: usize);
}

/// Bytes of a short result, kept on the stack while the template is sized.
const STAGED: usize = 128;

/// The fast path's first-pass output: the result so far, until it outgrows [`STAGED`].
struct Staged {
    units: [u8; STAGED],
    len: usize,
    overflowed: bool,
}

impl Staged {
    const fn new() -> Self {
        Self {
            units: [0; STAGED],
            len: 0,
            overflowed: false,
        }
    }

    /// The whole result, unless it did not fit.
    fn units(&self) -> Option<&[u8]> {
        (!self.overflowed).then(|| &self.units[..self.len])
    }

    /// The next `count` bytes of the buffer, or `None` (and the buffer given up) when they
    /// do not fit.
    fn reserve(&mut self, count: usize) -> Option<&mut [u8]> {
        if self.overflowed || count > STAGED - self.len {
            self.overflowed = true;
            return None;
        }
        let start = self.len;
        self.len += count;
        Some(&mut self.units[start..start + count])
    }
}

// Out of line: inlined at every piece of the sizing pass, the bounds tests and copies made
// `percent_str` the largest function of json_encode's hot code.
impl Latin1Sink for Staged {
    #[inline(never)]
    fn put(&mut self, units: &[u8]) {
        if let Some(target) = self.reserve(units.len()) {
            target.copy_from_slice(units);
        }
    }

    #[inline(never)]
    fn fill(&mut self, unit: u8, count: usize) {
        if let Some(target) = self.reserve(count) {
            target.fill(unit);
        }
    }
}

/// The fast path's second pass: writes into the fresh, unpublished result string.
struct Direct {
    output: Gc<Str>,
    position: usize,
}

impl Latin1Sink for Direct {
    fn put(&mut self, units: &[u8]) {
        string::write_latin1(self.output, self.position, units);
        self.position += units.len();
    }

    fn fill(&mut self, unit: u8, count: usize) {
        string::fill_latin1(self.output, self.position, unit, count);
        self.position += count;
    }
}

/// Writes one converted piece with its padding to `sink`; returns how many units it wrote.
fn write_piece(sink: &mut impl Latin1Sink, spec: NarrowSpec, piece: NarrowPiece<'_>) -> usize {
    let size = match piece {
        NarrowPiece::Text(text) => string::len(text),
        NarrowPiece::Digits(digits) => digits.len(),
    };
    let padding = spec.width.saturating_sub(size);
    // Only `%d`/`%i` pad with zeros, between the sign and the digits; `-` wins over `0`.
    let zeros = !spec.left && spec.zero && spec.kind != b's';
    if !spec.left && !zeros {
        sink.fill(b' ', padding);
    }
    match piece {
        NarrowPiece::Text(text) => {
            sink.put(string::narrow_units(&text).expect("a Latin-1 str is one byte wide"));
        }
        NarrowPiece::Digits(digits) => {
            let (sign, digits) = match digits.split_first() {
                Some((b'-', rest)) => (&digits[..1], rest),
                _ => (&digits[..0], digits),
            };
            sink.put(sign);
            if zeros {
                sink.fill(b'0', padding);
            }
            sink.put(digits);
        }
    }
    if spec.left {
        sink.fill(b' ', padding);
    }
    size + padding
}

/// Interpolates a bytes or bytearray template, preserving the template's storage family.
/// `bytes % tuple` when the template's only directives are `%s` and `%%` and the tuple holds
/// exactly one exact `bytes` per `%s` (`b'%s: %s' % (name, value)`): the pieces are
/// concatenated directly, as `%s` copies a `bytes` argument unchanged. `None` otherwise.
fn percent_bytes_plain(rt: &mut Rt, template: &[u8], args: Value) -> PyResult<Option<Value>> {
    let Some(arguments) = Gc::<Tuple>::exact(args) else {
        return Ok(None);
    };
    let arguments = tuple::as_slice(&arguments);
    let mut size = 0;
    let mut used = 0;
    let mut at = 0;
    while at < template.len() {
        if template[at] != b'%' {
            size += 1;
            at += 1;
            continue;
        }
        match template.get(at + 1) {
            Some(b'%') => size += 1,
            Some(b's') => {
                let Some(&argument) = arguments.get(used) else {
                    return Ok(None);
                };
                if !rt.is_exact(argument, BuiltinType::Bytes) {
                    return Ok(None);
                }
                size += bytes::len(argument).expect("exact bytes");
                used += 1;
            }
            _ => return Ok(None),
        }
        at += 2;
    }
    if used != arguments.len() {
        return Ok(None);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(size)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
    let mut pieces = arguments.iter();
    let mut at = 0;
    while at < template.len() {
        let byte = template[at];
        at += 1;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        if template[at] == b'%' {
            out.push(b'%');
        } else {
            let piece = Gc::<bytes::Bytes>::downcast(*pieces.next().expect("counted"))
                .expect("exact bytes");
            out.extend_from_slice(bytes::as_bytes(&piece));
        }
        at += 1;
    }
    bytes::from_bytes(rt, &out).map(Some)
}

/// `fmt % args` for a `bytes` or `bytearray` `fmt` (PEP 461 binary formatting).
pub fn percent_bytes(rt: &mut Rt, fmt: Value, args: Value) -> PyResult<Value> {
    let template = bytes::as_vec(fmt).expect("binary formatting receiver is bytes or bytearray");
    if !rt.has_type_flags(fmt, TypeFlags::BYTEARRAY_SUBCLASS)
        && let Some(result) = percent_bytes_plain(rt, &template, args)?
    {
        return Ok(result);
    }
    let template: Vec<u32> = template.into_iter().map(u32::from).collect();
    let text = interpolate(rt, &template, args, Domain::Binary)?.into_points();
    let data: Vec<u8> = text.into_iter().map(|c| c as u8).collect();
    let result = bytes::from_bytes(rt, &data)?;
    if rt.has_type_flags(fmt, TypeFlags::BYTEARRAY_SUBCLASS) {
        let class = rt.ty(BuiltinType::ByteArray);
        typeops::call_type(rt, class, &[result], Value::NONE)
    } else {
        Ok(result)
    }
}

fn interpolate(rt: &mut Rt, template: &[u32], args: Value, domain: Domain) -> PyResult<TextOutput> {
    let mut arguments = Arguments::new(rt, args, domain);
    let mut output = TextOutput::Empty;
    let mut at = 0;
    while at < template.len() {
        if template[at] != 37 {
            let count = template[at..]
                .iter()
                .position(|c| *c == 37)
                .unwrap_or(template.len() - at);
            output.write_points(rt, &template[at..at + count])?;
            at += count;
            continue;
        }
        let start = at;
        at += 1;
        if template.get(at) == Some(&37) {
            output.write_points(rt, &[37])?;
            at += 1;
            continue;
        }
        let mut keyed = None;
        if template.get(at) == Some(&40) {
            if !arguments.mapping {
                let name = type_label(rt, arguments.original)?;
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("format requires a mapping, not {name}"),
                ));
            }
            at += 1;
            let key_start = at;
            let mut depth = 1;
            while at < template.len() {
                match template[at] {
                    40 => depth += 1,
                    41 => depth -= 1,
                    _ => {}
                }
                if depth == 0 {
                    break;
                }
                at += 1;
            }
            if depth != 0 {
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!("stray % or incomplete format key at position {start}"),
                ));
            }
            let key = if domain == Domain::Text {
                string::from_code_points(rt, &template[key_start..at])?
            } else {
                let data: Vec<u8> = template[key_start..at].iter().map(|c| *c as u8).collect();
                bytes::from_bytes(rt, &data)?
            };
            let value = container::getitem(rt, arguments.original, key)?;
            keyed = Some((value, Source::Key(key)));
            arguments.keyed = true;
            at += 1;
        } else if arguments.keyed {
            return Err(rt.raise(
                Exc::ValueError,
                format_args!("format requires a parenthesised mapping key at position {start}"),
            ));
        }
        let mut spec = Spec::empty(0);
        let (mut left, zero) = flags(template, &mut at, &mut spec);
        if template.get(at) == Some(&42) {
            let (value, source) = star_argument(rt, &mut arguments, keyed.is_some(), start)?;
            let width = star(rt, value, source, Star::Width)?;
            if width < 0 {
                left = true;
            }
            spec.width = if width == isize::MIN {
                0
            } else {
                width.unsigned_abs()
            };
            at += 1;
        } else {
            spec.width = decimal(rt, template, &mut at, "width", start)?;
        }
        if template.get(at) == Some(&46) {
            at += 1;
            let precision = if template.get(at) == Some(&42) {
                let (value, source) = star_argument(rt, &mut arguments, keyed.is_some(), start)?;
                let precision = star(rt, value, source, Star::Precision)?.max(0) as usize;
                at += 1;
                precision
            } else {
                decimal(rt, template, &mut at, "precision", start)?
            };
            if precision > i32::MAX as usize {
                return Err(rt.raise(
                    Exc::ValueError,
                    format_args!("precision too big at position {start}"),
                ));
            }
            spec.precision = Some(precision);
        }
        if template
            .get(at)
            .is_some_and(|c| matches!(c, 104 | 108 | 76))
        {
            at += 1;
        }
        let Some(kind) = template.get(at).copied() else {
            return Err(rt.raise(Exc::ValueError, format_args!("stray % at position {start}")));
        };
        let supported = matches!(
            kind,
            100 | 105 | 117 | 111 | 120 | 88 | 101 | 69 | 102 | 70 | 103 | 71 | 99 | 115 | 114 | 97
        ) || kind == 98 && domain == Domain::Binary;
        // CPython fetches the argument before it checks the conversion type.
        let (argument, source) = match keyed {
            Some(keyed) => keyed,
            None => arguments.next(rt)?,
        };
        if !supported {
            return Err(unsupported(rt, kind, start, at, domain));
        }
        at += 1;
        spec.kind = kind;
        set_padding(&mut spec, left, zero);
        let text = match kind {
            100 | 105 | 117 | 111 | 120 | 88 => integer(rt, argument, source, &spec)?,
            101 | 69 | 102 | 70 | 103 | 71 => {
                let value = real_number(rt, argument, source, kind)?;
                let (digits, negative) = float_digits(rt, value, &spec)?;
                signed_digits(rt, &digits, negative, "", 3, &spec)?
            }
            99 => {
                let character = character(rt, argument, source, domain)?;
                spec.fill = 32;
                spec.align = Some(if left { 60 } else { 62 });
                pad(rt, vec![character], &spec, 62, 0)?
            }
            _ => {
                let mut text = if domain == Domain::Text {
                    let value = text_conversion(rt, argument, kind)?;
                    let text = Gc::<Str>::downcast(value).expect("text conversion returns str");
                    let length = string::len(text);
                    if spec.width <= length && spec.precision.is_none_or(|p| p >= length) {
                        output.write_value(rt, value)?;
                        continue;
                    }
                    string::code_points(text)
                        .take(spec.precision.unwrap_or(length))
                        .collect()
                } else {
                    binary_conversion(rt, argument, source, kind)?
                };
                if let Some(precision) = spec.precision {
                    text.truncate(precision);
                }
                spec.fill = 32;
                spec.align = Some(if left { 60 } else { 62 });
                pad(rt, text, &spec, 62, 0)?
            }
        };
        output.write_points(rt, &text)?;
    }
    arguments.finish(rt, domain)?;
    Ok(output)
}

/// The argument a `*` width or precision takes from the argument tuple; a `ValueError`
/// after a mapping key.
fn star_argument(
    rt: &mut Rt,
    arguments: &mut Arguments,
    keyed: bool,
    start: usize,
) -> PyResult<(Value, Source)> {
    if keyed {
        return Err(rt.raise(
            Exc::ValueError,
            format_args!("* cannot be used with a parenthesised mapping key at position {start}"),
        ));
    }
    if arguments.tuple.is_none() {
        // A `*` takes its value from an argument tuple only.
        return Err(rt.raise(
            Exc::TypeError,
            "not enough arguments for format string (got 1)",
        ));
    }
    arguments.next(rt)
}

/// The `ValueError` for conversion type `kind` at `index` of the directive at `start`:
/// letters are unsupported conversions, anything else an unexpected character.
fn unsupported(rt: &mut Rt, kind: u32, start: usize, index: usize, domain: Domain) -> Raised {
    if char::from_u32(kind).is_some_and(|c| c.is_ascii_alphabetic()) {
        let letter = char::from_u32(kind).expect("ASCII letter");
        return rt.raise(
            Exc::ValueError,
            format_args!("unsupported format %{letter} at position {start}"),
        );
    }
    let quoted = |c: char| {
        if c == '\'' {
            "\"'\"".to_owned()
        } else {
            format!("'{c}'")
        }
    };
    let character = match char::from_u32(kind) {
        Some(c) if (32..127).contains(&kind) => quoted(c),
        _ if domain == Domain::Binary => format!("with code 0x{kind:02x}"),
        Some(c) if unicode::isprintable(kind) => format!("{} (U+{kind:04X})", quoted(c)),
        _ => format!("U+{kind:04X}"),
    };
    rt.raise(
        Exc::ValueError,
        format_args!(
            "stray % at position {start} or unexpected format character {character} at \
             position {index}"
        ),
    )
}

/// Reads the shared percent flags, leaving width and precision to the caller.
fn flags(template: &[u32], at: &mut usize, spec: &mut Spec) -> (bool, bool) {
    let mut left = false;
    let mut zero = false;
    while let Some(flag) = template.get(*at) {
        match *flag {
            45 => left = true,
            43 => spec.sign = Some(43),
            32 => {
                if spec.sign.is_none() {
                    spec.sign = Some(32);
                }
            }
            35 => spec.alternate = true,
            48 => zero = true,
            _ => break,
        }
        *at += 1;
    }
    (left, zero)
}

const fn set_padding(spec: &mut Spec, left: bool, zero: bool) {
    spec.align = Some(if left {
        60
    } else if zero {
        61
    } else {
        62
    });
    spec.fill = if zero && !left { 48 } else { 32 };
}

/// A decimal width or precision; `ValueError: <what> too big at position <start>` beyond
/// `isize`.
fn decimal(
    rt: &mut Rt,
    template: &[u32],
    at: &mut usize,
    what: &str,
    start: usize,
) -> PyResult<usize> {
    scan_decimal(template, at).ok_or_else(|| {
        rt.raise(
            Exc::ValueError,
            format_args!("{what} too big at position {start}"),
        )
    })
}

fn scan_decimal(template: &[u32], at: &mut usize) -> Option<usize> {
    let mut value = 0_usize;
    while let Some(c) = template.get(*at).copied().filter(|c| (48..=57).contains(c)) {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add((c - 48) as usize))
            .filter(|v| isize::try_from(*v).is_ok())?;
        *at += 1;
    }
    Some(value)
}

#[derive(Clone, Copy)]
enum Star {
    Width,
    Precision,
}

fn star(rt: &mut Rt, value: Value, source: Source, kind: Star) -> PyResult<isize> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        let name = type_label(rt, value)?;
        return Err(argument_error(
            rt,
            source,
            Exc::TypeError,
            format_args!("* requires int, not {name}"),
        ));
    }
    let value = int::to_exact(rt, value)?;
    let fits = int::to_i64(value).filter(|&v| match kind {
        Star::Width => isize::try_from(v).is_ok(),
        Star::Precision => i32::try_from(v).is_ok(),
    });
    let Some(value) = fits else {
        let what = match kind {
            Star::Width => "width",
            Star::Precision => "precision",
        };
        return Err(argument_error(
            rt,
            source,
            Exc::OverflowError,
            format_args!("too big for {what}"),
        ));
    };
    Ok(value as isize)
}

fn integer(rt: &mut Rt, argument: Value, source: Source, spec: &Spec) -> PyResult<Vec<u32>> {
    let decimal = matches!(spec.kind, 100 | 105 | 117);
    let value = if decimal {
        number::to_int(rt, argument)
    } else {
        number::index(rt, argument)
    };
    let value = match value {
        Err(_) if rt.catch(Exc::TypeError) => {
            let kind = char::from_u32(spec.kind).expect("integer presentation is ASCII");
            let required = if decimal {
                "a real number"
            } else {
                "an integer"
            };
            let name = type_label(rt, argument)?;
            return Err(argument_error(
                rt,
                source,
                Exc::TypeError,
                format_args!("%{kind} requires {required}, not {name}"),
            ));
        }
        other => other?,
    };
    let radix = match spec.kind {
        111 => 8,
        120 | 88 => 16,
        _ => 10,
    };
    let mut digits = if radix == 10 {
        decimal_digits(rt, value)?
    } else {
        int::radix_text(value, radix)
    };
    if spec.kind == 88 {
        digits.make_ascii_uppercase();
    }
    let zeros = spec.precision.unwrap_or(0).saturating_sub(digits.len());
    if zeros != 0 {
        let mut padded = String::new();
        padded
            .try_reserve(zeros.saturating_add(digits.len()))
            .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        padded.extend(repeat_n('0', zeros));
        padded.push_str(&digits);
        digits = padded;
    }
    let prefix = if spec.alternate {
        match spec.kind {
            111 => "0o",
            120 => "0x",
            88 => "0X",
            _ => "",
        }
    } else {
        ""
    };
    signed_digits(rt, &digits, int::is_negative(value), prefix, 3, spec)
}

/// The float a `%e`/`%f`/`%g` conversion formats; any `TypeError` on the way (no float
/// protocol, a bad `__float__` result, one raised inside it) becomes CPython 3.15's
/// `format argument …: %f requires a real number, not T`.
fn real_number(rt: &mut Rt, argument: Value, source: Source, kind: u32) -> PyResult<f64> {
    match real_value(rt, argument) {
        Ok(Some(value)) => Ok(value),
        Err(_) if rt.catch(Exc::TypeError) => Err(real_required(rt, argument, source, kind)),
        Ok(None) => Err(real_required(rt, argument, source, kind)),
        Err(raised) => Err(raised),
    }
}

fn real_required(rt: &mut Rt, argument: Value, source: Source, kind: u32) -> Raised {
    let kind = char::from_u32(kind).expect("float presentation is ASCII");
    let name = match type_label(rt, argument) {
        Ok(name) => name,
        Err(raised) => return raised,
    };
    argument_error(
        rt,
        source,
        Exc::TypeError,
        format_args!("%{kind} requires a real number, not {name}"),
    )
}

/// `argument` as a float through the float protocol; `None` without one, a `TypeError` for
/// a `__float__` result that is not a float.
fn real_value(rt: &mut Rt, argument: Value) -> PyResult<Option<f64>> {
    if argument.is_float() {
        return Ok(Some(argument.as_f64()));
    }
    if rt.has_type_flags(argument, TypeFlags::FLOAT_SUBCLASS) {
        return Ok(Some(
            rt.fields(argument)
                .expect("float subclass has fields")
                .get(0)
                .as_f64(),
        ));
    }
    if rt.has_type_flags(argument, TypeFlags::INT_SUBCLASS) {
        let value = int::to_exact(rt, argument)?;
        return integer_float(rt, value).map(Some);
    }
    if let Some(value) = call_slot(rt, Slot::Float, argument, &[])? {
        if value.is_float() {
            return Ok(Some(value.as_f64()));
        }
        if rt.has_type_flags(value, TypeFlags::FLOAT_SUBCLASS) {
            return Ok(Some(
                rt.fields(value)
                    .expect("float subclass has fields")
                    .get(0)
                    .as_f64(),
            ));
        }
        return Err(typeops::bad_result(
            rt,
            argument,
            "__float__",
            "a float",
            value,
        ));
    }
    if rt.type_of(argument).slot(Slot::Index).is_some() {
        let value = number::index(rt, argument)?;
        return integer_float(rt, value).map(Some);
    }
    Ok(None)
}

fn binary_conversion(
    rt: &mut Rt,
    argument: Value,
    source: Source,
    kind: u32,
) -> PyResult<Vec<u32>> {
    if matches!(kind, 115 | 98) {
        if let Some(data) = bytes::as_vec(argument) {
            return Ok(data.into_iter().map(u32::from).collect());
        }
        if let Some(value) = call_slot(rt, Slot::Bytes, argument, &[])? {
            if rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS) {
                return Ok(bytes::as_vec(value)
                    .expect("bytes family")
                    .into_iter()
                    .map(u32::from)
                    .collect());
            }
            return Err(typeops::bad_result(
                rt,
                argument,
                "__bytes__",
                "a bytes",
                value,
            ));
        }
        let name = type_label(rt, argument)?;
        return Err(argument_error(
            rt,
            source,
            Exc::TypeError,
            format_args!(
                "%b requires a bytes-like object, or an object that implements __bytes__, not {name}"
            ),
        ));
    }
    let text = repr::ascii(rt, argument)?;
    Ok(
        string::code_points(Gc::<Str>::downcast(text).expect("text conversion returns str"))
            .collect(),
    )
}

fn text_conversion(rt: &mut Rt, argument: Value, kind: u32) -> PyResult<Value> {
    match kind {
        97 => repr::ascii(rt, argument),
        114 => repr::repr(rt, argument),
        _ => repr::to_str(rt, argument),
    }
}

fn character(rt: &mut Rt, argument: Value, source: Source, domain: Domain) -> PyResult<u32> {
    let required = if domain == Domain::Text {
        "%c requires an integer or a unicode character, not"
    } else {
        "%c requires an integer in range(256) or a single byte, not"
    };
    if domain == Domain::Text {
        if let Some(text) = Gc::<Str>::downcast(argument) {
            let len = string::len(text);
            if len == 1 {
                return Ok(string::code_point_at(text, 0));
            }
            return Err(argument_error(
                rt,
                source,
                Exc::TypeError,
                format_args!("{required} a string of length {len}"),
            ));
        }
    } else {
        let family = rt.type_of(argument).flags();
        let name = if family.contains(TypeFlags::BYTES_SUBCLASS) {
            Some("bytes")
        } else if family.contains(TypeFlags::BYTEARRAY_SUBCLASS) {
            Some("bytearray")
        } else {
            None
        };
        if let Some(name) = name {
            let data = bytes::as_vec(argument).expect("bytes family");
            if data.len() == 1 {
                return Ok(u32::from(data[0]));
            }
            return Err(argument_error(
                rt,
                source,
                Exc::TypeError,
                format_args!("{required} a {name} object of length {}", data.len()),
            ));
        }
    }
    let value = match number::index(rt, argument) {
        Err(_) if rt.catch(Exc::TypeError) => {
            let name = type_label(rt, argument)?;
            return Err(argument_error(
                rt,
                source,
                Exc::TypeError,
                format_args!("{required} {name}"),
            ));
        }
        other => other?,
    };
    let limit = if domain == Domain::Text {
        0x110000
    } else {
        256
    };
    if let Some(value) = int::to_i64(value).filter(|v| (0..limit).contains(v)) {
        return Ok(value as u32);
    }
    let range = if domain == Domain::Text {
        "range(0x110000)"
    } else {
        "range(256)"
    };
    Err(argument_error(
        rt,
        source,
        Exc::OverflowError,
        format_args!("%c argument not in {range}"),
    ))
}
