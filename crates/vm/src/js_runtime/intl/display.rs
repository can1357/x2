//! Display columns (`Bun.stringWidth` / Node inspect) and escape removal (`Bun.stripANSI`).
//! Implements Bun 1.4.4's ANSIHelpers.h and stringWidth.cpp over the string's own code points.
//! In particular, SGR changes may occur *inside* a grapheme; skipping them must not flush it.

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Gc, MethodDef, PyResult, Rt};
use unicode::{Category, GraphemeClusterBreak as Break, IndicConjunctBreak as Indic};

use super::{arg, flag, int, natives, type_error};
use crate::js_runtime::int_value;

pub(super) static FUNCTIONS: &[MethodDef] = natives! {
    "displayWidth" => display_width(input, count_ansi, ambiguous_wide, per_code_point);
    "tryDisplayWidth" => try_display_width(input, options): objects::SigEffects::READS;
    "stripANSI" => strip_ansi(input);
    "scalarWidth" => wrap_scalar_width(codepoint, ambiguous_wide): objects::SigEffects::THROWS;
    "joinsSpace" => joins_space(codepoint): objects::SigEffects::THROWS;
};

#[derive(Clone, Copy, PartialEq)]
enum Escape { Ground, Esc, Intermediate, Csi, Osc, ControlString }

impl Escape {
    /// One ECMA-48 step. Return the visible part, if any. Bun operates on UTF-16: an nF
    /// intermediate consumes just one code unit even when it is the high half of an astral.
    fn visible(&mut self, cp: u32) -> Option<u32> {
        use Escape::{ControlString, Csi, Esc, Ground, Intermediate, Osc};
        *self = match (*self, cp) {
            (_, 0x1b) => Esc, // Fresh ESC also aborts an outstanding sequence.
            (Ground, 0x9b) | (Esc, 0x5b) => Csi,
            (Ground, 0x9d) | (Esc, 0x5d) => Osc,
            (Ground, 0x90 | 0x98 | 0x9e | 0x9f) | (Esc, 0x50 | 0x58 | 0x5e | 0x5f) => ControlString,
            (Ground, _) => return Some(cp),
            (Esc, 0x20..=0x2f) => Intermediate,
            (Esc, 0x30..=0x7e | 0x18 | 0x1a | 0x9c) => Ground,
            (Esc, _) => {
                // A C1 introducer after a malformed ESC begins its own sequence.
                *self = Ground;
                return self.visible(cp);
            }
            (Intermediate, 0x10000..) => {
                *self = Ground;
                return Some(0xdc00 + ((cp - 0x10000) & 0x3ff));
            }
            (Intermediate, _) | (Csi, 0x40..=0x7e) | (Osc, 7) | (_, 0x18 | 0x1a | 0x9c) => Ground,
            (state, _) => state,
        };
        None
    }
}

fn strip_ansi(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let input = arg(args, 0);
    let s = Gc::<Str>::exact(input).ok_or_else(|| type_error(rt, "internal:icu: expected a string"))?;
    let mut state = Escape::Ground;
    let plain = string::code_points(s).filter_map(move |cp| state.visible(cp));
    let (len, max) = plain.clone().fold((0, 0), |(len, max), cp| (len + 1, max.max(cp)));
    if len == string::len(s) { return Ok(input); }
    string::from_sized_code_points(rt, len, max, plain)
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
    if count_ansi || !points.clone().any(|cp| matches!(cp, 0x1b | 0x90 | 0x98 | 0x9b | 0x9d..=0x9f)) {
        return measure(points, wide, per_point);
    }
    let mut escape = Escape::Ground;
    measure(points.filter_map(|cp| escape.visible(cp)), wide, per_point)
}

fn display_width(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let s = Gc::<Str>::exact(arg(args, 0)).ok_or_else(|| type_error(rt, "internal:icu: expected a string"))?;
    let count_ansi = flag(arg(args, 1));
    let wide = flag(arg(args, 2));
    let per_code_point = flag(arg(args, 3));
    Ok(width_of(s, count_ansi, wide, per_code_point))
}

/// Fast read of a small ordinary literal options bag. A metadata-bearing
/// receiver, inherited options, proxies or Python mappings use the wrapper's
/// ordered, observable option lookup instead. No user code or allocation here.
fn try_display_width(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::exact(arg(args, 0)) else { return Ok(Value::UNDEFINED) };
    let options = arg(args, 1);
    let Some(map) = Gc::<Dict>::exact(options) else { return Ok(Value::UNDEFINED) };
    if dict::inline_key_owner(map).is_none() || dict::metadata(map).is_some()
        || !dict::has_only_exact_str_keys(&map) || dict::len(map) > 8
        || options == crate::js_runtime::state_rt(rt, &crate::js_runtime::JS_OBJECT_PROTO_KEY)
    {
        return Ok(Value::UNDEFINED);
    }
    let (mut ansi, mut narrow, mut per_point) = (false, true, false);
    let mut cursor = 0;
    while let Some((k, v)) = dict::next_item(map, &mut cursor) {
        let Some(key) = Gc::<Str>::exact(k) else { return Ok(Value::UNDEFINED) };
        let slot = match string::narrow_units(&key) {
            Some(b"countAnsiEscapeCodes") => &mut ansi,
            Some(b"ambiguousIsNarrow") => &mut narrow,
            Some(b"perCodePoint") => &mut per_point,
            _ => continue,
        };
        if rt.is_lazy_import(v) { return Ok(Value::UNDEFINED); }
        if !(v.is_undefined() || v.is_none() || Gc::<Str>::exact(v).is_some_and(|s| string::len(s) == 0)) {
            *slot = crate::js_runtime::ops_helpers::js_truthy(v);
        }
    }
    Ok(width_of(text, ansi, !narrow, per_point))
}

fn width_of(s: Gc<Str>, count_ansi: bool, wide: bool, per_code_point: bool) -> Value {
    let width = if let Some(bytes) = string::narrow_units(&s) {
        // Latin-1 never needs clustering. This covers complete ASCII/ANSI prompt frames
        // without allocating, using a break iterator, or looking up Unicode properties.
        let mut state = Escape::Ground;
        bytes.iter().map(|&c| u32::from(c)).filter_map(|cp| if count_ansi { Some(cp) } else { state.visible(cp) }).map(|cp| {
            if cp < 0xa0 { usize::from((0x20..0x7f).contains(&cp)) }
            else if per_code_point { node_width(cp, wide) }
            else if !wide { usize::from(cp != 0xad) } else { scalar_width(cp, true) }
        }).sum()
    } else if let Some(units) = string::ucs2_units(&s) {
        wide_width(units, count_ansi, wide, per_code_point)
    } else {
        wide_width(string::ucs4_units(&s).expect("wide string"), count_ansi, wide, per_code_point)
    };
    int_value(width as i64)
}
