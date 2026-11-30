//! Format specs parsed once into one word, and single-pass formatting of exact ints, floats and
//! strs by such a word: the text is laid out in one presized buffer and copied into the
//! result string, the only allocation.

use core::cell::Cell;
use core::hint::{cold_path, unlikely};
use core::iter::repeat_n;
use core::mem::MaybeUninit;
use core::ptr;
use core::slice;

use abi::{Kind, Value};

use super::spec::Spec;
use super::{decimal_digits, float_digits_into, integer_float};
use crate::error::{ErrArg, Exc, PyResult};
use crate::layout::{Gc, copy_bytes};
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::{int, repr};

/// Bits 0–1: the conversion applied first (0 none, 1 `!s`, 2 `!r`, 3 `!a`).
const CONVERSION_MASK: u64 = 0b11;
/// Bits 2–3: the class of the (converted) value the spec was checked against.
const CLASS_SHIFT: u32 = 2;
/// An exact int (immediate or big).
const CLASS_INT: u64 = 1;
/// A float.
const CLASS_FLOAT: u64 = 2;
/// An exact str.
const CLASS_STR: u64 = 3;
/// Bits 4–7: the presentation type, an index into [`KINDS`].
const KIND_SHIFT: u32 = 4;
/// Bits 8–10: the alignment, 0 for none or one more than its index into [`ALIGNS`].
const ALIGN_SHIFT: u32 = 8;
/// Bits 11–12: the sign option, 0 for none or one more than its index into [`SIGNS`].
const SIGN_SHIFT: u32 = 11;
/// Bit 13: `#`.
const ALTERNATE: u64 = 1 << 13;
/// Bit 14: `z`.
const COERCE_ZERO: u64 = 1 << 14;
/// Bits 15–16: the thousands separator, 0 for none or one more than its index into
/// [`SEPARATORS`].
const GROUP_SHIFT: u32 = 15;
/// Bits 17–37: the fill code point.
const FILL_SHIFT: u32 = 17;
/// Bits 38–51: the width.
const WIDTH_SHIFT: u32 = 38;
/// The widest width a compact spec holds.
const WIDTH_MAX: usize = (1 << 14) - 1;
/// Bits 52–63: one more than the precision, 0 for none.
const PRECISION_SHIFT: u32 = 52;
/// The largest precision a compact spec holds.
const PRECISION_MAX: usize = (1 << 12) - 2;

/// The presentation types a compact spec holds: none, then `d x X o b e E f F g G % s`.
const KINDS: [u32; 14] = [0, 100, 120, 88, 111, 98, 101, 69, 102, 70, 103, 71, 37, 115];
/// `<`, `>`, `=`, `^`.
const ALIGNS: [u32; 4] = [60, 62, 61, 94];
/// `+`, `-`, space.
const SIGNS: [u32; 3] = [43, 45, 32];
/// `,`, `_`.
const SEPARATORS: [u32; 2] = [44, 95];

/// The word of an empty spec for an int: `d`, a space fill and nothing else.
const PLAIN_INT: u64 = (CLASS_INT << CLASS_SHIFT) | (1 << KIND_SHIFT) | (32 << FILL_SHIFT);

/// A template field with an immediate integer or exact string operand and optional
/// `padStart`/`padEnd` using a single non-surrogate UTF-16 code unit.
pub fn js_template_word(integer: bool, width: usize, fill: u32, at_start: bool) -> Option<u64> {
    if width > WIDTH_MAX || fill > 0xffff || matches!(fill, 0xd800..=0xdfff) {
        return None;
    }
    let (class, kind) = if integer { (CLASS_INT, 1) } else { (CLASS_STR, 13) };
    let align = if at_start { 2 } else { 1 };
    Some((class << CLASS_SHIFT)
        | (kind << KIND_SHIFT)
        | (align << ALIGN_SHIFT)
        | (u64::from(fill) << FILL_SHIFT)
        | ((width as u64) << WIDTH_SHIFT))
}

/// The bytes of a number's text kept on the native stack; longer texts take a heap buffer.
const INLINE_TEXT: usize = 96;
/// The largest digit buffer [`float`] keeps for the next call.
const KEPT_FLOAT_TEXT: usize = 1 << 12;

/// The [`compact_spec`] results remembered per thread, slots picked by a hash of the key.
const SPEC_MEMOS: usize = 8;
/// The longest spec text a memo slot holds.
const SPEC_MEMO_TEXT: usize = 16;

/// A remembered [`compact_spec`] result: the narrow spec text zero-padded to
/// [`SPEC_MEMO_TEXT`] bytes, a key packing its length, the value class and the conversion
/// (0 for an unused slot), and the word (0 when the spec has none).
#[derive(Clone, Copy)]
struct SpecMemo {
    text: u128,
    key: u64,
    word: u64,
}

thread_local! {
    /// The digit text [`float`] reuses between calls.
    static FLOAT_TEXT: Cell<String> = const { Cell::new(String::new()) };
    /// Spec words already computed: an f-string field formats by the same spec text each
    /// time it runs, and its word depends only on that text, the class and the conversion.
    static SPEC_MEMO: [Cell<SpecMemo>; SPEC_MEMOS] =
        const { [const { Cell::new(SpecMemo { text: 0, key: 0, word: 0 }) }; SPEC_MEMOS] };
}

/// The compact form of `spec` for formatting `value` after `conversion`, if it has one.
///
/// `conversion` is 0 none, 1 `!s`, 2 `!r`, 3 `!a`. `None` unless the value is an int, float or exact str and the spec is
/// one the compact formatter takes and formatting cannot reject.
pub fn compact_spec(value: Value, spec: Gc<Str>, conversion: u32) -> Option<u64> {
    let class = match (value.kind(), conversion) {
        (Kind::Int | Kind::BigInt | Kind::Float | Kind::Str, 1..=3) | (Kind::Str, 0) => CLASS_STR,
        (Kind::Int, 0) => CLASS_INT,
        (Kind::BigInt, 0) if string::len(spec) != 0 => CLASS_INT,
        (Kind::Float, 0) => CLASS_FLOAT,
        _ => return None,
    };
    let default = match class {
        CLASS_INT => 100,
        CLASS_FLOAT => 0,
        _ => 115,
    };
    let scanned = if let Some(units) = string::narrow_units(&spec) {
        if units.len() <= SPEC_MEMO_TEXT {
            return memo_spec(units, class, conversion, default);
        }
        Spec::scan(units, default)
    } else {
        let mut chars = [0_u32; 16];
        let length = string::len(spec);
        if length > chars.len() {
            return None;
        }
        for (slot, c) in chars.iter_mut().zip(string::code_points(spec)) {
            *slot = c;
        }
        Spec::scan(&chars[..length], default)
    };
    encode(&scanned.ok()?, class, conversion)
}

/// [`compact_spec`] of the short narrow spec `units` through the thread's memo.
#[inline]
fn memo_spec(units: &[u8], class: u64, conversion: u32, default: u32) -> Option<u64> {
    let mut padded = [0_u8; SPEC_MEMO_TEXT];
    // SAFETY: `units` holds at most `SPEC_MEMO_TEXT` bytes.
    unsafe { copy_bytes(units.as_ptr(), padded.as_mut_ptr(), units.len()) };
    let text = u128::from_le_bytes(padded);
    let key = 1 | ((units.len() as u64) << 8) | (class << 16) | (u64::from(conversion) << 24);
    let hash = ((text as u64) ^ ((text >> 64) as u64).rotate_left(29) ^ key)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let index = (hash >> (u64::BITS - SPEC_MEMOS.ilog2())) as usize;
    let memo = SPEC_MEMO.with(|memos| memos[index].get());
    if memo.key == key && memo.text == text {
        return (memo.word != 0).then_some(memo.word);
    }
    let word = Spec::scan(units, default)
        .ok()
        .and_then(|spec| encode(&spec, class, conversion));
    SPEC_MEMO.with(|memos| {
        memos[index].set(SpecMemo {
            text,
            key,
            word: word.unwrap_or(0),
        })
    });
    word
}

/// Encodes an already parsed percent spec for an exact argument kind.
pub(super) fn percent_word(spec: &Spec, kind: Kind) -> Option<u64> {
    let class = match kind {
        Kind::Str => CLASS_STR,
        Kind::Int | Kind::BigInt => CLASS_INT,
        Kind::Float => CLASS_FLOAT,
        _ => return None,
    };
    encode(spec, class, 0)
}

/// The word of `spec`, checked against a value of `class`; `None` when formatting would
/// reject it or a field does not fit.
fn encode(spec: &Spec, class: u64, conversion: u32) -> Option<u64> {
    let float_kind = matches!(spec.kind, 101 | 69 | 102 | 70 | 103 | 71 | 37);
    let accepted = match class {
        CLASS_INT => {
            float_kind
                || (matches!(spec.kind, 100 | 120 | 88 | 111 | 98)
                    && spec.precision.is_none()
                    && !spec.coerce_zero)
        }
        CLASS_FLOAT => float_kind || spec.kind == 0,
        _ => {
            spec.kind == 115
                && spec.sign.is_none()
                && !spec.coerce_zero
                && !spec.alternate
                && spec.align != Some(61)
        }
    };
    if !accepted
        || spec.fraction_grouping.is_some()
        || spec.width > WIDTH_MAX
        || spec
            .precision
            .is_some_and(|precision| precision > PRECISION_MAX)
    {
        return None;
    }
    let kind = index_of(&KINDS, Some(spec.kind))?;
    let align = optional_index(&ALIGNS, spec.align)?;
    let sign = optional_index(&SIGNS, spec.sign)?;
    let group = optional_index(&SEPARATORS, spec.grouping)?;
    let precision = spec.precision.map_or(0, |precision| precision as u64 + 1);
    let mut flags = 0;
    if spec.alternate {
        flags |= ALTERNATE;
    }
    if spec.coerce_zero {
        flags |= COERCE_ZERO;
    }
    Some(
        u64::from(conversion)
            | (class << CLASS_SHIFT)
            | (kind << KIND_SHIFT)
            | (align << ALIGN_SHIFT)
            | (sign << SIGN_SHIFT)
            | flags
            | (group << GROUP_SHIFT)
            | (u64::from(spec.fill) << FILL_SHIFT)
            | ((spec.width as u64) << WIDTH_SHIFT)
            | (precision << PRECISION_SHIFT),
    )
}

/// The index of `value` in `table`.
fn index_of(table: &[u32], value: Option<u32>) -> Option<u64> {
    let value = value?;
    table
        .iter()
        .position(|&entry| entry == value)
        .map(|index| index as u64)
}

/// 0 for no option, else one more than the option's index in `table`.
fn optional_index(table: &[u32], value: Option<u32>) -> Option<u64> {
    match value {
        None => Some(0),
        Some(_) => index_of(table, value).map(|index| index + 1),
    }
}

/// The spec a word holds.
#[inline(always)]
fn decode(word: u64) -> Spec {
    let field = |shift: u32, bits: u32| ((word >> shift) & ((1 << bits) - 1)) as usize;
    let pick =
        |table: &[u32], index: usize| index.checked_sub(1).and_then(|i| table.get(i).copied());
    Spec {
        fill: field(FILL_SHIFT, 21) as u32,
        align: pick(&ALIGNS, field(ALIGN_SHIFT, 3)),
        sign: pick(&SIGNS, field(SIGN_SHIFT, 2)),
        coerce_zero: word & COERCE_ZERO != 0,
        alternate: word & ALTERNATE != 0,
        width: field(WIDTH_SHIFT, 14),
        grouping: pick(&SEPARATORS, field(GROUP_SHIFT, 2)),
        fraction_grouping: None,
        precision: field(PRECISION_SHIFT, 12).checked_sub(1),
        kind: KINDS.get(field(KIND_SHIFT, 4)).copied().unwrap_or(0),
    }
}

/// Formats `value` by the word [`compact_spec`] made for a value of its kind (and the same
/// conversion).
pub fn format_compact(rt: &mut Rt, value: Value, word: u64) -> PyResult<Value> {
    let value = match word & CONVERSION_MASK {
        1 => repr::to_str(rt, value)?,
        2 => repr::repr(rt, value)?,
        3 => repr::ascii(rt, value)?,
        _ => value,
    };
    if word == PLAIN_INT && value.is_int() {
        return decimal(rt, value);
    }
    let spec = decode(word);
    let text = Gc::<Str>::exact(value);
    match ((word >> CLASS_SHIFT) & 3, text) {
        (CLASS_INT, _) if value.is_int() || value.is_bigint() => integer(rt, value, &spec),
        (CLASS_FLOAT, _) if value.is_float() => float(rt, value.as_f64(), &spec),
        (CLASS_STR, Some(text)) => text_field(rt, text, &spec),
        _ => Err(rt.raise(
            Exc::SystemError,
            "compact format spec made for another kind of value",
        )),
    }
}

/// The decimal text of the immediate int `value`, written straight into its new string.
pub(super) fn decimal(rt: &mut Rt, value: Value) -> PyResult<Value> {
    let number = value.as_int();
    // No immediate int has more than 19 digits.
    let limit = rt.shared.get_mut().int_max_str_digits;
    if limit != 0 && limit < 19 && string::decimal_count(number.unsigned_abs()) > limit {
        cold_path();
        return int::repr(rt, value);
    }
    string::from_i64(rt, number)
}

/// The shared one-character string of `cp`, when it exists.
#[inline]
fn shared_char(rt: &Rt, cp: u32) -> Option<Value> {
    let shared = *rt.shared.get().consts.latin1_chars.get(cp as usize)?;
    (!shared.is_unbound()).then_some(shared)
}

/// The decimal digits of `magnitude`, two per division, at the end of `buffer`.
#[inline(always)]
fn magnitude_ascii(magnitude: u64, buffer: &mut [u8; 20]) -> &[u8] {
    let count = string::decimal_count(magnitude);
    let at = buffer.len() - count;
    // SAFETY: the `count` digits of `magnitude` fill the end of the 20-byte buffer.
    unsafe { string::write_decimal(buffer.as_mut_ptr().add(at), count, magnitude, false) };
    &buffer[at..]
}

/// The digits of `magnitude` in radix `1 << bits` (2, 8 or 16), at the end of `buffer`.
#[inline]
fn radix_ascii(mut magnitude: u64, bits: u32, upper: bool, buffer: &mut [u8; 64]) -> &[u8] {
    let symbols = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mask = (1_u64 << bits) - 1;
    let mut at = buffer.len();
    loop {
        at -= 1;
        buffer[at] = symbols[(magnitude & mask) as usize];
        magnitude >>= bits;
        if magnitude == 0 {
            break;
        }
    }
    &buffer[at..]
}

/// The sign character a number shows.
#[inline(always)]
fn sign_of(negative: bool, spec: &Spec) -> Option<u8> {
    if negative {
        Some(b'-')
    } else {
        spec.sign.filter(|&sign| sign != 45).map(|sign| sign as u8)
    }
}

/// True for the float presentation types (`e E f F g G %`).
const fn is_float_kind(kind: u32) -> bool {
    matches!(kind, 101 | 69 | 102 | 70 | 103 | 71 | 37)
}

/// True when the runtime's integer digit limit is below the longest immediate int, so the
/// general path checks it.
const fn digits_limited(rt: &Rt) -> bool {
    unlikely(rt.shared.get().int_max_str_digits != 0 && rt.shared.get().int_max_str_digits < 20)
}

/// The base prefix `#` asks for with an integer presentation type.
const fn prefix_of(spec: &Spec) -> &'static [u8] {
    match (spec.alternate, spec.kind) {
        (true, 98) => b"0b",
        (true, 111) => b"0o",
        (true, 120) => b"0x",
        (true, 88) => b"0X",
        _ => b"",
    }
}

/// Integer digits per separator for an integer presentation type.
const fn group_of(spec: &Spec) -> usize {
    if spec.kind == 100 { 3 } else { 4 }
}

/// The number of an immediate int for an integer presentation type, its digits written into
/// one of the buffers.
#[inline(always)]
fn small_number<'a>(
    value: i64,
    spec: &Spec,
    decimal: &'a mut [u8; 20],
    radix: &'a mut [u8; 64],
) -> Number<'a> {
    let magnitude = value.unsigned_abs();
    let integer = match spec.kind {
        98 => radix_ascii(magnitude, 1, false, radix),
        111 => radix_ascii(magnitude, 3, false, radix),
        120 => radix_ascii(magnitude, 4, false, radix),
        88 => radix_ascii(magnitude, 4, true, radix),
        _ => magnitude_ascii(magnitude, decimal),
    };
    Number {
        sign: sign_of(value < 0, spec),
        prefix: prefix_of(spec),
        integer,
        tail: b"",
    }
}

/// Writes `value` with the integer spec `word` into `out` when it is ASCII and fits; its
/// length. Out of [`AsciiPlan::layout`]'s plain-field loop.
#[inline(never)]
fn render_int(value: i64, word: u64, out: &mut [u8]) -> Option<usize> {
    let spec = decode(word);
    let mut decimal = [0; 20];
    let mut radix = [0; 64];
    let number = small_number(value, &spec, &mut decimal, &mut radix);
    Layout::of(&number, group_of(&spec), &spec).render(&number, spec.fill, out)
}

/// The number of float digits `text` (from [`float_digits_into`]).
fn float_number<'a>(text: &'a str, negative: bool, spec: &Spec) -> Number<'a> {
    let digits = text.as_bytes();
    let integer_end = digits
        .iter()
        .position(|c| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let (integer, tail) = digits.split_at(integer_end);
    Number {
        sign: sign_of(negative, spec),
        prefix: b"",
        integer,
        tail,
    }
}

/// Formats an exact int: integer presentation types directly, float ones as its float.
fn integer(rt: &mut Rt, value: Value, spec: &Spec) -> PyResult<Value> {
    if is_float_kind(spec.kind) {
        let number = if value.is_int() {
            value.as_int() as f64
        } else {
            integer_float(rt, value)?
        };
        return float(rt, number, spec);
    }
    if value.is_int() && !digits_limited(rt) {
        let mut decimal = [0_u8; 20];
        let mut radix = [0_u8; 64];
        let number = small_number(value.as_int(), spec, &mut decimal, &mut radix);
        return numeric_text(rt, &number, group_of(spec), spec);
    }
    let big = match spec.kind {
        98 => int::radix_text(value, 2),
        111 => int::radix_text(value, 8),
        120 => int::radix_text(value, 16),
        88 => int::radix_text(value, 16).to_ascii_uppercase(),
        _ => decimal_digits(rt, value)?,
    };
    let number = Number {
        sign: sign_of(int::is_negative(value), spec),
        prefix: prefix_of(spec),
        integer: big.as_bytes(),
        tail: b"",
    };
    numeric_text(rt, &number, group_of(spec), spec)
}

/// Formats a float (or an int's float): digits into the reused buffer, then laid out once.
fn float(rt: &mut Rt, value: f64, spec: &Spec) -> PyResult<Value> {
    let mut text = FLOAT_TEXT.take();
    text.clear();
    let result = float_digits_into(rt, value, spec, &mut text)
        .and_then(|negative| numeric_text(rt, &float_number(&text, negative, spec), 3, spec));
    if text.capacity() <= KEPT_FLOAT_TEXT {
        FLOAT_TEXT.set(text);
    }
    result
}

/// The most bytes of field text a plan lays out on the native stack.
const PLAN_TEXT: usize = 128;
/// The most pieces a plan joins.
const PLAN_PIECES: usize = 16;

/// One piece of a planned string.
#[derive(Clone, Copy)]
enum Piece {
    /// A str copied whole.
    Text(Gc<Str>),
    /// `len` ASCII bytes at `at` of the plan's text buffer.
    Ascii { at: usize, len: usize },
    /// The first `count` code points of a str between `left` and `right` copies of `fill`.
    Padded {
        text: Gc<Str>,
        count: usize,
        left: usize,
        right: usize,
        fill: u32,
    },
}

/// `BUILD_STR` by a plan, with one allocation; `None` when the plan or a value is malformed.
///
/// Each item is an exact str, `None` (the next exact str operand), or two ints holding
/// halves of a compact word (the next operand formatted by it). A leading `undefined`
/// selects JS template semantics for these items, including UTF-16 padding and joining.
/// Python fields that cannot be laid out in place make their own string first.
pub fn build_plan(rt: &mut Rt, items: &[Value], values: &[Value]) -> Option<PyResult<Value>> {
    if let Some((&Value::UNDEFINED, items)) = items.split_first() {
        return build_js_plan(rt, items, values);
    }
    let mut pieces = [const { MaybeUninit::<Piece>::uninit() }; PLAN_PIECES];
    let mut count = 0;
    let mut arena = [0_u8; PLAN_TEXT];
    let mut used = 0;
    let mut float_text = String::new();
    let mut values = values.iter().copied();
    let mut items = items.iter().copied();
    while let Some(item) = items.next() {
        if count == PLAN_PIECES {
            cold_path();
            return None;
        }
        let piece = if let Some(text) = Gc::<Str>::exact(item) {
            Piece::Text(text)
        } else if item.is_none() {
            Piece::Text(Gc::<Str>::exact(values.next()?)?)
        } else {
            let low = items.next()?;
            if !item.is_int() || !low.is_int() {
                cold_path();
                return None;
            }
            let (high, low) = (item.as_int() as u64, low.as_int() as u64);
            let word = (high << 32) | (low & 0xffff_ffff);
            let value = values.next()?;
            match plan_field(rt, value, word, &mut arena, used, &mut float_text) {
                Ok(piece) => piece?,
                Err(raised) => {
                    cold_path();
                    return Some(Err(raised));
                }
            }
        };
        if let Piece::Ascii { at, len } = piece {
            used = at + len;
        }
        pieces[count].write(piece);
        count += 1;
    }
    // SAFETY: the first `count` pieces were written above.
    let pieces = unsafe { slice::from_raw_parts(pieces.as_ptr().cast::<Piece>(), count) };
    Some(join_pieces(rt, pieces, &arena))
}

#[derive(Clone, Copy)]
enum JsField {
    Text(Gc<Str>),
    Int(i64),
}

#[derive(Clone, Copy)]
struct JsPiece {
    field: JsField,
    count: usize,
    units: usize,
    left: usize,
    right: usize,
    fill: u32,
}

/// The length of an immediate int's decimal text, its sign included.
fn int_units(number: i64) -> usize {
    number.unsigned_abs().checked_ilog10().unwrap_or(0) as usize + 1 + usize::from(number < 0)
}

struct JsPieces<'a> {
    items: slice::Iter<'a, Value>,
    values: slice::Iter<'a, Value>,
}

impl<'a> JsPieces<'a> {
    fn new(items: &'a [Value], values: &'a [Value]) -> Self {
        Self { items: items.iter(), values: values.iter() }
    }

    /// The operand of `item` with its field width, fill and whether the fill comes first.
    #[inline]
    fn operand(&mut self, item: Value) -> Option<(Value, usize, u32, bool)> {
        Some(if item.is_none() {
            (*self.values.next()?, 0, 0, false)
        } else if item.is_int() {
            let low = *self.items.next()?;
            if !low.is_int() {
                return None;
            }
            let word = ((item.as_int() as u64) << 32) | (low.as_int() as u64 & 0xffff_ffff);
            let value = *self.values.next()?;
            let width = ((word >> WIDTH_SHIFT) & WIDTH_MAX as u64) as usize;
            let fill = ((word >> FILL_SHIFT) & 0x1f_ffff) as u32;
            let at_start = (word >> ALIGN_SHIFT) & 7 == 2;
            if js_template_word(value.is_int(), width, fill, at_start)? != word {
                return None;
            }
            (value, width, fill, at_start)
        } else {
            (item, 0, 0, false)
        })
    }

    /// The UTF-16 length of `item`'s piece, the `units` of [`Self::piece`], without laying
    /// the piece out.
    #[inline]
    fn units(&mut self, item: Value) -> Option<usize> {
        let (value, width, ..) = self.operand(item)?;
        let units = if item.is_int() && value.is_int() {
            int_units(value.as_int())
        } else {
            string::utf16_len(Gc::<Str>::exact(value)?)
        };
        Some(units.max(width))
    }

    fn piece(&mut self, item: Value) -> Option<JsPiece> {
        let (value, width, fill, at_start) = self.operand(item)?;
        let (field, count, units) = if item.is_int() && value.is_int() {
            let number = value.as_int();
            let count = int_units(number);
            (JsField::Int(number), count, count)
        } else {
            let text = Gc::<Str>::exact(value)?;
            (JsField::Text(text), string::len(text), string::utf16_len(text))
        };
        let pad = width.saturating_sub(units);
        let (left, right) = if at_start { (pad, 0) } else { (0, pad) };
        Some(JsPiece { field, count, units: units + pad, left, right, fill })
    }
}

impl Iterator for JsPieces<'_> {
    type Item = Option<JsPiece>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = *self.items.next()?;
        Some(self.piece(item))
    }
}

impl JsPiece {
    fn for_each_point(self, mut point: impl FnMut(u32)) {
        repeat_n(self.fill, self.left).for_each(&mut point);
        match self.field {
            JsField::Text(text) => string::code_points(text).for_each(&mut point),
            JsField::Int(n) => {
                if n < 0 {
                    point(u32::from(b'-'));
                }
                let mut buf = [0; 20];
                for &byte in magnitude_ascii(n.unsigned_abs(), &mut buf) {
                    point(u32::from(byte));
                }
            }
        }
        repeat_n(self.fill, self.right).for_each(point);
    }

    fn write(self, result: Gc<Str>, at: usize) {
        string::fill_point(result, at, self.fill, self.left);
        let start = at + self.left;
        match self.field {
            JsField::Text(text) => string::copy_into(result, start, text),
            JsField::Int(n) => {
                let mut buf = [0; 20];
                let digits = magnitude_ascii(n.unsigned_abs(), &mut buf).len();
                let first = buf.len() - self.count;
                if n < 0 {
                    debug_assert_eq!(digits + 1, self.count);
                    buf[first] = b'-';
                }
                string::write_ascii(result, start, &buf[first..]);
            }
        }
        string::fill_point(result, start + self.count, self.fill, self.right);
    }
}

/// Materialization and exit reconstruction share the same JS template layout.
/// Ordinary fields write directly into the result. Only wide text can need joining:
/// across field boundaries, or within a padded field received through Python interop.
fn build_js_plan(rt: &mut Rt, items: &[Value], values: &[Value]) -> Option<PyResult<Value>> {
    let mut pieces = [const { MaybeUninit::<JsPiece>::uninit() }; PLAN_PIECES];
    let mut count = 0;
    let mut length = 0_usize;
    let mut maximum = 0;
    let mut trailing_high = false;
    let mut joins = false;
    let mut normalizes_pad = false;
    for piece in JsPieces::new(items, values) {
        let piece = piece?;
        let slot = pieces.get_mut(count)?;
        if piece.units == 0 {
            continue;
        }
        if let JsField::Text(text) = piece.field {
            maximum = maximum.max(string::maximum_for(text));
            if piece.count != 0 && string::unit_width(text) > 1 {
                joins |= trailing_high && piece.left == 0
                    && matches!(string::code_point_at(text, 0), 0xdc00..=0xdfff);
                trailing_high = piece.right == 0
                    && matches!(string::code_point_at(text, piece.count - 1), 0xd800..=0xdbff);
                if !normalizes_pad && piece.left + piece.right != 0 {
                    let mut high = false;
                    normalizes_pad = string::code_points(text).any(|point| {
                        let join = high && matches!(point, 0xdc00..=0xdfff);
                        high = matches!(point, 0xd800..=0xdbff);
                        join
                    });
                }
            } else {
                trailing_high = false;
            }
        } else {
            trailing_high = false;
        }
        if piece.left + piece.right != 0 {
            maximum = maximum.max(piece.fill);
        }
        length = length.checked_add(piece.left + piece.count + piece.right)?;
        slot.write(piece);
        count += 1;
    }
    // SAFETY: the first `count` pieces were initialized above.
    let pieces = unsafe { slice::from_raw_parts(pieces.as_ptr().cast::<JsPiece>(), count) };
    if joins || normalizes_pad {
        let mut points: Vec<u32> = Vec::with_capacity(length);
        for &piece in pieces {
            let start = points.len();
            piece.for_each_point(|point| {
                if matches!(point, 0xdc00..=0xdfff)
                    && (joins || (piece.left + piece.right != 0 && points.len() > start))
                    && let Some(last @ 0xd800..=0xdbff) = points.last_mut()
                {
                    *last = 0x10000 + ((*last - 0xd800) << 10) + (point - 0xdc00);
                } else {
                    points.push(point);
                }
            });
        }
        return Some(string::from_code_points(rt, &points));
    }
    if length == 0 {
        return Some(Ok(rt.shared.get_mut().consts.empty_str));
    }
    let result = match string::unfilled_allocation(rt, length, maximum) {
        Ok(result) => result,
        Err(raised) => return Some(Err(raised)),
    };
    let mut at = 0;
    for &piece in pieces {
        piece.write(result, at);
        at += piece.left + piece.count + piece.right;
    }
    Some(Ok(result.value(rt)))
}

/// A compact plan laid out without allocating a Python object. Text pieces still
/// refer to the caller's live plan and field values; numeric pieces live on the stack.
pub struct AsciiPlan {
    spans: [MaybeUninit<Span>; PLAN_PIECES],
    arena: [u8; PLAN_TEXT],
    count: usize,
    length: usize,
}

/// One piece of an [`AsciiPlan`]: `left` fill bytes, `len` bytes of `source` (offset `at` of
/// the plan's arena when `source` is null), then `right` fill bytes.
#[derive(Clone, Copy)]
struct Span {
    source: *const u8,
    at: usize,
    len: usize,
    left: usize,
    right: usize,
    fill: u8,
}

impl Span {
    /// All of an ASCII str.
    #[inline(always)]
    fn text(text: Gc<Str>) -> Option<Self> {
        if !string::is_ascii(text) {
            return None;
        }
        let bytes = string::narrow_units(&text)?;
        Some(Self {
            source: bytes.as_ptr(),
            at: 0,
            len: bytes.len(),
            left: 0,
            right: 0,
            fill: 0,
        })
    }

    /// `len` bytes at `at` of the plan's arena.
    #[inline(always)]
    const fn arena(at: usize, len: usize) -> Self {
        Self {
            source: ptr::null(),
            at,
            len,
            left: 0,
            right: 0,
            fill: 0,
        }
    }

    /// An ASCII str truncated to the precision and padded to the width by an ASCII fill.
    #[inline]
    fn padded(text: Gc<Str>, word: u64) -> Option<Self> {
        let Piece::Padded {
            text,
            count,
            left,
            right,
            fill,
        } = padded(text, &decode(word))
        else {
            return Self::text(text);
        };
        if !string::is_ascii(text) || (fill >= 128 && left + right != 0) {
            return None;
        }
        Some(Self {
            source: string::narrow_units(&text)?.as_ptr(),
            at: 0,
            len: count,
            left,
            right,
            fill: fill as u8,
        })
    }
}

impl AsciiPlan {
    /// Stack workspace for a layout. Build in the caller's slot rather than returning
    /// the piece table and scratch arena by value.
    #[inline]
    pub const fn empty() -> Self {
        Self {
            spans: [const { MaybeUninit::uninit() }; PLAN_PIECES],
            arena: [0; PLAN_TEXT],
            count: 0,
            length: 0,
        }
    }

    /// Makes an ASCII layout from exact strings and compact immediate integer fields.
    /// A non-ASCII piece or one that needs the general formatter declines.
    pub fn layout(&mut self, rt: &Rt, items: &[Value], values: &[Value]) -> Option<&Self> {
        let limited = digits_limited(rt);
        let mut count = 0;
        let mut length = 0_usize;
        let mut used = 0;
        let mut items = items.iter();
        let mut values = values.iter();
        while let Some(&item) = items.next() {
            let slot = self.spans.get_mut(count)?;
            let span = if let Some(text) = Gc::<Str>::exact(item) {
                Span::text(text)?
            } else if item.is_none() {
                Span::text(Gc::<Str>::exact(*values.next()?)?)?
            } else {
                let &low = items.next()?;
                if !item.is_int() || !low.is_int() {
                    return None;
                }
                let word = ((item.as_int() as u64) << 32) | (low.as_int() as u64 & 0xffff_ffff);
                let value = *values.next()?;
                let free = &mut self.arena[used..];
                if word == PLAIN_INT && value.is_int() && !limited {
                    let number = value.as_int();
                    let magnitude = number.unsigned_abs();
                    let len = string::decimal_count(magnitude) + usize::from(number < 0);
                    if len > free.len() {
                        return None;
                    }
                    // SAFETY: `free` holds at least the `len` bytes of the spelling.
                    unsafe { string::write_decimal(free.as_mut_ptr(), len, magnitude, number < 0) };
                    used += len;
                    Span::arena(used - len, len)
                } else {
                    match length_kind(word)? {
                        Kind::Str => Span::padded(Gc::<Str>::exact(value)?, word)?,
                        Kind::Int if value.is_int() && !limited => {
                            let len = render_int(value.as_int(), word, free)?;
                            used += len;
                            Span::arena(used - len, len)
                        }
                        _ => return None,
                    }
                }
            };
            length = length.checked_add(span.left + span.len + span.right)?;
            slot.write(span);
            count += 1;
        }
        self.count = count;
        self.length = length;
        (length <= Value::INT_MAX as usize).then_some(self)
    }

    /// Byte length of the ASCII pieces.
    pub const fn byte_len(&self) -> usize {
        self.length
    }

    /// Writes all pieces into the caller's spare storage.
    ///
    /// # Safety
    /// The output points to at least `byte_len()` writable bytes that do not alias
    /// the plan, and the original plan and field values are still live.
    pub unsafe fn write(&self, mut out: *mut u8) {
        // SAFETY: precisely the first `count` spans were initialized by `layout`.
        let spans =
            unsafe { slice::from_raw_parts(self.spans.as_ptr().cast::<Span>(), self.count) };
        for span in spans {
            // SAFETY: layout validated each source (live ASCII text or written arena bytes)
            // and the exact output length.
            unsafe {
                if span.left != 0 {
                    out.write_bytes(span.fill, span.left);
                    out = out.add(span.left);
                }
                let source = if span.source.is_null() {
                    self.arena.as_ptr().add(span.at)
                } else {
                    span.source
                };
                copy_bytes(source, out, span.len);
                out = out.add(span.len);
                if span.right != 0 {
                    out.write_bytes(span.fill, span.right);
                    out = out.add(span.right);
                }
            }
        }
    }
}

/// Exact operand kind whose compact word has a length-only implementation.
pub const fn length_kind(word: u64) -> Option<Kind> {
    let kind = (word >> KIND_SHIFT) & 15;
    match ((word >> CLASS_SHIFT) & 3, word & CONVERSION_MASK, kind) {
        (CLASS_INT, 0, 1..=5) => Some(Kind::Int),
        (CLASS_STR, 0 | 1, 13) => Some(Kind::Str),
        _ => None,
    }
}

/// What decides the length of the text a [`length_kind`] word makes, read off its bits.
#[derive(Clone, Copy, Debug)]
pub struct LengthShape {
    /// The operand kind the word formats.
    pub kind: Kind,
    /// The minimum width the field pads to.
    pub width: usize,
    /// The most code points a str keeps, `None` for all.
    pub precision: Option<usize>,
    /// An int's digit base: 10, 16, 8 or 2.
    pub radix: u32,
    /// Whether a nonnegative int still shows a sign (`+` or space).
    pub sign: bool,
    /// The length of an int's base prefix (`#` with a non-decimal type).
    pub prefix: usize,
    /// Whether an int's digits are grouped by a separator.
    pub grouped: bool,
}

/// The [`LengthShape`] of a compact word with a length-only implementation.
#[inline(always)]
pub const fn length_shape(word: u64) -> Option<LengthShape> {
    let Some(kind) = length_kind(word) else {
        return None;
    };
    // An index into `KINDS`: 1 `d`, 2 `x`, 3 `X`, 4 `o`, 5 `b`.
    let index = (word >> KIND_SHIFT) & 15;
    let radix = match index {
        1 => 10,
        4 => 8,
        5 => 2,
        _ => 16,
    };
    Some(LengthShape {
        kind,
        width: ((word >> WIDTH_SHIFT) & WIDTH_MAX as u64) as usize,
        precision: match (word >> PRECISION_SHIFT) as usize {
            0 => None,
            precision => Some(precision - 1),
        },
        radix,
        // `+` (1) or space (3) of `SIGNS`.
        sign: (word >> SIGN_SHIFT) & 1 != 0,
        prefix: if word & ALTERNATE != 0 && radix != 10 {
            2
        } else {
            0
        },
        grouped: (word >> GROUP_SHIFT) & 3 != 0,
    })
}

/// Length of a compact plan without producing field text: code points for Python, UTF-16
/// units for a JS template. `None` asks the caller to replay ordinary formatting.
pub fn plan_length(rt: &Rt, items: &[Value], values: &[Value]) -> Option<usize> {
    if let Some((&Value::UNDEFINED, items)) = items.split_first() {
        let mut length = 0_usize;
        let mut pieces = JsPieces::new(items, values);
        while let Some(&item) = pieces.items.next() {
            length = length.checked_add(pieces.units(item)?)?;
        }
        return (length <= Value::INT_MAX as usize).then_some(length);
    }
    let limited = digits_limited(rt);
    let mut items = items.iter();
    let mut values = values.iter();
    let mut length = 0_usize;
    while let Some(&item) = items.next() {
        let n = if let Some(text) = Gc::<Str>::exact(item) {
            string::len(text)
        } else if item.is_none() {
            string::len(Gc::<Str>::exact(*values.next()?)?)
        } else {
            let &low = items.next()?;
            if !item.is_int() || !low.is_int() {
                cold_path();
                return None;
            }
            let word = ((item.as_int() as u64) << 32) | (low.as_int() as u64 & 0xffff_ffff);
            field_length(word, *values.next()?, limited)?
        };
        length = length.checked_add(n)?;
    }
    // The consumer and exit recipe require an immediate length. At that bound even a
    // four-byte-wide payload and its terminator fit in the runtime's signed size range.
    (length <= Value::INT_MAX as usize).then_some(length)
}

/// The length of the text `word` (one [`length_kind`] accepts) makes of `value`, read off
/// the word's bits without decoding a [`Spec`]; `None` when `value` is not of its kind or
/// the digit limit applies (`limited`).
#[inline(always)]
fn field_length(word: u64, value: Value, limited: bool) -> Option<usize> {
    let shape = length_shape(word)?;
    let length = match shape.kind {
        Kind::Str => {
            let n = string::len(Gc::<Str>::exact(value)?);
            shape.precision.map_or(n, |precision| n.min(precision))
        }
        Kind::Int if value.is_int() && !limited => {
            let number = value.as_int();
            let magnitude = number.unsigned_abs();
            let digits = if shape.radix == 10 {
                string::decimal_count(magnitude)
            } else {
                let bits = magnitude.bit_width().max(1) as usize;
                match shape.radix {
                    2 => bits,
                    8 => bits.div_ceil(3),
                    _ => bits.div_ceil(4),
                }
            };
            let head = usize::from(number < 0 || shape.sign) + shape.prefix;
            if shape.grouped {
                let spec = decode(word);
                Layout::from_lengths(head, digits, 0, group_of(&spec), &spec).body
            } else {
                head + digits
            }
        }
        _ => return None,
    };
    Some(shape.width.max(length))
}

/// The piece of `value` formatted by `word`: ASCII number text laid out at `used` of `arena`
/// when it fits, a padded str, or the general formatter's string; `None` when `value` is not
/// of the word's kind.
#[inline]
fn plan_field(
    rt: &mut Rt,
    value: Value,
    word: u64,
    arena: &mut [u8],
    used: usize,
    float_text: &mut String,
) -> PyResult<Option<Piece>> {
    let free = &mut arena[used..];
    if word == PLAIN_INT && value.is_int() && !digits_limited(rt) && free.len() >= 20 {
        let number = value.as_int();
        let mut buffer = [0_u8; 20];
        let digits = magnitude_ascii(number.unsigned_abs(), &mut buffer);
        let sign = usize::from(number < 0);
        free[0] = b'-';
        put_bytes(&mut free[sign..sign + digits.len()], digits);
        let len = sign + digits.len();
        return Ok(Some(Piece::Ascii { at: used, len }));
    }
    let class = (word >> CLASS_SHIFT) & 3;
    let spec = decode(word);
    let plain = word & CONVERSION_MASK == 0;
    if plain && class == CLASS_STR {
        return Ok(Gc::<Str>::exact(value).map(|text| padded(text, &spec)));
    }
    if plain && class == CLASS_INT && value.is_int() {
        if !is_float_kind(spec.kind) && !digits_limited(rt) {
            let mut decimal = [0_u8; 20];
            let mut radix = [0_u8; 64];
            let number = small_number(value.as_int(), &spec, &mut decimal, &mut radix);
            let layout = Layout::of(&number, group_of(&spec), &spec);
            if let Some(len) = layout.render(&number, spec.fill, free) {
                return Ok(Some(Piece::Ascii { at: used, len }));
            }
        } else if is_float_kind(spec.kind) {
            float_text.clear();
            let negative = float_digits_into(rt, value.as_int() as f64, &spec, float_text)?;
            let number = float_number(float_text, negative, &spec);
            if let Some(len) = Layout::of(&number, 3, &spec).render(&number, spec.fill, free) {
                return Ok(Some(Piece::Ascii { at: used, len }));
            }
        }
    }
    if plain && class == CLASS_FLOAT && value.is_float() {
        float_text.clear();
        let negative = float_digits_into(rt, value.as_f64(), &spec, float_text)?;
        let number = float_number(float_text, negative, &spec);
        if let Some(len) = Layout::of(&number, 3, &spec).render(&number, spec.fill, free) {
            return Ok(Some(Piece::Ascii { at: used, len }));
        }
    }
    let fits = match class {
        CLASS_INT => value.is_int() || value.is_bigint(),
        CLASS_FLOAT => value.is_float(),
        _ => {
            Gc::<Str>::exact(value).is_some()
                || (!plain && matches!(value.kind(), Kind::Int | Kind::BigInt | Kind::Float))
        }
    };
    if !fits {
        return Ok(None);
    }
    let text = format_compact(rt, value, word)?;
    Ok(Gc::<Str>::exact(text).map(Piece::Text))
}

/// The piece of an exact str truncated to the precision and padded to the width.
#[inline]
fn padded(text: Gc<Str>, spec: &Spec) -> Piece {
    let length = string::len(text);
    let count = spec
        .precision
        .map_or(length, |precision| precision.min(length));
    let pad = spec.width.saturating_sub(count);
    if pad == 0 && count == length {
        return Piece::Text(text);
    }
    let (left, right) = match spec.align.unwrap_or(60) {
        62 => (pad, 0),
        94 => (pad / 2, pad - pad / 2),
        _ => (0, pad),
    };
    Piece::Padded {
        text,
        count,
        left,
        right,
        fill: spec.fill,
    }
}

/// The new str of `pieces` (ASCII ones in `arena`), or `''` when they are all empty.
fn join_pieces(rt: &mut Rt, pieces: &[Piece], arena: &[u8]) -> PyResult<Value> {
    let mut length = 0_usize;
    let mut maximum = 0;
    for piece in pieces {
        let (count, bound) = match *piece {
            Piece::Text(text) => (string::len(text), string::maximum_for(text)),
            Piece::Ascii { len, .. } => (len, 0),
            Piece::Padded {
                text,
                count,
                left,
                right,
                fill,
            } => {
                let kept = if count == string::len(text) {
                    string::maximum_for(text)
                } else {
                    string::code_points(text).take(count).max().unwrap_or(0)
                };
                let bound = if left + right == 0 {
                    kept
                } else {
                    kept.max(fill)
                };
                (count + left + right, bound)
            }
        };
        length = length
            .checked_add(count)
            .filter(|n| isize::try_from(*n).is_ok())
            .ok_or_else(|| {
                rt.raise(
                    Exc::OverflowError,
                    "join() result is too long for a Python string",
                )
            })?;
        maximum = maximum.max(bound);
    }
    if length == 0 {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    let result = string::unfilled_allocation(rt, length, maximum)?;
    let mut at = 0;
    for piece in pieces {
        match *piece {
            Piece::Text(text) => {
                string::copy_into(result, at, text);
                at += string::len(text);
            }
            Piece::Ascii { at: from, len } => {
                string::write_ascii(result, at, &arena[from..from + len]);
                at += len;
            }
            Piece::Padded {
                text,
                count,
                left,
                right,
                fill,
            } => {
                string::fill_point(result, at, fill, left);
                string::copy_prefix_into(result, at + left, text, count);
                string::fill_point(result, at + left + count, fill, right);
                at += left + count + right;
            }
        }
    }
    Ok(result.value(rt))
}

/// A number's ASCII text before zero padding, grouping and alignment.
struct Number<'a> {
    /// `-`, `+`, a space or nothing.
    sign: Option<u8>,
    /// The base prefix (`0x` and the like) or nothing.
    prefix: &'a [u8],
    /// The integer digits.
    integer: &'a [u8],
    /// What follows them: fraction, exponent and `%`; all of `nan` or `inf`.
    tail: &'a [u8],
}

/// Where the parts of a number go once laid out by a spec.
#[derive(Clone, Copy)]
struct Layout {
    /// The separator inserted every `group` integer digits, if any.
    separator: Option<u8>,
    /// Integer digits per separator.
    group: usize,
    /// Zeros put before the integer digits (zero padding).
    zeros: usize,
    /// Integer digits including those zeros.
    digits: usize,
    /// Everything but the fill.
    body: usize,
    /// Fill before the sign.
    left: usize,
    /// Fill between the prefix and the digits (`=`).
    middle: usize,
    /// Fill after the text.
    right: usize,
}

impl Layout {
    /// The layout of `number` by `spec`, separators every `group` integer digits.
    #[inline(always)]
    fn of(number: &Number<'_>, group: usize, spec: &Spec) -> Self {
        Self::from_lengths(
            usize::from(number.sign.is_some()) + number.prefix.len(),
            number.integer.len(),
            number.tail.len(),
            group,
            spec,
        )
    }

    #[inline(always)]
    fn from_lengths(head: usize, integer: usize, tail: usize, group: usize, spec: &Spec) -> Self {
        let separator = spec.grouping.map(|c| c as u8);
        let separators = |digits: usize| {
            if separator.is_some() {
                digits.saturating_sub(1) / group
            } else {
                0
            }
        };
        let align = spec.align.unwrap_or(62);
        // Zero padding pads the digits themselves: the fewest zeros that reach the width (a
        // separator may overshoot it by one).
        let zeros = if spec.fill == 48 && align == 61 && integer != 0 {
            let mut low = integer;
            let mut high = low.max(spec.width);
            while low < high {
                let mid = low + (high - low) / 2;
                if head + mid + separators(mid) + tail < spec.width {
                    low = mid + 1;
                } else {
                    high = mid;
                }
            }
            low - integer
        } else {
            0
        };
        let digits = integer + zeros;
        let body = head + digits + separators(digits) + tail;
        let pad = spec.width.saturating_sub(body);
        let (left, middle) = match align {
            60 => (0, 0),
            94 => (pad / 2, 0),
            61 => (0, pad),
            _ => (pad, 0),
        };
        Self {
            separator,
            group,
            zeros,
            digits,
            body,
            left,
            middle,
            right: pad - left - middle,
        }
    }

    /// The length of the integer digits with their separators.
    const fn grouped_len(&self) -> usize {
        match self.separator {
            Some(_) => self.digits + self.digits.saturating_sub(1) / self.group,
            None => self.digits,
        }
    }

    /// Writes the zeros and integer digits of `number` with separators into `out` (exactly
    /// [`Self::grouped_len`] bytes).
    #[inline(always)]
    fn write_grouped(&self, number: &Number<'_>, out: &mut [u8]) {
        let Some(separator) = self.separator else {
            let (zeros, digits) = out.split_at_mut(self.zeros);
            fill_bytes(zeros, b'0');
            put_bytes(digits, number.integer);
            return;
        };
        let mut at = 0;
        let all = repeat_n(b'0', self.zeros).chain(number.integer.iter().copied());
        for (index, digit) in all.enumerate() {
            if index != 0 && (self.digits - index).is_multiple_of(self.group) {
                out[at] = separator;
                at += 1;
            }
            out[at] = digit;
            at += 1;
        }
    }

    /// Writes the whole text of `number`, fill included, into `out` when it is ASCII and
    /// fits; its length.
    #[inline(always)]
    fn render(&self, number: &Number<'_>, fill: u32, out: &mut [u8]) -> Option<usize> {
        let total = self.body + self.left + self.middle + self.right;
        if (fill >= 128 && total != self.body) || unlikely(total > out.len()) {
            return None;
        }
        let fill = fill as u8;
        // SAFETY: the parts written below add up to `total` bytes, all within `out`.
        unsafe {
            let mut at = fill_run(out.as_mut_ptr(), fill, self.left);
            if let Some(sign) = number.sign {
                at.write(sign);
                at = at.add(1);
            }
            at = put_run(at, number.prefix);
            at = fill_run(at, fill, self.middle);
            if self.separator.is_none() {
                at = fill_run(at, b'0', self.zeros);
                at = put_run(at, number.integer);
            } else {
                let grouped = self.grouped_len();
                self.write_grouped(number, slice::from_raw_parts_mut(at, grouped));
                at = at.add(grouped);
            }
            at = put_run(at, number.tail);
            fill_run(at, fill, self.right);
        }
        Some(total)
    }
}

/// Copies `source` into `target` of the same length with fixed-size moves (no `memcpy` call
/// for short texts).
#[inline(always)]
fn put_bytes(target: &mut [u8], source: &[u8]) {
    assert_eq!(target.len(), source.len(), "byte copy of equal lengths");
    // SAFETY: two distinct live buffers of `source.len()` bytes each.
    unsafe { copy_bytes(source.as_ptr(), target.as_mut_ptr(), source.len()) };
}

/// Copies `source` to `at`, returning the end; short texts with fixed-size moves.
///
/// # Safety
/// `at` is writable for `source.len()` bytes that do not overlap `source`.
#[inline(always)]
unsafe fn put_run(at: *mut u8, source: &[u8]) -> *mut u8 {
    // SAFETY: the caller's contract.
    unsafe {
        copy_bytes(source.as_ptr(), at, source.len());
        at.add(source.len())
    }
}

/// Writes `count` copies of `unit` at `at`, returning the end; nothing for the usual empty
/// run, and short runs with fixed-size moves (no `memset` call).
///
/// # Safety
/// `at` is writable for `count` bytes.
#[inline(always)]
unsafe fn fill_run(at: *mut u8, unit: u8, count: usize) -> *mut u8 {
    // SAFETY: the caller's contract.
    unsafe {
        match count {
            0 => {}
            1..=16 => copy_bytes([unit; 16].as_ptr(), at, count),
            _ => at.write_bytes(unit, count),
        }
        at.add(count)
    }
}

/// Fills `target` with `unit`; short runs with fixed-size moves (no `memset` call).
#[inline(always)]
fn fill_bytes(target: &mut [u8], unit: u8) {
    let pattern = [unit; 16];
    match pattern.get(..target.len()) {
        Some(run) => put_bytes(target, run),
        None => target.fill(unit),
    }
}

/// Lays `number` out by `spec` (separators every `group` integer digits) into one new str:
/// straight into its payload when the text is ASCII.
fn numeric_text(rt: &mut Rt, number: &Number<'_>, group: usize, spec: &Spec) -> PyResult<Value> {
    let layout = Layout::of(number, group, spec);
    let total = layout.body + layout.left + layout.middle + layout.right;
    if total == 1 {
        let only = number.integer.first().or_else(|| number.tail.first());
        if let Some(shared) = only.and_then(|&unit| shared_char(rt, u32::from(unit))) {
            return Ok(shared);
        }
    }
    if spec.fill < 128 || total == layout.body {
        return string::fresh_ascii(rt, total, |out| {
            let written = layout.render(number, spec.fill, out);
            debug_assert_eq!(written, Some(total));
        });
    }
    wide_numeric_text(rt, number, layout, spec)
}

/// [`numeric_text`] padded by a non-ASCII fill.
fn wide_numeric_text(
    rt: &mut Rt,
    number: &Number<'_>,
    layout: Layout,
    spec: &Spec,
) -> PyResult<Value> {
    let Layout {
        separator,
        zeros,
        body,
        left,
        middle,
        right,
        ..
    } = layout;
    let pad = left + middle + right;
    // Digits with separators are interleaved on the native stack first.
    let grouped_len = layout.grouped_len();
    let mut inline = [0_u8; INLINE_TEXT];
    let mut spilled = Vec::new();
    let grouped: &[u8] = if separator.is_none() {
        &[]
    } else {
        let text: &mut [u8] = if grouped_len <= INLINE_TEXT {
            &mut inline[..grouped_len]
        } else {
            spilled
                .try_reserve_exact(grouped_len)
                .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
            spilled.resize(grouped_len, 0);
            &mut spilled
        };
        layout.write_grouped(number, text);
        text
    };
    let mut head = [0_u8; 3];
    let mut head_len = 0;
    for &unit in number.sign.as_slice().iter().chain(number.prefix) {
        head[head_len] = unit;
        head_len += 1;
    }
    let result = string::unfilled_allocation(rt, body + pad, spec.fill)?;
    string::fill_point(result, 0, spec.fill, left);
    let mut at = left;
    string::write_ascii(result, at, &head[..head_len]);
    at += head_len;
    string::fill_point(result, at, spec.fill, middle);
    at += middle;
    if separator.is_some() {
        string::write_ascii(result, at, grouped);
        at += grouped.len();
    } else {
        string::fill_point(result, at, 48, zeros);
        at += zeros;
        string::write_ascii(result, at, number.integer);
        at += number.integer.len();
    }
    string::write_ascii(result, at, number.tail);
    at += number.tail.len();
    string::fill_point(result, at, spec.fill, right);
    Ok(result.value(rt))
}

/// Formats an exact str: truncated to the precision, padded to the width; itself when
/// neither changes it.
fn text_field(rt: &mut Rt, value: Gc<Str>, spec: &Spec) -> PyResult<Value> {
    let length = string::len(value);
    let count = spec
        .precision
        .map_or(length, |precision| precision.min(length));
    let pad = spec.width.saturating_sub(count);
    if pad == 0 && count == length {
        return Ok(if length == 0 {
            rt.shared.get_mut().consts.empty_str
        } else {
            value.value(rt)
        });
    }
    let total = count + pad;
    if total == 0 {
        return Ok(rt.shared.get_mut().consts.empty_str);
    }
    if total == 1 {
        let cp = if count == 1 {
            string::code_point_at(value, 0)
        } else {
            spec.fill
        };
        if let Some(shared) = shared_char(rt, cp) {
            return Ok(shared);
        }
    }
    let (left, right) = match spec.align.unwrap_or(60) {
        62 => (pad, 0),
        94 => (pad / 2, pad - pad / 2),
        _ => (0, pad),
    };
    let kept = if count == length {
        string::maximum_for(value)
    } else {
        string::code_points(value).take(count).max().unwrap_or(0)
    };
    let maximum = if pad == 0 { kept } else { kept.max(spec.fill) };
    let result = string::unfilled_allocation(rt, total, maximum)?;
    string::fill_point(result, 0, spec.fill, left);
    string::copy_prefix_into(result, left, value, count);
    string::fill_point(result, left + count, spec.fill, right);
    Ok(result.value(rt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digit_pairs_cover_every_magnitude_length() {
        let mut buffer = [0_u8; 20];
        for value in [
            0_u64,
            7,
            10,
            99,
            100,
            101,
            999,
            1000,
            12345,
            1 << 46,
            u64::MAX,
        ] {
            assert_eq!(
                magnitude_ascii(value, &mut buffer),
                value.to_string().as_bytes(),
                "{value}"
            );
        }
    }

    #[test]
    fn radix_digits_match_rust() {
        let mut buffer = [0_u8; 64];
        for value in [0_u64, 1, 2, 255, 4096, 0xdead_beef, u64::MAX] {
            let binary = format!("{value:b}");
            assert_eq!(radix_ascii(value, 1, false, &mut buffer), binary.as_bytes());
            let octal = format!("{value:o}");
            assert_eq!(radix_ascii(value, 3, false, &mut buffer), octal.as_bytes());
            let hex = format!("{value:X}");
            assert_eq!(radix_ascii(value, 4, true, &mut buffer), hex.as_bytes());
        }
    }

    #[test]
    fn words_round_trip_their_spec() {
        let units: &[u8] = b"*^+#012,.3f";
        let spec = Spec::scan(units, 0).expect("valid spec");
        let word = encode(&spec, CLASS_FLOAT, 0).expect("compact spec");
        let back = decode(word);
        assert_eq!(
            (back.fill, back.align, back.sign, back.alternate, back.width),
            (42, Some(94), Some(43), true, 12)
        );
        assert_eq!(
            (back.grouping, back.precision, back.kind),
            (Some(44), Some(3), 102)
        );
        let plain = Spec::scan::<u8>(&[], 100).expect("empty spec");
        assert_eq!(encode(&plain, CLASS_INT, 0), Some(PLAIN_INT));
    }

    #[test]
    fn rejected_specs_have_no_word() {
        for (units, class) in [
            (&b".2"[..], CLASS_INT),
            (&b"z"[..], CLASS_INT),
            (&b"c"[..], CLASS_INT),
            (&b"n"[..], CLASS_FLOAT),
            (&b"+"[..], CLASS_STR),
            (&b"=5"[..], CLASS_STR),
            (&b"d"[..], CLASS_FLOAT),
            (&b"20000"[..], CLASS_INT),
        ] {
            let default = match class {
                CLASS_INT => 100,
                CLASS_FLOAT => 0,
                _ => 115,
            };
            let spec = Spec::scan(units, default).expect("scans");
            assert_eq!(encode(&spec, class, 0), None, "{units:?}");
        }
    }
}
