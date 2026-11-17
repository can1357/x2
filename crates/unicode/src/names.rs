use std::{cmp::Ordering, fmt, str};

use crate::{tables, trie, u32_at};

const LEADING: [&str; 19] = [
    "G", "GG", "N", "D", "DD", "R", "M", "B", "BB", "S", "SS", "", "J", "JJ", "C", "K", "T", "P",
    "H",
];
const VOWEL: [&str; 21] = [
    "A", "AE", "YA", "YAE", "EO", "E", "YEO", "YE", "O", "WA", "WAE", "OE", "YO", "U", "WEO", "WE",
    "WI", "YU", "EU", "YI", "I",
];
const TRAILING: [&str; 28] = [
    "", "G", "GG", "GS", "N", "NJ", "NH", "D", "L", "LG", "LM", "LB", "LS", "LT", "LP", "LH", "M",
    "B", "BS", "S", "SS", "NG", "J", "C", "K", "T", "P", "H",
];

/// An allocation-free character name, borrowed as ASCII with [`Self::as_str`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Name {
    bytes: [u8; 128],
    length: usize,
}

impl Name {
    const fn empty() -> Self {
        Self {
            bytes: [0; 128],
            length: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let end = self.length + bytes.len();
        self.bytes[self.length..end].copy_from_slice(bytes);
        self.length = end;
    }

    /// Borrow the uppercase canonical name without allocating.
    pub fn as_str(&self) -> &str {
        str::from_utf8(&self.bytes[..self.length]).expect("generated ASCII name")
    }
}

impl fmt::Display for Name {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

fn decoded(index: usize) -> Name {
    let offsets = include_bytes!("tables/name_offsets.bin");
    let data = include_bytes!("tables/names.bin");
    let mut offset = u32_at(offsets, (index / 16) * 4) as usize;
    let mut result = Name::empty();
    for _ in 0..=index % 16 {
        result.length = usize::from(data[offset]);
        let length = usize::from(data[offset + 1]);
        result.push(&data[offset + 2..offset + 2 + length]);
        offset += 2 + length;
    }
    result
}

fn hexadecimal_name(cp: u32, prefix: &str) -> Name {
    let mut result = Name::empty();
    result.push(prefix.as_bytes());
    let count = (32 - cp.leading_zeros()).div_ceil(4).max(4);
    for digit in (0..count).rev() {
        let nibble = ((cp >> (digit * 4)) & 15) as usize;
        result.push(&[b"0123456789ABCDEF"[nibble]]);
    }
    result
}

/// Return `unicodedata.name(chr(cp), None)`, including computed derived names.
pub fn name(cp: u32) -> Option<Name> {
    assert!(cp <= 0x10_FFFF, "code point out of range");
    if (0xAC00..=0xD7A3).contains(&cp) {
        let syllable = (cp - 0xAC00) as usize;
        let mut result = Name::empty();
        result.push(b"HANGUL SYLLABLE ");
        result.push(LEADING[syllable / 588].as_bytes());
        result.push(VOWEL[(syllable % 588) / 28].as_bytes());
        result.push(TRAILING[syllable % 28].as_bytes());
        return Some(result);
    }
    for &(start, end, prefix, emits_name) in tables::ALGORITHMS {
        if (start..=end).contains(&cp) {
            return emits_name.then(|| hexadecimal_name(cp, prefix));
        }
    }
    let id = trie(
        cp,
        include_bytes!("tables/names_index.bin"),
        include_bytes!("tables/names_blocks.bin"),
    );
    if id == 0 { None } else { Some(decoded(id - 1)) }
}

fn compare_name(canonical: &str, input: &str) -> Ordering {
    canonical
        .bytes()
        .cmp(input.bytes().map(|byte| byte.to_ascii_uppercase()))
}

fn strip_prefix<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    let head = input.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &input[prefix.len()..])
}

fn syllable_component(input: &mut &str, components: &[&str]) -> Option<usize> {
    let (index, component) = components
        .iter()
        .enumerate()
        .filter(|(_, component)| strip_prefix(input, component).is_some())
        .max_by_key(|(_, component)| component.len())?;
    *input = &input[component.len()..];
    Some(index)
}

/// Resolve a case-insensitive character name or alias, excluding named sequences.
///
/// This is the lookup accepted by Python's `\N{...}` escape.
pub fn lookup(input: &str) -> Option<u32> {
    resolve(input).map(|(cp, _)| cp)
}

/// Resolve a case-insensitive character name like [`lookup`], but reject aliases.
///
/// This is `unicodedata.ucd_3_2_0.lookup`: Unicode 3.2.0 predates name aliases.
pub fn lookup_canonical(input: &str) -> Option<u32> {
    resolve(input).and_then(|(cp, alias)| (!alias).then_some(cp))
}

/// The code point named by `input`, and whether the name is an alias.
fn resolve(input: &str) -> Option<(u32, bool)> {
    if !input.is_ascii() {
        return None;
    }
    if let Some(mut rest) = strip_prefix(input, "HANGUL SYLLABLE ") {
        let leading = syllable_component(&mut rest, &LEADING)?;
        let vowel = syllable_component(&mut rest, &VOWEL)?;
        let trailing = syllable_component(&mut rest, &TRAILING)?;
        return rest.is_empty().then_some((
            0xAC00 + ((leading * 21 + vowel) * 28 + trailing) as u32,
            false,
        ));
    }
    for &(start, end, prefix, _) in tables::ALGORITHMS {
        if let Some(hex) = strip_prefix(input, prefix) {
            if !(4..=6).contains(&hex.len())
                || hex.starts_with('0')
                || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            let cp = u32::from_str_radix(hex, 16).ok()?;
            if (start..=end).contains(&cp) {
                return Some((cp, false));
            }
        }
    }
    let mut low = 0;
    let mut high = tables::NAME_COUNT;
    while low < high {
        let middle = low + (high - low) / 2;
        match compare_name(decoded(middle).as_str(), input) {
            Ordering::Less => low = middle + 1,
            Ordering::Greater => high = middle,
            Ordering::Equal => {
                let cp = u32_at(include_bytes!("tables/name_codepoints.bin"), middle * 4);
                // The code-point trie names only canonical entries (index + 1).
                let canonical = trie(
                    cp,
                    include_bytes!("tables/names_index.bin"),
                    include_bytes!("tables/names_blocks.bin"),
                ) == middle + 1;
                return Some((cp, !canonical));
            }
        }
    }
    None
}

/// Resolve a named sequence accepted by `unicodedata.lookup`, not by `\N{...}`.
pub fn named_sequence(input: &str) -> Option<&'static [u32]> {
    tables::SEQUENCES
        .binary_search_by(|(canonical, _)| compare_name(canonical, input))
        .ok()
        .map(|index| tables::SEQUENCES[index].1)
}
