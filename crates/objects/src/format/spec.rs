//! Parsing and application of the format mini-language's common layout options.

use core::iter::repeat_n;

use crate::error::{ErrArg, Exc, PyResult, Raised};
use crate::layout::Gc;
use crate::runtime::Rt;
use crate::string::{self, Str};

#[derive(Clone)]
pub(super) struct Spec {
    pub(super) fill: u32,
    pub(super) align: Option<u32>,
    pub(super) sign: Option<u32>,
    pub(super) coerce_zero: bool,
    pub(super) alternate: bool,
    pub(super) width: usize,
    pub(super) grouping: Option<u32>,
    pub(super) fraction_grouping: Option<u32>,
    pub(super) precision: Option<usize>,
    pub(super) kind: u32,
}

impl Spec {
    pub(super) const fn empty(kind: u32) -> Self {
        Self {
            fill: 32,
            align: None,
            sign: None,
            coerce_zero: false,
            alternate: false,
            width: 0,
            grouping: None,
            fraction_grouping: None,
            precision: None,
            kind,
        }
    }

    pub(super) fn parse(
        rt: &mut Rt,
        text: Gc<Str>,
        type_name: &str,
        default: u32,
    ) -> PyResult<Self> {
        let scanned = match string::narrow_units(&text) {
            Some(units) => Self::scan(units, default),
            None => Self::scan(&string::code_points(text).collect::<Vec<_>>(), default),
        };
        scanned.map_err(|error| error.raise(rt, text, type_name))
    }

    /// Scans the code units `chars` of a spec whose presentation type defaults to `default`
    /// (`s` for strs, `d` for ints, none for floats), checking what does not depend on the
    /// value's type.
    pub(super) fn scan<T: Copy + Into<u32>>(chars: &[T], default: u32) -> Result<Self, ScanError> {
        let at_char = |index: usize| chars.get(index).map(|&c| Into::<u32>::into(c));
        let mut spec = Self::empty(default);
        let mut at = 0;
        if let (Some(fill), Some(align)) = (at_char(0), at_char(1).filter(|c| is_align(*c))) {
            spec.fill = fill;
            spec.align = Some(align);
            at = 2;
        } else if let Some(align) = at_char(0).filter(|c| is_align(*c)) {
            spec.align = Some(align);
            at = 1;
        }
        if let Some(sign) = at_char(at).filter(|c| matches!(c, 43 | 45 | 32)) {
            spec.sign = Some(sign);
            at += 1;
        }
        if at_char(at) == Some(122) {
            spec.coerce_zero = true;
            at += 1;
        }
        if at_char(at) == Some(35) {
            spec.alternate = true;
            at += 1;
        }
        if at_char(at) == Some(48) {
            if !at_char(1).is_some_and(is_align) {
                spec.fill = 48;
            }
            if spec.align.is_none() && default != 115 {
                spec.align = Some(61);
            }
            at += 1;
        }
        spec.width = decimal(chars, &mut at)?.unwrap_or(0);
        spec.grouping = grouping(chars, &mut at)?;
        if at_char(at) == Some(46) {
            at += 1;
            spec.precision = decimal(chars, &mut at)?;
            spec.fraction_grouping = grouping(chars, &mut at)?;
            if spec.precision.is_none() && spec.fraction_grouping.is_none() {
                return Err(ScanError::MissingPrecision);
            }
        }
        if let Some(kind) = at_char(at) {
            spec.kind = kind;
            at += 1;
        }
        if at != chars.len() {
            return Err(ScanError::Invalid);
        }
        if let Some(group) = spec.grouping {
            let permitted = matches!(spec.kind, 0 | 100 | 101 | 69 | 102 | 70 | 103 | 71 | 37)
                || group == 95 && matches!(spec.kind, 98 | 111 | 120 | 88);
            if !permitted {
                return Err(ScanError::Separator {
                    group,
                    kind: spec.kind,
                });
            }
        }
        if let Some(group) = spec.fraction_grouping
            && spec.kind == 110
        {
            return Err(ScanError::Separator { group, kind: 110 });
        }
        Ok(spec)
    }

    pub(super) fn unknown(&self, rt: &mut Rt, name: &str) -> Raised {
        let code = format_code(self.kind);
        rt.raise(
            Exc::ValueError,
            format_args!("Unknown format code '{code}' for object of type '{name}'"),
        )
    }
}

/// Why a spec did not scan; [`Spec::parse`] raises the matching `ValueError`.
#[derive(Debug)]
pub(super) enum ScanError {
    /// A width or precision does not fit a `Py_ssize_t`.
    TooManyDigits,
    /// `,` and `_` follow each other.
    BothSeparators,
    /// A `.` with neither digits nor a separator after it.
    MissingPrecision,
    /// Characters are left after the presentation type.
    Invalid,
    /// The separator `group` is not allowed with the presentation type `kind`.
    Separator { group: u32, kind: u32 },
}

impl ScanError {
    /// The `ValueError` for this error in `spec`, formatting a value of type `type_name`.
    fn raise(self, rt: &mut Rt, spec: Gc<Str>, type_name: &str) -> Raised {
        match self {
            Self::TooManyDigits => {
                rt.raise(Exc::ValueError, "Too many decimal digits in format string")
            }
            Self::BothSeparators => rt.raise(Exc::ValueError, "Cannot specify both ',' and '_'."),
            Self::MissingPrecision => {
                rt.raise(Exc::ValueError, "Format specifier missing precision")
            }
            Self::Invalid => {
                let mut message: Vec<u32> = "Invalid format specifier '"
                    .bytes()
                    .map(u32::from)
                    .collect();
                message.extend(string::code_points(spec));
                message.extend(
                    format!("' for object of type '{type_name}'")
                        .bytes()
                        .map(u32::from),
                );
                match string::from_code_points(rt, &message) {
                    Ok(message) => rt.raise(Exc::ValueError, message),
                    Err(raised) => raised,
                }
            }
            Self::Separator { group, kind } => {
                let group = char::from_u32(group).expect("grouping is ASCII");
                let kind = format_code(kind);
                rt.raise(
                    Exc::ValueError,
                    format_args!("Cannot specify '{group}' with '{kind}'."),
                )
            }
        }
    }
}

const fn is_align(c: u32) -> bool {
    matches!(c, 60 | 62 | 61 | 94)
}

fn decimal<T: Copy + Into<u32>>(chars: &[T], at: &mut usize) -> Result<Option<usize>, ScanError> {
    let start = *at;
    let mut result = 0_usize;
    while let Some(digit) = chars.get(*at).and_then(|&c| decimal_value(c.into())) {
        result = result
            .checked_mul(10)
            .and_then(|v| v.checked_add(digit as usize))
            .filter(|v| isize::try_from(*v).is_ok())
            .ok_or(ScanError::TooManyDigits)?;
        *at += 1;
    }
    Ok((*at != start).then_some(result))
}

/// The decimal value of the digit `c` (any Unicode decimal digit).
fn decimal_value(c: u32) -> Option<u8> {
    if c < 128 {
        c.checked_sub(48)
            .filter(|digit| *digit < 10)
            .map(|digit| digit as u8)
    } else {
        unicode::decimal(c)
    }
}

fn grouping<T: Copy + Into<u32>>(chars: &[T], at: &mut usize) -> Result<Option<u32>, ScanError> {
    let group = chars
        .get(*at)
        .map(|&c| Into::<u32>::into(c))
        .filter(|c| matches!(c, 44 | 95));
    if let Some(group) = group {
        *at += 1;
        if chars
            .get(*at)
            .map(|&c| Into::<u32>::into(c))
            .is_some_and(|next| matches!(next, 44 | 95) && next != group)
        {
            return Err(ScanError::BothSeparators);
        }
    }
    Ok(group)
}

fn format_code(c: u32) -> String {
    if (33..128).contains(&c) {
        char::from_u32(c).expect("ASCII").to_string()
    } else {
        format!("\\x{c:x}")
    }
}

pub(super) fn reserve(rt: &mut Rt, text: &mut Vec<u32>, count: usize) -> PyResult<()> {
    text.try_reserve(count)
        .map_err(|_| rt.raise(Exc::MemoryError, ErrArg::Empty))
}

pub(super) fn pad(
    rt: &mut Rt,
    mut text: Vec<u32>,
    spec: &Spec,
    default: u32,
    prefix: usize,
) -> PyResult<Vec<u32>> {
    let old_len = text.len();
    let count = spec.width.saturating_sub(old_len);
    if count == 0 {
        return Ok(text);
    }
    let align = spec.align.unwrap_or(default);
    reserve(rt, &mut text, count)?;
    text.resize(old_len + count, spec.fill);
    if align == 61 {
        text.copy_within(prefix..old_len, prefix + count);
        text[prefix..prefix + count].fill(spec.fill);
    } else {
        let left = match align {
            60 => 0,
            94 => count / 2,
            _ => count,
        };
        text.copy_within(..old_len, left);
        text[..left].fill(spec.fill);
        text[left + old_len..].fill(spec.fill);
    }
    Ok(text)
}

pub(super) fn signed_digits(
    rt: &mut Rt,
    digits: &str,
    negative: bool,
    prefix: &str,
    group_size: usize,
    spec: &Spec,
) -> PyResult<Vec<u32>> {
    let sign = if negative {
        Some(45)
    } else {
        spec.sign.filter(|c| *c != 45)
    };
    let prefix_len = usize::from(sign.is_some()) + prefix.len();
    // Radix integers can contain letters, including 'e'; only decimal/float output
    // has a fractional or exponent suffix that must be excluded from grouping.
    let integer_end = if matches!(spec.kind, 98 | 111 | 120 | 88) {
        digits.len()
    } else {
        digits
            .bytes()
            .position(|c| !c.is_ascii_digit())
            .unwrap_or(digits.len())
    };
    let (integer, tail) = digits.split_at(integer_end);
    let fraction_digits = tail
        .strip_prefix('.')
        .map_or(0, |s| s.bytes().take_while(u8::is_ascii_digit).count());
    let fraction_groups = if spec.fraction_grouping.is_some() {
        fraction_digits.saturating_sub(1) / 3
    } else {
        0
    };
    let zeros = if spec.fill == 48 && spec.align.unwrap_or(62) == 61 && integer_end != 0 {
        let mut low = integer.len();
        let mut high = low.max(spec.width);
        while low < high {
            let mid = low + (high - low) / 2;
            let groups = if spec.grouping.is_some() {
                mid.saturating_sub(1) / group_size
            } else {
                0
            };
            let length = prefix_len
                .saturating_add(mid)
                .saturating_add(groups)
                .saturating_add(tail.len())
                .saturating_add(fraction_groups);
            if length < spec.width {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low - integer.len()
    } else {
        0
    };
    let n = integer.len().saturating_add(zeros);
    let groups = if spec.grouping.is_some() {
        n.saturating_sub(1) / group_size
    } else {
        0
    };
    let total = prefix_len
        .saturating_add(n)
        .saturating_add(groups)
        .saturating_add(tail.len())
        .saturating_add(fraction_groups);
    let mut text = Vec::new();
    reserve(rt, &mut text, total)?;
    if let Some(sign) = sign {
        text.push(sign);
    }
    text.extend(prefix.bytes().map(u32::from));
    for (at, c) in repeat_n(b'0', zeros).chain(integer.bytes()).enumerate() {
        if at != 0
            && (n - at).is_multiple_of(group_size)
            && let Some(group) = spec.grouping
        {
            text.push(group);
        }
        text.push(u32::from(c));
    }
    let mut fraction_count = 0_usize;
    let mut in_fraction = false;
    for c in tail.bytes() {
        if c == b'.' {
            in_fraction = true;
        } else if !c.is_ascii_digit() {
            in_fraction = false;
        }
        if in_fraction && c.is_ascii_digit() {
            if fraction_count != 0
                && fraction_count.is_multiple_of(3)
                && let Some(group) = spec.fraction_grouping
            {
                text.push(group);
            }
            fraction_count += 1;
        }
        text.push(u32::from(c));
    }
    pad(rt, text, spec, 62, prefix_len)
}
