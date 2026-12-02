//! Display columns (`Bun.stringWidth` / Node inspect) and escape removal (`Bun.stripANSI`).
//! Implements Bun 1.4.4's ANSIHelpers.h and stringWidth.cpp over the string's own code points.
//! In particular, SGR changes may occur *inside* a grapheme; skipping them must not flush it.

use core::mem::MaybeUninit;
use core::ops::Range;
use core::simd::Simd;
use core::simd::cmp::{SimdPartialEq, SimdPartialOrd};

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{ErrArg, Exc, Gc, Intrinsic, MethodDef, NativeFn, PyResult, Rt};
use unicode::{Category, GraphemeClusterBreak as Break, IndicConjunctBreak as Indic};

use super::{arg, flag, int, natives, type_error};
use crate::js_runtime::{self as js, int_value};

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "displayWidth" => display_width(input, count_ansi, ambiguous_wide, per_code_point);
    "scalarWidth" => wrap_scalar_width(codepoint, ambiguous_wide): objects::SigEffects::THROWS;
    "joinsSpace" => joins_space(codepoint): objects::SigEffects::THROWS;
};

pub(super) static BUN_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("stripANSI", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: strip_ansi })
        .as_intrinsic(Intrinsic::BunStripAnsi).with_js_length(1),
    MethodDef::method("stringWidth", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: string_width })
        .as_intrinsic(Intrinsic::BunStringWidth).with_js_length(2),
];

#[derive(Clone, Copy, PartialEq)]
enum Escape { Ground, Esc, Intermediate, Csi, Osc, ControlString }

impl Escape {
    #[inline(always)]
    const fn introduced(cp: u32) -> Option<Self> {
        Some(match cp {
            0x1b => Self::Esc,
            0x9b => Self::Csi,
            0x9d => Self::Osc,
            0x90 | 0x98 | 0x9e | 0x9f => Self::ControlString,
            _ => return None,
        })
    }

    /// The byte consumes an ESC, or is tested as a fresh introducer when malformed.
    #[inline(always)]
    const fn after_esc(cp: u32) -> Option<Self> {
        Some(match cp {
            0x5b => Self::Csi,
            0x5d => Self::Osc,
            0x50 | 0x58 | 0x5e | 0x5f => Self::ControlString,
            0x20..=0x2f => Self::Intermediate,
            0x30..=0x7e | 0x18 | 0x1a | 0x9c => Self::Ground,
            _ => return None,
        })
    }

    #[inline(always)]
    const fn csi_final(cp: u32) -> bool { matches!(cp, 0x40..=0x7e) }

    #[inline(always)]
    const fn cancelled(cp: u32) -> bool { matches!(cp, 0x18 | 0x1a | 0x9c) }

    /// One ECMA-48 step. Return the visible part, if any. Bun operates on UTF-16: an nF
    /// intermediate consumes just one code unit even when it is the high half of an astral.
    fn visible(&mut self, cp: u32) -> Option<u32> {
        use Escape::{Csi, Esc, Ground, Intermediate, Osc};
        *self = match (*self, cp) {
            (_, 0x1b) => Esc, // Fresh ESC also aborts an outstanding sequence.
            (Ground | Esc, _) => {
                let next = if *self == Esc { Self::after_esc(cp) } else { None };
                let Some(next) = next.or_else(|| Self::introduced(cp)) else {
                    *self = Ground;
                    return Some(cp);
                };
                next
            }
            (Intermediate, 0x10000..) => {
                *self = Ground;
                return Some(0xdc00 + ((cp - 0x10000) & 0x3ff));
            }
            (Intermediate, _) | (Osc, 7) => Ground,
            (Csi, cp) if Self::csi_final(cp) => Ground,
            (_, cp) if Self::cancelled(cp) => Ground,
            (state, _) => state,
        };
        None
    }
}

fn strip_ansi(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = arg(args, 0);
    if let Some(text) = Gc::<Str>::exact(input) { return strip_ansi_text(rt, text); }
    let input = js::js_to_string(rt, input)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, input);
        strip_ansi_text(rt, Gc::<Str>::exact(input).expect("ToString"))
    })
}


#[inline(always)]
const fn introduces_escape(cp: u32) -> bool {
    Escape::introduced(cp).is_some()
}

const fn printable_ascii(cp: u32) -> bool {
    cp.wrapping_sub(0x20) < 0x5f
}

// Reduce four vectors at once. The last, short slice never reads beyond the string.
macro_rules! any_unit {
    ($units:expr, $unit:ty, $lanes:expr, |$v:ident| $bad:expr, $scalar:path) => {{
        let (vectors, tail) = $units.as_chunks::<$lanes>();
        let test = |$v: Simd<$unit, $lanes>| $bad;
        let (blocks, remainder) = vectors.as_chunks::<4>();
        blocks.iter().any(|&[a, b, c, d]| {
            (test(Simd::from_array(a)) | test(Simd::from_array(b))
                | test(Simd::from_array(c)) | test(Simd::from_array(d))).any()
        }) || remainder.iter().any(|&units| test(Simd::from_array(units)).any())
            || tail.iter().any(|&cp| $scalar(cp.into()))
    }};
}

macro_rules! escape_mask {
    ($v:ident) => {
        $v.simd_eq(Simd::splat(0x1b))
            | ($v & Simd::splat(!0x08)).simd_eq(Simd::splat(0x90))
            | $v.simd_eq(Simd::splat(0x9b))
            | ($v - Simd::splat(0x9d)).simd_lt(Simd::splat(3))
    };
}

macro_rules! has_escape {
    ($units:expr, $unit:ty, $lanes:expr) => {
        any_unit!($units, $unit, $lanes, |v| escape_mask!(v), introduces_escape)
    };
}

macro_rules! next_escape {
    ($units:expr, $lanes:expr) => {{
        if $units.first().is_some_and(|&cp| introduces_escape(cp.into())) { return Some(0); }
        let (blocks, tail) = $units.as_chunks::<$lanes>();
        for (i, &units) in blocks.iter().enumerate() {
            let v = Simd::from_array(units);
            if let Some(lane) = escape_mask!(v).first_set() { return Some(i * $lanes + lane); }
        }
        tail.iter().position(|&cp| introduces_escape(cp.into())).map(|i| i + blocks.len() * $lanes)
    }};
}

#[inline]
fn next_ascii_escape(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [0x1b, ..] => Some(0),
        [_, 0x1b, ..] => Some(1),
        [..] => memchr::memchr(0x1b, bytes),
    }
}

/// Strip escape sequences from a rooted exact string, returning it unchanged when it has none.
#[inline]
pub fn strip_ansi_text(rt: &mut Rt, s: Gc<Str>) -> PyResult<Value> {
    if let Some(bytes) = string::narrow_units(&s) {
        if string::is_ascii(s) {
            return strip_units::<_, true>(rt, s, bytes, next_ascii_escape, |rt, bytes| {
                // SAFETY: this branch accepts only ASCII source and creates no new code points.
                unsafe { string::from_ascii_unchecked(rt, bytes) }
            });
        }
        strip_units::<_, false>(rt, s, bytes, |bytes| next_escape!(bytes, 16), string::from_latin1)
    } else if let Some(units) = string::ucs2_units(&s) {
        strip_units::<_, false>(rt, s, units, |units| next_escape!(units, 8), string::from_bmp_code_points)
    } else {
        let units = string::ucs4_units(&s).expect("wide string");
        strip_units::<_, false>(rt, s, units, |units| next_escape!(units, 4), string::from_code_points)
    }
}

type Span = (Range<usize>, Option<u32>);

struct StripSpans<'a, U, F, const ASCII: bool> {
    units: &'a [U],
    find: F,
    at: usize,
}

impl<U: Copy + Into<u32>, F: Fn(&[U]) -> Option<usize>, const ASCII: bool> Iterator for StripSpans<'_, U, F, ASCII> {
    type Item = Span;

    #[inline(always)]
    fn next(&mut self) -> Option<Span> {
        let start = self.at;
        let remaining = &self.units[start..];
        if remaining.is_empty() { return None; }
        let Some(end) = (self.find)(remaining).map(|pos| start + pos) else {
            self.at = self.units.len();
            return Some((start..self.at, None));
        };
        let (resume, lone) = skip_escape::<U, ASCII>(self.units, end);
        self.at = resume;
        Some((start..end, lone))
    }
}

/// Resume the next clean span, retaining a low surrogate if an escape consumed only its high half.
#[inline(always)]
fn skip_escape<U: Copy + Into<u32>, const ASCII: bool>(units: &[U], start: usize) -> (usize, Option<u32>) {
    use Escape::{ControlString, Csi, Esc, Ground, Intermediate, Osc};
    let mut state = if ASCII { Esc } else { Escape::introduced(units[start].into()).expect("introducer") };
    let mut at = start + 1;
    while let Some((&point, tail)) = units[at..].split_first() {
        let cp = point.into();
        if cp == 0x1b {
            state = Esc;
            at += 1;
            continue;
        }
        let end = match state {
            Esc => {
                let Some(next) = Escape::after_esc(cp).or_else(|| Escape::introduced(cp)) else { return (at, None) };
                state = next;
                at += 1;
                if state == Ground { return (at, None); }
                continue;
            }
            Intermediate => return (at + 1, (cp >= 0x10000).then_some(0xdc00 + (cp & 0x3ff))),
            Csi => {
                if Escape::csi_final(cp) || Escape::cancelled(cp) { return (at + 1, None); }
                tail.iter().position(|&u| {
                    let cp = u.into();
                    Escape::csi_final(cp) || Escape::cancelled(cp) || cp == 0x1b
                })
            }
            Osc | ControlString => {
                let osc = state == Osc;
                if (osc && cp == 7) || Escape::cancelled(cp) { return (at + 1, None); }
                tail.iter().position(|&u| {
                    let cp = u.into();
                    (osc && cp == 7) || Escape::cancelled(cp) || cp == 0x1b
                })
            }
            Ground => unreachable!(),
        };
        let Some(end) = end else { break };
        at += end + 2;
        if units[at - 1].into() != 0x1b { return (at, None); }
        state = Esc;
    }
    (units.len(), None)
}

/// Size in one scan. A few spans fit on the stack; dense streams stage the surviving
/// units, avoiding either a large plan or reparsing the sequences during the copy.
#[inline]
fn strip_units<U: Copy + Into<u32> + TryFrom<u32>, const ASCII: bool>(
    rt: &mut Rt, source: Gc<Str>, units: &[U], find: impl Fn(&[U]) -> Option<usize>,
    finish: impl FnOnce(&mut Rt, &[U]) -> PyResult<Value>,
) -> PyResult<Value> {
    let mut scan = StripSpans::<_, _, ASCII> { units, find, at: 0 };
    let Some(mut piece) = scan.next() else { return Ok(source.value(rt)) };
    if piece.0.end == units.len() { return Ok(source.value(rt)); }
    let mut plan = [const { MaybeUninit::<Span>::uninit() }; 8];
    let (mut length, mut count) = (0, 0);
    let mut maximum = if ASCII { 127 } else { 0 };
    let mut astrals = 0;
    let mut single_astral = None;
    let (widest, capacity) = match size_of::<U>() { 1 => (128, 255), 2 => (256, 65535), _ => (65536, 0x10_ffff) };
    loop {
        if !piece.0.is_empty() || piece.1.is_some() {
            let Some(slot) = plan.get_mut(count) else {
                // SAFETY: every plan entry is now initialized.
                let saved = unsafe { core::slice::from_raw_parts(plan.as_ptr().cast::<Span>(), count) };
                let pieces = saved.iter().cloned().chain(core::iter::once(piece)).chain(scan);
                return strip_dense(rt, units, pieces, finish);
            };
            if size_of::<U>() == 4 && astrals < 2 {
                for (i, &unit) in units[piece.0.clone()].iter().enumerate() {
                    let cp = unit.into();
                    maximum = maximum.max(cp);
                    if cp <= 0xffff { continue; }
                    astrals += 1;
                    if astrals == 2 {
                        single_astral = None;
                        maximum = capacity;
                        break;
                    }
                    single_astral = Some(length + i);
                }
                maximum = maximum.max(piece.1.unwrap_or(0));
            } else if !ASCII && maximum < widest {
                let max = units[piece.0.clone()].iter().copied().map(Into::into).max().unwrap_or(0);
                maximum = maximum.max(max);
                if maximum >= widest { maximum = capacity; }
            }
            length += piece.0.len() + usize::from(piece.1.is_some());
            slot.write(piece);
            count += 1;
        }
        let Some(next) = scan.next() else { break };
        piece = next;
    }
    // SAFETY: the initialized prefix describes exactly the sized output, and `source` is rooted.
    unsafe {
        let saved = core::slice::from_raw_parts(plan.as_ptr().cast::<Span>(), count);
        string::from_sized_spans(rt, source, length, maximum, single_astral, saved)
    }
}

#[cold]
fn strip_dense<U: Copy + TryFrom<u32>>(
    rt: &mut Rt, units: &[U], pieces: impl Iterator<Item = Span>,
    finish: impl FnOnce(&mut Rt, &[U]) -> PyResult<Value>,
) -> PyResult<Value> {
    let mut out = Vec::new();
    for (range, extra) in pieces {
        let span = &units[range];
        out.try_reserve(span.len() + usize::from(extra.is_some())).map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        if let [point] = span { out.push(*point); }
        else { out.extend_from_slice(span); }
        if let Some(cp) = extra {
            out.push(U::try_from(cp).ok().expect("surrogate fits wide input units"));
        }
    }
    finish(rt, &out)
}

/// Whether the string contains an ESC or C1 sequence introducer.
#[inline]
pub fn has_ansi(s: Gc<Str>) -> bool {
    if let Some(bytes) = string::narrow_units(&s) {
        if string::is_ascii(s) { memchr::memchr(0x1b, bytes).is_some() }
        else { has_escape!(bytes, u8, 16) }
    } else if let Some(units) = string::ucs2_units(&s) {
        has_escape!(units, u16, 8)
    } else {
        has_escape!(string::ucs4_units(&s).expect("wide string"), u32, 4)
    }
}

const fn not_printable_ascii(cp: u32) -> bool {
    !printable_ascii(cp)
}

macro_rules! is_printable_ascii {
    ($units:expr, $unit:ty, $lanes:expr) => {
        !any_unit!($units, $unit, $lanes, |v| (v - Simd::splat(0x20)).simd_ge(Simd::splat(0x5f)),
            not_printable_ascii)
    };
}

// ICU's stable UProperty/UCharDirection enums from unicode/uchar.h.
const EMOJI: i32 = 57;
const EMOJI_PRESENTATION: i32 = 58;
const EMOJI_MODIFIER_BASE: i32 = 60;
const EAST_ASIAN_WIDTH: i32 = 0x1004;

fn property(cp: u32, which: i32) -> bool {
    // SAFETY: ICU's stateless property query takes integer values, not pointers.
    unsafe { icu::u_hasBinaryProperty(cp as i32, which) != 0 }
}

fn east_asian_width(cp: u32, wide: bool) -> usize {
    // ICU's U_EA_AMBIGUOUS = 1, U_EA_FULLWIDTH = 3, U_EA_WIDE = 5.
    // SAFETY: ICU accepts all code points including unassigned ones and lone surrogates.
    match unsafe { icu::u_getIntPropertyValue(cp as i32, EAST_ASIAN_WIDTH) } {
        3 | 5 => 2,
        1 if wide => 2,
        _ => 1,
    }
}

fn scalar_width(cp: u32, wide: bool) -> usize {
    if cp < 0xa0 { return usize::from((0x20..0x7f).contains(&cp)); }
    if matches!(cp, 0xad | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x8e2 | 0x1160..=0x11ff
        | 0x180b..=0x180f | 0x1ab0..=0x1aff | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060..=0x206f
        | 0x20d0..=0x20ff | 0xd7b0..=0xd7ff | 0xd800..=0xdfff | 0xfeff | 0x1bca0..=0x1bca3
        | 0x1d173..=0x1d17a | 0xe0000..=0xe007f)
        || matches!(unicode::category(cp), Category::NonspacingMark | Category::EnclosingMark)
        || ((0x900..=0xd4f).contains(&cp) && matches!(cp & 0x7f, 0..=2 | 0x3a..=0x3c | 0x3e..=0x4d | 0x51..=0x57 | 0x62..=0x63))
    { return 0; }
    east_asian_width(cp, wide)
}

/// Bun hard wraps by scalar widths, not the Node per-code-point mode or Bun cluster widths.
fn wrap_scalar_width(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let cp = int(rt, arg(args, 0))? as u32;
    Ok(int_value(scalar_width(cp, flag(arg(args, 1))) as i64))
}

/// Whether the first scalar of a word fuses with its preceding separator.
fn joins_space(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let cp = int(rt, arg(args, 0))? as u32;
    Ok(if Boundary::new(0x20).joins(cp) { Value::TRUE } else { Value::FALSE })
}

/// Node's ICU per-code-point mode: East Asian width and emoji presentation take precedence
/// over category. SOFT HYPHEN is explicitly visible in this mode but not Bun's cluster mode.
fn node_width(cp: u32, wide: bool) -> usize {
    if cp < 0xa0 { return usize::from((0x20..0x7f).contains(&cp)); }
    if east_asian_width(cp, wide) == 2 || property(cp, EMOJI_PRESENTATION) { return 2; }
    usize::from(cp == 0xad || !(matches!(unicode::category(cp), Category::Control | Category::Format
        | Category::EnclosingMark | Category::NonspacingMark) || is_modifier(cp)))
}

fn is_modifier(cp: u32) -> bool { (0x1f3fb..=0x1f3ff).contains(&cp) }
fn is_flag(cp: u32) -> bool { (0x1f1e6..=0x1f1ff).contains(&cp) }
fn emoji_base(cp: u32) -> bool { cp >= 0x203c && !(0x2c00..0x1f000).contains(&cp) && property(cp, EMOJI) }

/// UAX #29 state for the pending cluster. Bun's uucode classes distinguish Emoji_Modifier
/// from ordinary Extend: a modifier joins its modifier base, not an arbitrary preceding base.
struct Boundary {
    previous: u32,
    class: Break,
    indic: Indic,
    pictographic_run: bool,
    zwj_after_pictograph: bool,
    regional_run: usize,
}

fn class(cp: u32) -> Break {
    if cp < 0x300 { Break::Other } else { unicode::grapheme_cluster_break(cp) }
}

impl Boundary {
    fn new(cp: u32) -> Self {
        Self { previous: cp, class: class(cp), indic: if cp < 0x300 { Indic::None } else { unicode::indic_conjunct_break(cp) },
            pictographic_run: cp >= 0xa9 && unicode::extended_pictographic(cp), zwj_after_pictograph: false,
            regional_run: usize::from(is_flag(cp)) }
    }

    fn joins(&mut self, cp: u32) -> bool {
        let next = class(cp);
        let indic = if cp < 0x300 { Indic::None } else { unicode::indic_conjunct_break(cp) };
        let pictograph = cp >= 0xa9 && unicode::extended_pictographic(cp);
        let joins = match (self.class, next) {
            (Break::Prepend, _) | (_, Break::Zwj | Break::SpacingMark) => true,
            (_, Break::Extend) => !is_modifier(cp) || property(self.previous, EMOJI_MODIFIER_BASE),
            (Break::L, Break::L | Break::V | Break::Lv | Break::Lvt)
            | (Break::Lv | Break::V, Break::V | Break::T) | (Break::Lvt | Break::T, Break::T) => true,
            (Break::RegionalIndicator, Break::RegionalIndicator) => self.regional_run % 2 == 1,
            _ => (self.zwj_after_pictograph && pictograph) || (self.indic == Indic::Linker && indic == Indic::Consonant),
        };
        if joins {
            self.zwj_after_pictograph = next == Break::Zwj && self.pictographic_run;
            self.pictographic_run = pictograph || (self.pictographic_run && next == Break::Extend);
            self.indic = match (self.indic, indic) {
                (i @ (Indic::Consonant | Indic::Linker), Indic::Extend) => i,
                (Indic::None | Indic::Extend, Indic::Linker) => Indic::None,
                (_, i) => i,
            };
            self.regional_run = if is_flag(cp) { self.regional_run + 1 } else { 0 };
            self.class = next;
            self.previous = cp;
        }
        joins
    }
}

fn cluster_width(mut points: impl Iterator<Item = u32>, wide: bool) -> usize {
    let Some(mut first) = points.next() else { return 0 };
    let mut width = 0;
    loop {
        let base = scalar_width(first, wide);
        let mut following = points.next();
        // ASCII pairs cannot form a width-changing cluster. Leave the last ASCII code point
        // pending so that a following keycap or variation selector can still modify it.
        if first < 0x80 && following.is_some_and(|cp| cp < 0x80) {
            width += base;
            first = following.unwrap();
            continue;
        }
        let mut boundary = Boundary::new(first);
        let mut sum = base;
        let mut multi = false;
        let mut regional = is_flag(first);
        let mut keycap = first == 0x20e3;
        let mut emoji_sequence = is_modifier(first) || first == 0x200d;
        let (mut vs15, mut vs16) = (false, false);
        while let Some(cp) = following {
            if !boundary.joins(cp) { break; }
            multi = true;
            sum = (sum + scalar_width(cp, wide)).min(1023);
            regional |= is_flag(cp);
            keycap |= cp == 0x20e3;
            emoji_sequence |= cp == 0x200d || is_modifier(cp);
            vs15 |= cp == 0xfe0e;
            vs16 |= cp == 0xfe0f;
            following = points.next();
        }
        width += if keycap || (regional && multi) { 2 }
            else if regional { 1 }
            else if emoji_sequence && emoji_base(first) { 2 }
            else if vs15 || vs16 {
                if vs16 && (matches!(first, 0xa9 | 0xae) || emoji_base(first)) { 2 } else { base }
            } else { sum };
        let Some(next) = following else { break };
        first = next;
    }
    width
}

/// Width of a string of printable, independent scalars. The fast path never
/// breaks a possible cluster: one nonordinary scalar sends the *whole* input
/// to the grapheme/escape machine. No string or runtime objects are cached.
fn simple_columns<U: Copy + Into<u32>>(units: &[U], wide: bool, per_point: bool) -> Option<usize> {
    use core::cell::Cell;
    const SLOTS: usize = 64;
    const COMPLEX: u8 = u8::MAX;
    thread_local! {
        // Unicode and ICU properties are immutable for the process. Cache
        // repeated non-ASCII scalars, not arbitrary text or user objects.
        static SCALARS: [Cell<(u32, u8)>; SLOTS] = const { [const { Cell::new((0, 0)) }; SLOTS] };
    }
    let non_ascii = |cp: u32| {
        // C1 introducers may change the ANSI state. Leave controls, lone UTF-16
        // halves and per-cluster overrides to the normal implementation.
        if cp < 0xa0 || (0xd800..=0xdfff).contains(&cp) { return None; }
        let key = cp << 2 | u32::from(wide) << 1 | u32::from(per_point);
        let width = SCALARS.with(|slots| {
            let slot = &slots[(cp ^ (cp >> 6)) as usize & (SLOTS - 1)];
            let (old, width) = slot.get();
            if old == key { return width; }
            let width = if per_point {
                node_width(cp, wide) as u8
            } else if class(cp) == Break::Other
                && (cp < 0x300 || unicode::indic_conjunct_break(cp) != Indic::Linker)
                && !is_flag(cp) && cp != 0x20e3
            {
                scalar_width(cp, wide) as u8
            } else {
                COMPLEX
            };
            slot.set((key, width));
            width
        });
        (width != COMPLEX).then_some(usize::from(width))
    };
    let mut result = 0;
    let (blocks, tail) = units.as_chunks::<8>();
    for block in blocks {
        // Non-short-circuit reduction permits packed comparisons and one
        // branch per group of eight ASCII units, even in a four-byte string.
        if block.iter().fold(true, |ok, &u| ok & (u.into().wrapping_sub(32) < 95)) {
            result += 8;
            continue;
        }
        for &u in block {
            let cp = u.into();
            result += if cp.wrapping_sub(32) < 95 { 1 } else { non_ascii(cp)? };
        }
    }
    for &u in tail {
        let cp = u.into();
        result += if cp.wrapping_sub(32) < 95 { 1 } else { non_ascii(cp)? };
    }
    Some(result)
}

/// Fixed-width input. Plain text from a caller that already stripped escapes
/// need not drive the ANSI state machine again. Check all the introducers,
/// including C1 OSC, DCS, APC, SOS and PM, not only ESC.
fn wide_width<U: Copy + Into<u32>>(units: &[U], count_ansi: bool, wide: bool, per_point: bool) -> usize {
    if let Some(width) = simple_columns(units, wide, per_point) { return width; }
    fn measure(points: impl Iterator<Item = u32>, wide: bool, per_point: bool) -> usize {
        if per_point { points.map(|cp| node_width(cp, wide)).sum() }
        else { cluster_width(points.filter(|&cp| !(0xd800..=0xdfff).contains(&cp)), wide) }
    }
    let points = units.iter().copied().map(Into::into);
    if count_ansi || !points.clone().any(introduces_escape) {
        return measure(points, wide, per_point);
    }
    let mut escape = Escape::Ground;
    measure(points.filter_map(|cp| escape.visible(cp)), wide, per_point)
}

fn display_width(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let s = Gc::<Str>::exact(arg(args, 0)).ok_or_else(|| type_error(rt, "internal:icu: expected a string"))?;
    let count_ansi = flag(arg(args, 1));
    let wide = flag(arg(args, 2));
    let per_point = flag(arg(args, 3));
    Ok(int_value(WidthOptions { count_ansi, wide, per_point }.columns(s)))
}

#[derive(Default)]
struct WidthOptions {
    count_ansi: bool,
    wide: bool,
    per_point: bool,
}

fn string_width(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = arg(args, 0);
    if input.is_undefined() { return Ok(int_value(0)); }
    let input = js::js_to_string(rt, input)?;
    let text = Gc::<Str>::exact(input).expect("ToString");
    if string::len(text) == 0 { return Ok(int_value(0)); }
    let options = arg(args, 1);
    let options = if let Some(plain) = WidthOptions::literal(rt, options) {
        plain
    } else if !js::ops_helpers::is_primitive(options) && !js::symbols::is_symbol(rt, options) {
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, input);
            WidthOptions::read(rt, options)
        })?
    } else {
        WidthOptions::default()
    };
    Ok(int_value(options.columns(text)))
}

/// Display width with Bun's default options and no observable option lookups.
#[inline]
pub fn string_columns(text: Gc<Str>) -> i64 {
    WidthOptions::default().columns(text)
}

/// Whether the option object has a small ordinary literal's callback-free shape and values.
pub fn literal_width_options(rt: &Rt, options: Value) -> bool {
    WidthOptions::literal(rt, options).is_some()
}

/// Like [`string_columns`], with live literal options. A changed layout that needs
/// observable property lookups returns -1 before reading any such properties.
#[inline]
pub fn literal_string_columns(rt: &Rt, text: Gc<Str>, options: Value) -> i64 {
    WidthOptions::literal(rt, options).map_or(-1, |opts| opts.columns(text))
}

fn option_value(value: Value, fallback: bool) -> bool {
    if value.is_undefined() || value.is_none() || Gc::<Str>::exact(value).is_some_and(|s| string::len(s) == 0) {
        fallback
    } else {
        js::ops_helpers::js_truthy(value)
    }
}

/// Read the first slot above Object.prototype, or delegate to the first proxy's `[[Get]]`.
fn option(rt: &mut Rt, options: Value, key: &'static str, fallback: bool) -> PyResult<bool> {
    let key = js::name(rt, key)?;
    let end = js::state_rt(rt, &js::JS_OBJECT_PROTO_KEY);
    let mut owner = options;
    loop {
        if js::proxy::is_proxy(rt, owner) || js::protos::has_own(rt, owner, key)? {
            return Ok(option_value(js::ops_helpers::get_prop(rt, options, key)?, fallback));
        }
        owner = js::proxy::get_prototype_of(rt, owner)?;
        if owner.is_none() || owner == end { return Ok(fallback); }
    }
}

impl WidthOptions {
    fn read(rt: &mut Rt, options: Value) -> PyResult<Self> {
        Ok(Self {
            count_ansi: option(rt, options, "countAnsiEscapeCodes", false)?,
            wide: !option(rt, options, "ambiguousIsNarrow", true)?,
            per_point: option(rt, options, "perCodePoint", false)?,
        })
    }

    /// Compact ordinary literals cannot have inherited options or accessors.
    #[inline]
    fn literal(rt: &Rt, options: Value) -> Option<Self> {
        let map = Gc::<Dict>::exact(options)?;
        let len = dict::len(map);
        if (len != 0 && dict::inline_key_owner(map).is_none()) || dict::metadata(map).is_some()
            || !dict::has_only_exact_str_keys(&map) || len > 8
            || options == js::state_rt(rt, &js::JS_OBJECT_PROTO_KEY)
        {
            return None;
        }
        let mut flags = Self::default();
        let mut cursor = 0;
        while let Some((k, v)) = dict::next_item(map, &mut cursor) {
            let key = Gc::<Str>::exact(k)?;
            match string::narrow_units(&key) {
                Some(b"countAnsiEscapeCodes") => flags.count_ansi = option_value(v, false),
                Some(b"ambiguousIsNarrow") => flags.wide = !option_value(v, true),
                Some(b"perCodePoint") => flags.per_point = option_value(v, false),
                _ => continue,
            }
            if rt.is_lazy_import(v) { return None; }
        }
        Some(flags)
    }

    #[inline]
    fn columns(self, s: Gc<Str>) -> i64 {
        let Self { count_ansi, wide, per_point } = self;
        let width = if let Some(bytes) = string::narrow_units(&s) {
            if is_printable_ascii!(bytes, u8, 16) { return bytes.len() as i64; }
            // Latin-1 never needs clustering, including complete ASCII/ANSI prompt frames.
            let mut state = Escape::Ground;
            bytes.iter().map(|&c| u32::from(c)).filter_map(|cp| if count_ansi { Some(cp) } else { state.visible(cp) }).map(|cp| {
                if cp < 0xa0 { usize::from(printable_ascii(cp)) }
                else if per_point { node_width(cp, wide) }
                else if !wide { usize::from(cp != 0xad) } else { scalar_width(cp, true) }
            }).sum()
        } else if let Some(units) = string::ucs2_units(&s) {
            if is_printable_ascii!(units, u16, 8) { return units.len() as i64; }
            wide_width(units, count_ansi, wide, per_point)
        } else {
            let units = string::ucs4_units(&s).expect("wide string");
            if is_printable_ascii!(units, u32, 4) { return units.len() as i64; }
            wide_width(units, count_ansi, wide, per_point)
        };
        width as i64
    }
}
