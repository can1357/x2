//! `CPython`'s Unicode normalization algorithms (NFC, NFD, NFKC, NFKD).
//!
//! The decomposition follows `CPython`'s stack algorithm: algorithmic Hangul
//! syllables, then (for the 3.2.0 view) its single-code-point corrections, then
//! the recursive table decomposition; runs of non-starters are stably sorted by
//! the current canonical combining class. Composition reproduces `CPython`'s
//! `nfc_nfkc` loop exactly, including how it tracks blocked characters, over
//! the primary composites (canonical pairs whose first character is a starter,
//! minus `CompositionExclusions.txt`). The quick check uses the current
//! database's `NF*_QC` properties and the canonical-order test.

use core::cmp::Ordering;

use crate::{combining, decomposition_of, quick_check_of, record, record_3_2_0, u32_at, ucd_3_2_0};

const S_BASE: u32 = 0xAC00;
const L_BASE: u32 = 0x1100;
const V_BASE: u32 = 0x1161;
const T_BASE: u32 = 0x11A7;
const L_COUNT: u32 = 19;
const V_COUNT: u32 = 21;
const T_COUNT: u32 = 28;
const N_COUNT: u32 = V_COUNT * T_COUNT;
const S_COUNT: u32 = L_COUNT * N_COUNT;

static COMPOSITIONS: &[u8] = include_bytes!("tables/composition.bin");

/// A Unicode normalization form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Form {
    /// Canonical decomposition followed by canonical composition.
    Nfc,
    /// Canonical decomposition.
    Nfd,
    /// Compatibility decomposition followed by canonical composition.
    Nfkc,
    /// Compatibility decomposition.
    Nfkd,
}

impl Form {
    /// Parse a form name exactly as `unicodedata.normalize` accepts it.
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "NFC" => Some(Self::Nfc),
            "NFD" => Some(Self::Nfd),
            "NFKC" => Some(Self::Nfkc),
            "NFKD" => Some(Self::Nfkd),
            _ => None,
        }
    }

    const fn composes(self) -> bool {
        matches!(self, Self::Nfc | Self::Nfkc)
    }

    const fn compatibility(self) -> bool {
        matches!(self, Self::Nfkc | Self::Nfkd)
    }

    const fn quick_check_shift(self) -> u32 {
        match self {
            Self::Nfd => 0,
            Self::Nfkd => 2,
            Self::Nfc => 4,
            Self::Nfkc => 6,
        }
    }
}

/// The database whose decompositions drive normalization.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Version {
    /// The current database ([`crate::UNICODE_VERSION`]).
    Current,
    /// The Unicode 3.2.0 view of [`crate::ucd_3_2_0`].
    Unicode3_2_0,
}

/// The outcome of a normalization quick check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuickCheck {
    /// The input is certainly normalized.
    Yes,
    /// Only the full algorithm can tell.
    Maybe,
    /// The input is certainly not normalized.
    No,
}

/// Run `CPython`'s quick check of `input` for `form` against the current database.
///
/// With `yes_only`, the scan stops with [`QuickCheck::Maybe`] at the first character
/// whose property is not "yes" (the form `unicodedata.normalize` uses); otherwise a "no"
/// property answers [`QuickCheck::No`]. Non-canonical combining order always answers
/// [`QuickCheck::No`]. `CPython` disables the quick check for the 3.2.0 view.
pub fn quick_check(form: Form, input: &[u32], yes_only: bool) -> QuickCheck {
    let shift = form.quick_check_shift();
    let mut previous = 0;
    let mut result = QuickCheck::Yes;
    for &cp in input {
        let class = combining(cp);
        if class != 0 && previous > class {
            return QuickCheck::No;
        }
        previous = class;
        match (quick_check_of(cp) >> shift) & 3 {
            0 => {}
            _ if yes_only => return QuickCheck::Maybe,
            1 => result = QuickCheck::Maybe,
            _ => return QuickCheck::No,
        }
    }
    result
}

/// Replace `output` with the normalization of `input` under `form` and `version`.
///
/// This is the full algorithm without the quick check, so it always builds a fresh
/// result; callers reproduce `CPython`'s quick-check shortcut with [`quick_check`].
pub fn normalize(form: Form, version: Version, input: &[u32], output: &mut Vec<u32>) {
    output.clear();
    decompose(form.compatibility(), version, input, output);
    if form.composes() {
        compose(output);
    }
}

fn decompose(compatibility: bool, version: Version, input: &[u32], output: &mut Vec<u32>) {
    let mut stack = Vec::new();
    for &cp in input {
        stack.push(cp);
        while let Some(code) = stack.pop() {
            if (S_BASE..S_BASE + S_COUNT).contains(&code) {
                let index = code - S_BASE;
                output.push(L_BASE + index / N_COUNT);
                output.push(V_BASE + (index % N_COUNT) / T_COUNT);
                if !index.is_multiple_of(T_COUNT) {
                    output.push(T_BASE + index % T_COUNT);
                }
                continue;
            }
            let text = match version {
                Version::Current => decomposition_of(record(code)),
                Version::Unicode3_2_0 => {
                    if let Some(corrected) = ucd_3_2_0::normalization_correction(code) {
                        stack.push(corrected);
                        continue;
                    }
                    decomposition_of(record_3_2_0(code))
                }
            };
            let (tagged, mapping) = match text.strip_prefix('<') {
                Some(rest) => (
                    true,
                    rest.split_once("> ").map_or("", |(_, mapping)| mapping),
                ),
                None => (false, text),
            };
            if mapping.is_empty() || (tagged && !compatibility) {
                output.push(code);
                continue;
            }
            let start = stack.len();
            stack.extend(
                mapping
                    .split(' ')
                    .map(|hex| u32::from_str_radix(hex, 16).expect("generated hexadecimal")),
            );
            stack[start..].reverse();
        }
    }
    let mut index = 0;
    while index < output.len() {
        if combining(output[index]) == 0 {
            index += 1;
            continue;
        }
        let start = index;
        while index < output.len() && combining(output[index]) != 0 {
            index += 1;
        }
        // Stable, like CPython's insertion and counting sorts.
        output[start..index].sort_by_key(|&cp| combining(cp));
    }
}

/// The primary composite of `first` followed by `second`, if any.
fn composite(first: u32, second: u32) -> Option<u32> {
    let (mut low, mut high) = (0, COMPOSITIONS.len() / 12);
    while low < high {
        let middle = low + (high - low) / 2;
        let key = (
            u32_at(COMPOSITIONS, middle * 12),
            u32_at(COMPOSITIONS, middle * 12 + 4),
        );
        match key.cmp(&(first, second)) {
            Ordering::Less => low = middle + 1,
            Ordering::Greater => high = middle,
            Ordering::Equal => return Some(u32_at(COMPOSITIONS, middle * 12 + 8)),
        }
    }
    None
}

/// `CPython`'s `nfc_nfkc` over an already decomposed buffer, in place.
fn compose(data: &mut Vec<u32>) {
    let length = data.len();
    let mut output = Vec::with_capacity(length);
    let mut skipped: Vec<usize> = Vec::new();
    let mut index = 0;
    while index < length {
        if let Some(position) = skipped.iter().position(|&skip| skip == index) {
            skipped.swap_remove(position);
            index += 1;
            continue;
        }
        let code = data[index];
        if (L_BASE..L_BASE + L_COUNT).contains(&code)
            && index + 1 < length
            && (V_BASE..V_BASE + V_COUNT).contains(&data[index + 1])
        {
            let mut syllable =
                S_BASE + ((code - L_BASE) * V_COUNT + (data[index + 1] - V_BASE)) * T_COUNT;
            index += 2;
            if index < length && T_BASE < data[index] && data[index] < T_BASE + T_COUNT {
                syllable += data[index] - T_BASE;
                index += 1;
            }
            output.push(syllable);
            continue;
        }
        let mut current = code;
        let mut blocking = 0;
        let mut next = index + 1;
        while next < length {
            let candidate = data[next];
            let class = combining(candidate);
            if blocking != 0 {
                if class == 0 {
                    break;
                }
                if blocking >= class {
                    next += 1;
                    continue;
                }
            }
            if let Some(composed) = composite(current, candidate) {
                current = composed;
                skipped.push(next);
                next += 1;
                continue;
            }
            if class == 0 {
                break;
            }
            blocking = class;
            next += 1;
        }
        output.push(current);
        index += 1;
    }
    *data = output;
}
