//! Pattern analysis, prefix prefilters, and SIMD nibble sieves.
//!
//! Combines ideas from V8 Irregexp's `BoyerMooreLookahead`, JSC YARR's prefix matching,
//! and `pi`'s `scanner-prefix.ts` / `sre/sieve.rs`.

use crate::charset::CharSet;
use crate::charset::CaseFold;
use crate::hir::{Assertion, Atom, Expr, Hir};
use memchr::memmem;

/// Static properties computed once per compiled regex.
#[derive(Clone, Debug)]
pub struct Analysis {
    /// Minimum number of code units any match must consume.
    pub min_len: usize,
    /// Exact code-unit length if every match has the same width.
    pub fixed_len: Option<usize>,
    /// Whether every match must start at offset 0 (`^` without multiline or `\A`).
    pub anchored_start: bool,
    /// Whether the pattern contains any backreference.
    pub has_backref: bool,
    /// Whether the pattern contains any lookaround.
    pub has_lookaround: bool,
    /// Whether the pattern contains any Python `GroupExists` conditional.
    pub has_conditional: bool,
    /// Whether the pattern is pure regular (no backrefs, lookarounds, conditionals, or
    /// possessive/atomic constructs that change regular-language match existence).
    pub is_regular: bool,
    /// Whether the pattern can be matched purely by a DFA for existence / uncaptured find
    /// (regular, no captures needed when finding whole match).
    pub dfa_eligible: bool,
    /// Optional fast prefilter for 1-byte subjects (Latin1 / ASCII UTF-8).
    pub prefilter: Option<Prefilter>,
    /// Mandatory single-byte mask at offset 0 (if every match starts with a byte in this set).
    pub start_bytes: Option<[u64; 4]>,
    /// Whether `start_bytes` lists every character a match can start with: no character
    /// above U+00FF (nor a case variant of one) does, so a wider unit never begins a match.
    pub start_closed: bool,
    /// Mandatory literal needle at a known fixed offset (even mid-pattern, for `memmem` skip).
    pub required_literal: Option<RequiredLiteral>,
    /// The sets of the first characters of every match, position by position (at most
    /// [`PREFIX_MASKS`], each closed: no character above U+00FF is in a match there); empty
    /// when the first position is not decided that way.
    pub prefix_masks: Vec<[u64; 4]>,
    /// Up to three bytes one of which every match consumes, when the start bytes do not
    /// already say so: a one-byte subject without any of them has no match.
    pub required_bytes: Option<RequiredBytes>,
    /// Up to three characters below 256 one of which every match consumes, on subjects of
    /// any width: each set it is chosen from holds every character its atom can match (no
    /// case folding, no class reaching past 255), so a UTF-16, UCS-4 or UTF-8 subject
    /// without any of them has no match either.
    pub required_units: Option<RequiredBytes>,
    /// Every character any atom of the pattern can match is a BMP character outside the
    /// surrogates (folded atoms included: no astral or surrogate code point folds to one).
    /// Over a JS string of astral code points, every match of a pattern that consumes a
    /// character starts and ends on code point boundaries, and its units are those
    /// characters: a search may read the code points themselves (`Input::Ucs4`), its
    /// positions mapped to UTF-16 offsets, in either Unicode mode.
    pub bmp_closed: bool,
    /// Byte-only solver for a capture-free run between single-byte delimiters.
    pub(crate) delimited: Option<Delimited>,
    /// Byte-only solver for a capture-free leading atom followed by a greedy unbounded run
    /// (such as `[,;]\s*` or `:\s+`).
    pub(crate) atom_then_run: Option<AtomThenRun>,
    /// Resolves an inexact prefilter candidate of a capture-free top-level alternation.
    pub(crate) dispatch: Option<ArmDispatch>,
}

/// How [`ArmDispatch::resolve`] settled a candidate start.
pub(crate) enum Resolved {
    /// The whole match starts at the candidate and has this many bytes.
    Match(usize),
    /// No match starts at the candidate.
    Miss,
    /// Only the full engine can decide.
    Engine,
}

/// First-byte dispatch for a capture-free top-level alternation on byte subjects.
///
/// Leftmost-first matching tries the arms in pattern order, and an arm whose first
/// byte class excludes the candidate's byte fails there at once. When every arm that
/// admits that byte is a fixed run of byte classes (as `\n` in `>.*\n|\n`), testing
/// those runs in order decides the match without the engine. A byte that some arm
/// with another shape (a repetition, an assertion, a nullable arm) may begin, at or
/// before the first fixed arm admitting it, goes to the engine.
#[derive(Clone, Debug)]
pub(crate) struct ArmDispatch {
    /// For each first byte, the index of its chain in `chains`, or [`Self::ENGINE`].
    chain_of: Box<[u16; 256]>,
    /// Arms to try in pattern order. An empty chain proves that no match starts there.
    chains: Vec<Box<[u16]>>,
    /// Byte classes of each fixed arm, by arm index; empty for the other arms.
    arms: Vec<Box<[[u64; 4]]>>,
}

impl ArmDispatch {
    const ENGINE: u16 = u16::MAX;
    /// Longest fixed arm considered; longer arms go to the engine.
    const MAX_ARM: usize = 64;

    fn from_expr(root: &Expr) -> Option<Self> {
        let mut unwrapped = root;
        while let Expr::Capture { body, .. } | Expr::Atomic(body) = unwrapped {
            unwrapped = body;
        }
        let Expr::Alt(alternatives) = unwrapped else { return None };
        if alternatives.len() >= usize::from(Self::ENGINE) {
            return None;
        }
        // Arms to try for each first byte; `None` once the engine must decide it.
        let mut tries: Vec<Option<Vec<u16>>> = vec![Some(Vec::new()); 256];
        let mut arms = Vec::with_capacity(alternatives.len());
        for (index, arm) in (0u16..).zip(alternatives) {
            let (masks, complete) = arm_prefix_masks(arm, Self::MAX_ARM);
            let complete = complete && !masks.is_empty() && masks.len() < Self::MAX_ARM;
            for (byte, slot) in tries.iter_mut().enumerate() {
                let Some(list) = slot else { continue };
                match masks.first() {
                    // Nullable, or its first byte is unknown: it may begin anywhere.
                    None => *slot = None,
                    Some(first) if mask_has(first, byte) => {
                        if complete { list.push(index) } else { *slot = None }
                    }
                    Some(_) => {}
                }
            }
            arms.push(if complete { masks.into_boxed_slice() } else { Box::default() });
        }
        let mut chain_of = Box::new([Self::ENGINE; 256]);
        let mut chains: Vec<Box<[u16]>> = Vec::new();
        for (byte, list) in tries.into_iter().enumerate() {
            let Some(list) = list else { continue };
            let index = chains.iter().position(|chain| **chain == *list).unwrap_or_else(|| {
                chains.push(list.into_boxed_slice());
                chains.len() - 1
            });
            chain_of[byte] = u16::try_from(index).ok()?;
        }
        // Without a decided byte the engine handles every candidate anyway.
        chains.iter().any(|chain| !chain.is_empty()).then_some(Self { chain_of, chains, arms })
    }

    /// Settles a candidate start `at < end` of an unanchored search in `bytes[..end]`.
    #[inline]
    pub(crate) fn resolve(&self, bytes: &[u8], at: usize, end: usize) -> Resolved {
        let chain = self.chain_of[usize::from(bytes[at])];
        let Some(chain) = self.chains.get(usize::from(chain)) else { return Resolved::Engine };
        let rest = &bytes[at..end];
        'arms: for &arm in chain {
            let masks = &self.arms[usize::from(arm)];
            if masks.len() > rest.len() {
                continue;
            }
            // Every arm of the chain admits the first byte.
            for (offset, mask) in masks.iter().enumerate().skip(1) {
                if !mask_has(mask, usize::from(rest[offset])) {
                    continue 'arms;
                }
            }
            return Resolved::Match(masks.len());
        }
        Resolved::Miss
    }
}

#[inline]
const fn mask_has(mask: &[u64; 4], byte: usize) -> bool {
    mask[byte >> 6] & (1 << (byte & 63)) != 0
}

/// `open B... B{min,} close` where, on a byte subject, B matches every
/// byte except `close`. Only the very first closing delimiter can end a hit.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Delimited {
    open: u8,
    close: u8,
    min: usize,
}

impl Delimited {
    fn from_expr(expr: &Expr) -> Option<Self> {
        let Expr::Concat(parts) = expr else { return None };
        let [Expr::Atom(open), body @ .., Expr::RepeatAtom { atom, min, max: u32::MAX, .. }, Expr::Atom(close)] =
            parts.as_slice() else { return None };
        let open = u8::try_from(open.single_char(255)?).ok()?;
        let close = u8::try_from(close.single_char(255)?).ok()?;
        let mut mask = [u64::MAX; 4];
        mask[usize::from(close >> 6)] &= !(1u64 << (close & 63));
        if atom.byte_mask() != mask || !body.iter().all(|part| matches!(part, Expr::Atom(a) if a.byte_mask() == mask)) {
            return None;
        }
        Some(Self { open, close, min: body.len().checked_add(*min as usize)? })
    }

    pub(crate) fn visit(self, bytes: &[u8], sticky: bool, mut visit: impl FnMut(usize, usize) -> bool) {
        let mut at = 0;
        while at < bytes.len() {
            if bytes[at] != self.open {
                if sticky { break; }
                let Some(next) = find_near(self.open, &bytes[at + 1..]) else { break };
                at += next + 1;
            }
            let Some(len) = find_near(self.close, &bytes[at + 1..]) else { break };
            let end = at + 1 + len;
            if len >= self.min {
                if !visit(at, end + 1) { return; }
                at = end + 1;
            } else if sticky {
                break;
            } else {
                // Later openers in the same short run leave an even shorter
                // body. When the delimiters coincide, retry this closer as an opener.
                at = end + usize::from(self.open != self.close);
            }
        }
    }
}

/// Byte-only solver for a capture-free single atom followed by a greedy unbounded atom run
/// (such as `[,;]\s*`, `,\s*`, or `:\s+`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct AtomThenRun {
    lead: [u64; 4],
    tail: [u64; 4],
    min_tail: usize,
}

impl AtomThenRun {
    pub(crate) fn from_expr(expr: &Expr) -> Option<Self> {
        let Expr::Concat(items) = expr else { return None };
        let [
            Expr::Atom(lead),
            Expr::RepeatAtom {
                atom: tail,
                min,
                max: u32::MAX,
                greedy: true,
                ..
            },
        ] = items.as_slice()
        else {
            return None;
        };
        Some(Self {
            lead: lead.byte_mask(),
            tail: tail.byte_mask(),
            min_tail: *min as usize,
        })
    }

    pub(crate) fn visit(
        self,
        bytes: &[u8],
        sticky: bool,
        next_lead: impl Fn(&[u8], usize) -> Option<usize>,
        mut visit: impl FnMut(usize, usize) -> bool,
    ) {
        let in_lead = |b: u8| (self.lead[(b >> 6) as usize] >> (b & 63)) & 1 != 0;
        let in_tail = |b: u8| (self.tail[(b >> 6) as usize] >> (b & 63)) & 1 != 0;
        let end = bytes.len();
        let mut pos = 0;
        while pos < end {
            let at = if sticky {
                if !in_lead(bytes[pos]) { break; }
                pos
            } else {
                let Some(mut cand) = next_lead(bytes, pos) else { break };
                while cand < end && !in_lead(bytes[cand]) {
                    cand += 1;
                }
                if cand >= end { break; }
                cand
            };
            let mut to = at + 1;
            while to < end && in_tail(bytes[to]) {
                to += 1;
            }
            if to - (at + 1) >= self.min_tail {
                if !visit(at, to) {
                    return;
                }
                pos = to;
            } else if sticky {
                break;
            } else {
                pos = at + 1;
            }
        }
    }
}

/// The first `byte` in `haystack`. Delimiters are often close together: a short inline
/// scan finds those without the setup of a vector search.
#[inline]
fn find_near(byte: u8, haystack: &[u8]) -> Option<usize> {
    const NEAR: usize = 8;
    let near = &haystack[..haystack.len().min(NEAR)];
    near.iter().position(|&b| b == byte)
        .or_else(|| memchr::memchr(byte, &haystack[near.len()..]).map(|at| at + near.len()))
}

/// Bytes at least one of which every match consumes somewhere (`$` or `\\` in
/// `(?:^|\n)[ \t>]*(?:\$\$|\\\[)`): a one-byte subject in which none occurs after the
/// search start has no match there, which one `memchr` proves before any engine runs.
/// No bytes: no match can consume only units below 256.
#[derive(Clone, Copy, Debug)]
pub struct RequiredBytes {
    bytes: [u8; 3],
    count: u8,
}

impl RequiredBytes {
    /// Whether `units` (UTF-16 units or code points) hold none of the characters, so no match
    /// lies in them. Blocks of units are tested whole, which the compiler vectorizes.
    #[must_use]
    pub fn absent_in<T: CodeUnit>(&self, units: &[T]) -> bool {
        let [a, b, c] = self.bytes;
        let (b, c) = match self.count {
            0 => return true,
            1 => (a, a),
            2 => (b, b),
            _ => (b, c),
        };
        find_units3(units, [a, b, c]).is_none()
    }

    /// Whether every required character is ASCII: a UTF-8 subject holds it only as that byte.
    #[must_use]
    pub fn ascii(&self) -> bool {
        self.bytes[..usize::from(self.count)].is_ascii()
    }

    /// Whether `haystack` holds none of the bytes, so no match lies in it.
    #[inline]
    #[must_use]
    pub fn absent(&self, haystack: &[u8]) -> bool {
        let [a, b, c] = self.bytes;
        match self.count {
            0 => true,
            1 => memchr::memchr(a, haystack).is_none(),
            2 => memchr::memchr2(a, b, haystack).is_none(),
            _ => memchr::memchr3(a, b, c, haystack).is_none(),
        }
    }
}

/// The byte set (a mask of units below 256) one member of which every match of `expr`
/// consumes; `None` when no such set is known (an arm or a repetition that may consume
/// nothing, or only through a lookaround, backreference or assertion). Of a sequence's
/// candidate sets the rarest small one ([`required_rank`]).
///
/// `closed` takes only sets that hold every character their atom matches, so the set
/// stays required on subjects of any width: an exact character below 256, or a plain class
/// within 0..=255 (a folded atom or a wider class contributes nothing).
fn required_set(expr: &Expr, closed: bool) -> Option<[u64; 4]> {
    match expr {
        Expr::Fail => Some([0; 4]),
        Expr::Atom(atom) | Expr::RepeatAtom { atom, min: 1.., .. } => {
            (!closed || closed_atom(atom)).then(|| atom.byte_mask())
        }
        Expr::Literal(points) => points.iter().filter_map(|&point| {
            let mut mask = [0u64; 4];
            match u8::try_from(point) {
                Ok(byte) => mask[usize::from(byte >> 6)] |= 1 << (byte & 63),
                // A wide character: never in a one-byte subject; no set on a wider one.
                Err(_) if closed => return None,
                Err(_) => {}
            }
            Some(mask)
        }).min_by_key(required_rank),
        Expr::Concat(items) => items.iter().filter_map(|item| required_set(item, closed)).min_by_key(required_rank),
        Expr::Alt(arms) => {
            let mut union = [0u64; 4];
            for arm in arms {
                let set = required_set(arm, closed)?;
                for (word, part) in union.iter_mut().zip(set) {
                    *word |= part;
                }
            }
            Some(union)
        }
        Expr::Capture { body, .. } | Expr::Atomic(body) | Expr::Repeat { body, min: 1.., .. } => {
            required_set(body, closed)
        }
        _ => None,
    }
}

/// Whether every character `atom` matches is below 256, without case folding: its byte mask
/// is then all it matches in a subject of any width.
fn closed_atom(atom: &Atom) -> bool {
    match atom {
        Atom::Char(point) => *point < 256,
        Atom::Class { set, negated: false, fold: CaseFold::None } => !set.has_non_latin1(),
        _ => false,
    }
}

/// How costly a required set is to scan for: sets of more than three bytes (no `memchr`) last,
/// then by the summed frequency rank of their bytes in typical text.
fn required_rank(mask: &[u64; 4]) -> u32 {
    let count: u32 = mask.iter().map(|word| word.count_ones()).sum();
    if count > 3 {
        return u32::MAX - 1024 + count.min(1023);
    }
    (0..=255u8)
        .filter(|&byte| mask[usize::from(byte >> 6)] >> (byte & 63) & 1 != 0)
        .map(byte_rank)
        .sum()
}

/// A rough frequency of `byte` in text and source: spaces and letters common, newlines and
/// everyday punctuation less so, markup punctuation and control bytes rare.
const fn byte_rank(byte: u8) -> u32 {
    match byte {
        b' ' => 255,
        b'a'..=b'z' | b'A'..=b'Z' => 200,
        b'0'..=b'9' => 150,
        b'\n' => 120,
        b'\t' | b'\r' => 80,
        b'.' | b',' | b'-' | b':' | b'\'' | b'"' | b'(' | b')' | b'/' | b'_' | b'=' | b';' => 60,
        0x80.. => 30,
        b'!'..=b'~' => 20,
        _ => 10,
    }
}

/// A UTF-16 unit or a code point: a plain integer whose bytes can be searched directly.
pub trait CodeUnit: Copy + PartialEq + From<u8> {}
impl CodeUnit for u16 {}
impl CodeUnit for u32 {}

/// The first index in `units` (UTF-16 units or code points) holding one of the bytes
/// `members` (repeat one to fill the slots). The units' bytes are searched by `memchr`; a hit
/// counts when it is a unit's low byte and the unit's other bytes are zero. A zero member
/// would hit inside most units, and text whose wide characters keep holding a member byte
/// (a CJK run) would restart the search at each, so those are tested in blocks of units.
#[must_use]
pub fn find_units3<T: CodeUnit>(units: &[T], [a, b, c]: [u8; 3]) -> Option<usize> {
    /// Misses tolerated before the rest is tested in blocks.
    const MISSES: u32 = 16;
    let hit = |unit: T| (unit == T::from(a)) | (unit == T::from(b)) | (unit == T::from(c));
    let blocks = |from: usize| {
        let mut done = from;
        for block in units[from..].chunks(32) {
            if block.iter().fold(false, |any, &unit| any | hit(unit)) {
                return block.iter().position(|&unit| hit(unit)).map(|at| done + at);
            }
            done += block.len();
        }
        None
    };
    if a == 0 || b == 0 || c == 0 {
        return blocks(0);
    }
    let size = size_of::<T>();
    let bytes = unit_bytes(units);
    let low = if cfg!(target_endian = "little") { 0 } else { size - 1 };
    let (mut from, mut misses) = (0, 0);
    loop {
        let rest = &bytes[from..];
        let at = from + if a == b && b == c {
            memchr::memchr(a, rest)
        } else if a == c || b == c {
            memchr::memchr2(a, b, rest)
        } else if a == b {
            memchr::memchr2(a, c, rest)
        } else {
            memchr::memchr3(a, b, c, rest)
        }?;
        if at % size == low && hit(units[at / size]) {
            return Some(at / size);
        }
        misses += 1;
        if misses == MISSES {
            return blocks(at / size);
        }
        from = at + 1;
    }
}

/// The bytes of `units` in memory order.
fn unit_bytes<T: CodeUnit>(units: &[T]) -> &[u8] {
    // SAFETY: `CodeUnit` types are integers without padding, so every byte is initialized.
    unsafe { core::slice::from_raw_parts(units.as_ptr().cast::<u8>(), size_of_val(units)) }
}

/// [`Analysis::required_literal`] of two or more bytes encoded as UTF-16 units and as code
/// points, to search a wider subject's memory for it with `memmem`.
#[derive(Clone, Debug)]
pub struct WideLiteral {
    units: memmem::Finder<'static>,
    points: memmem::Finder<'static>,
}

impl WideLiteral {
    pub(crate) fn new(literal: &[u8]) -> Self {
        let units: Vec<u8> = literal.iter().flat_map(|&byte| u16::from(byte).to_ne_bytes()).collect();
        let points: Vec<u8> = literal.iter().flat_map(|&byte| u32::from(byte).to_ne_bytes()).collect();
        Self {
            units: memmem::Finder::new(&units).into_owned(),
            points: memmem::Finder::new(&points).into_owned(),
        }
    }

    /// The first index in `units` (UTF-16 units or code points) where the literal occurs.
    #[must_use]
    pub fn find<T: CodeUnit>(&self, units: &[T]) -> Option<usize> {
        let size = size_of::<T>();
        let finder = if size == 2 { &self.units } else { &self.points };
        let bytes = unit_bytes(units);
        let mut from = 0;
        loop {
            let at = from + finder.find(&bytes[from..])?;
            // A hit straddling two units is not the literal; one may still start a byte later.
            if at % size == 0 {
                return Some(at / size);
            }
            from = at + 1;
        }
    }
}

/// [`RequiredBytes`] of `expr` when its set has at most three bytes and some byte outside it
/// may start a match (else the start-byte scan already proves the same absence).
fn required_bytes(expr: &Expr, start_bytes: Option<[u64; 4]>) -> Option<RequiredBytes> {
    let set = required_set(expr, false)?;
    if start_bytes.is_some_and(|start| start.iter().zip(set).all(|(start, word)| start & !word == 0)) {
        return None;
    }
    byte_set(&set)
}

/// The members of `set` as [`RequiredBytes`], when it has at most three.
fn byte_set(set: &[u64; 4]) -> Option<RequiredBytes> {
    let mut bytes = [0u8; 3];
    let mut count = 0;
    for byte in 0..=255u8 {
        if set[usize::from(byte >> 6)] >> (byte & 63) & 1 != 0 {
            *bytes.get_mut(count)? = byte;
            count += 1;
        }
    }
    Some(RequiredBytes { bytes, count: count as u8 })
}

/// A mandatory literal substring at a fixed offset from the start of a match.
#[derive(Clone, Debug)]
pub struct RequiredLiteral {
    /// Byte sequence that must appear at `match_start + offset` (for 1-byte inputs).
    pub bytes: Vec<u8>,
    /// Code-unit offset from the match start.
    pub offset: usize,
    /// Whether matching this literal alone (at `offset == 0`) proves the whole match
    /// (no captures, no trailing assertions or atoms).
    pub exact: bool,
}

/// Fast 1-byte prefilter used before invoking the JIT / DFA / backtracker at each start.
#[derive(Clone, Debug)]
pub enum Prefilter {
    /// Exact single byte at match start (`memchr`).
    SingleByte {
        /// The byte to search for.
        byte: u8,
        /// If true, finding this byte IS the complete match of width 1.
        exact: bool,
    },
    /// Exact literal bytes at `match_start + offset` (2+ bytes; uses `memchr` + verify or Boyer-Moore).
    Literal {
        /// Literal byte sequence.
        bytes: Vec<u8>,
        /// Offset from match start.
        offset: usize,
        /// If true (`offset == 0`), finding `bytes` IS the complete match.
        exact: bool,
        /// The `memmem` searcher of `bytes`, built once: building one costs more than
        /// searching a line of text.
        finder: memchr::memmem::Finder<'static>,
    },
    /// Two or three possible starting bytes (`memchr2` / `memchr3`).
    Bytes23 {
        /// Up to 3 possible first bytes.
        bytes: [u8; 3],
        /// Number of valid entries in `bytes` (2 or 3).
        count: u8,
        /// If true, finding one of these bytes IS the complete match of width 1.
        exact: bool,
    },
    /// Fixed-width multi-alternative prefix with SIMD nibble sieve + Shift-And confirmation.
    ///
    /// Handles alternation benchmarks like `agggtaaa|tttaccct`, `[cgt]gggtaaa|tttaccc[acg]`,
    /// `aND|caN|Ha[DS]|WaS`, etc. at multi-GB/s throughput.
    Teddy {
        /// SIMD nibble sieve filtering 16 candidate starts per vector step.
        sieve: Option<NibbleSieve>,
        /// Shift-And bitmasks per byte: bit `arm * width + offset` is set if `byte` matches.
        mask: Box<[u64; 256]>,
        /// Bitmask with bit 0 of each arm lane set.
        first: u64,
        /// Bitmask with the final bit of each arm lane set.
        last: u64,
        /// Common prefix width across all arms (1..=64).
        width: usize,
        /// If true, completing any arm IS the entire match of `width` bytes (no captures).
        exact: bool,
    },
    /// Single-byte character class set with optional SIMD nibble sieve.
    ByteSet {
        /// 256-bit membership mask.
        mask: [u64; 4],
        /// Optional SIMD nibble sieve when selective enough.
        sieve: Option<NibbleSieve>,
        /// If true, matching this single byte IS the complete match of width 1.
        exact: bool,
    },
}

/// 16-byte SIMD nibble lookup sieve (SSSE3 `pshufb` / `AArch64` NEON `vqtbl1q_u8`).
///
/// Up to 4 prefix byte offsets are tested per 16-byte block; each offset uses two 16-byte
/// nibble LUTs mapping low/high nibbles to an 8-bit bucket mask of viable arms.
#[derive(Clone, Debug)]
pub struct NibbleSieve {
    /// Per-offset nibble tests.
    tests: [SieveTest; 4],
    /// Number of active tests (`1..=4`).
    count: usize,
    /// All test offsets lie in `0..width`, fixed at construction.
    width: usize,
    /// Whether the CPU has AVX2, so the scan can test 32 starts per step.
    #[cfg(target_arch = "x86_64")]
    wide: bool,
}

/// One offset test of a [`NibbleSieve`].
#[derive(Clone, Copy, Debug)]
struct SieveTest {
    /// Byte offset from candidate match start.
    pub offset: usize,
    /// Bucket bitmask for each low nibble `0..16`.
    pub low: [u8; 16],
    /// Bucket bitmask for each high nibble `0..16`.
    pub high: [u8; 16],
}

const SIEVE_BLOCK: usize = 16;
const SIEVE_MAX_TESTS: usize = 4;
const SIEVE_LEAD: usize = 16;
const SIEVE_BITS: u32 = if cfg!(target_arch = "aarch64") { 4 } else { 1 };

impl NibbleSieve {
    /// Builds a SIMD nibble sieve for `arms` alternatives of `width` bytes each.
    /// `lanes(b)` returns a bitmask where bit `arm * width + offset` is set iff byte `b`
    /// is accepted at `offset` in `arm`. Returns `None` if no SIMD nibble lookup is
    /// available on this CPU or if the sieve is not selective enough to pay off.
    pub fn build(arms: usize, width: usize, lanes: impl Fn(u8) -> u64) -> Option<Self> {
        #[cfg(target_arch = "x86_64")]
        let has_simd = std::arch::is_x86_feature_detected!("ssse3");
        #[cfg(target_arch = "aarch64")]
        let has_simd = std::arch::is_aarch64_feature_detected!("neon");
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        let has_simd = false;
        if !has_simd || arms == 0 || width == 0 || arms > 64 / width {
            return None;
        }
        let mut low = [0u16; 64];
        let mut high = [0u16; 64];
        for byte in 0..=u8::MAX {
            let mut bits = lanes(byte);
            while bits != 0 {
                let unit = bits.trailing_zeros() as usize;
                low[unit] |= 1 << (byte & 15);
                high[unit] |= 1 << (byte >> 4);
                bits &= bits - 1;
            }
        }
        let passing = |unit: usize| u64::from(low[unit].count_ones() * high[unit].count_ones());
        let mut sieve = Self {
            tests: [SieveTest {
                offset: 0,
                low: [0; 16],
                high: [0; 16],
            }; SIEVE_MAX_TESTS],
            count: 0,
            width,
            #[cfg(target_arch = "x86_64")]
            wide: std::arch::is_x86_feature_detected!("avx2"),
        };
        let mut tuples = [1u64; 64];
        while sieve.count < SIEVE_MAX_TESTS.min(width) {
            let chosen = &sieve.tests[..sieve.count];
            let cost = |offset: &usize| -> u64 {
                (0..arms)
                    .map(|arm| tuples[arm] * passing(arm * width + offset))
                    .sum()
            };
            let offset = (0..width)
                .filter(|&offset| chosen.iter().all(|t| t.offset != offset))
                .min_by_key(cost)?;
            if cost(&offset) == tuples[..arms].iter().sum::<u64>() * 256 {
                break;
            }
            let test = &mut sieve.tests[sieve.count];
            test.offset = offset;
            for (arm, tuple) in tuples.iter_mut().enumerate().take(arms) {
                let unit = arm * width + offset;
                let bucket = 1u8 << (arm % 8);
                for nibble in 0..16 {
                    if (low[unit] >> nibble) & 1 != 0 {
                        test.low[nibble] |= bucket;
                    }
                    if (high[unit] >> nibble) & 1 != 0 {
                        test.high[nibble] |= bucket;
                    }
                }
                *tuple *= passing(unit);
            }
            sieve.count += 1;
        }
        if sieve.count == 0 {
            return None;
        }
        let candidates = tuples[..arms].iter().sum::<u64>() * SIEVE_BLOCK as u64;
        (candidates <= 256u64.pow(sieve.count as u32)).then_some(sieve)
    }

    /// Advances `*at` past 16-byte blocks containing no candidate prefix starts; returns the
    /// byte span covering candidates in the first non-empty block.
    #[inline]
    pub fn next_span(
        &self,
        haystack: &[u8],
        at: &mut usize,
    ) -> Option<core::ops::Range<usize>> {
        let (block, found) = self.next_block(haystack, at)?;
        let first = (found.trailing_zeros() / SIEVE_BITS) as usize;
        let last = (found.ilog2() / SIEVE_BITS) as usize;
        Some(block + first..block + last + self.width)
    }

    /// As [`Self::next_span`], but returns the first non-empty block's start and its
    /// candidate bits: start `block + i` passed every test iff bits
    /// `i * SIEVE_BITS..(i + 1) * SIEVE_BITS` are set.
    #[inline]
    fn next_block(&self, haystack: &[u8], at: &mut usize) -> Option<(usize, u64)> {
        // Dispatch on the fixed number of tests once per scan, not once per block.
        // SAFETY: `build` verified the target feature and initialized count tests.
        unsafe {
            #[cfg(target_arch = "x86_64")]
            if self.wide {
                return match self.count {
                    1 => self.advance_wide::<1>(haystack, at),
                    2 => self.advance_wide::<2>(haystack, at),
                    3 => self.advance_wide::<3>(haystack, at),
                    4 => self.advance_wide::<4>(haystack, at),
                    _ => unreachable!("invalid sieve test count"),
                };
            }
            match self.count {
                1 => self.advance::<1>(haystack, at),
                2 => self.advance::<2>(haystack, at),
                3 => self.advance::<3>(haystack, at),
                4 => self.advance::<4>(haystack, at),
                _ => unreachable!("invalid sieve test count"),
            }
        }
    }

    #[cfg_attr(target_arch = "x86_64", target_feature(enable = "ssse3"))]
    #[cfg_attr(target_arch = "aarch64", target_feature(enable = "neon"))]
    unsafe fn advance<const N: usize>(&self, haystack: &[u8], at: &mut usize) -> Option<(usize, u64)> {
        let last_block = haystack.len().checked_sub(SIEVE_BLOCK + self.width - 1)?;
        let mut block = *at;
        while block <= last_block {
            // SAFETY: each test loads 16 bytes at an offset < width, and the
            // checked block end covers all those reads. `build` bounded width by 64.
            let found = unsafe { self.candidates::<N>(haystack.as_ptr().add(block)) };
            if found != 0 {
                *at = block + SIEVE_BLOCK;
                return Some((block, found));
            }
            block += SIEVE_BLOCK;
        }
        *at = block;
        None
    }

    /// [`Self::advance`] over 32-byte AVX2 blocks, then at most one 16-byte block.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn advance_wide<const N: usize>(&self, haystack: &[u8], at: &mut usize) -> Option<(usize, u64)> {
        use core::arch::x86_64::{
            __m256i, _mm_loadu_si128, _mm256_and_si256, _mm256_broadcastsi128_si256,
            _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_set1_epi8,
            _mm256_setzero_si256, _mm256_shuffle_epi8, _mm256_srli_epi16,
        };
        const WIDE: usize = 2 * SIEVE_BLOCK;
        if let Some(last_block) = haystack.len().checked_sub(WIDE + self.width - 1) {
            let tests = &self.tests[..N];
            // SAFETY: the tables are 16 bytes each; AVX2 is enabled for this function.
            let table = |lut: &[u8; 16]| unsafe { _mm256_broadcastsi128_si256(_mm_loadu_si128(lut.as_ptr().cast())) };
            let low: [__m256i; N] = core::array::from_fn(|i| table(&tests[i].low));
            let high: [__m256i; N] = core::array::from_fn(|i| table(&tests[i].high));
            let nibble = _mm256_set1_epi8(0x0f);
            let mut block = *at;
            while block <= last_block {
                let mut live = _mm256_set1_epi8(-1);
                for (i, test) in tests.iter().enumerate() {
                    // SAFETY: `block <= last_block` keeps 32 bytes at every offset < width
                    // inside the haystack.
                    let bytes = unsafe { _mm256_loadu_si256(haystack.as_ptr().add(block + test.offset).cast()) };
                    let lo = _mm256_shuffle_epi8(low[i], _mm256_and_si256(bytes, nibble));
                    let hi = _mm256_shuffle_epi8(high[i], _mm256_and_si256(_mm256_srli_epi16::<4>(bytes), nibble));
                    live = _mm256_and_si256(live, _mm256_and_si256(lo, hi));
                }
                let dead = _mm256_movemask_epi8(_mm256_cmpeq_epi8(live, _mm256_setzero_si256()));
                let found = u64::from(!dead.cast_unsigned());
                if found != 0 {
                    *at = block + WIDE;
                    return Some((block, found));
                }
                block += WIDE;
            }
            *at = block;
        }
        // SAFETY: AVX2 implies the SSSE3 the narrow scan needs.
        unsafe { self.advance::<N>(haystack, at) }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "ssse3")]
    unsafe fn candidates<const N: usize>(&self, block: *const u8) -> u64 {
        use core::arch::x86_64::{
            _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8,
            _mm_setzero_si128, _mm_shuffle_epi8, _mm_srli_epi16,
        };
        // SAFETY: caller passes at least 16 bytes at every test offset.
        let load = |block: &[u8; 16]| unsafe { _mm_loadu_si128(block.as_ptr().cast()) };
        let nibble = _mm_set1_epi8(0x0f);
        let mut live = _mm_set1_epi8(-1);
        for test in &self.tests[..N] {
            // SAFETY: advance bounds the entire block plus all tested offsets.
            let bytes = unsafe { _mm_loadu_si128(block.add(test.offset).cast()) };
            let low = _mm_shuffle_epi8(load(&test.low), _mm_and_si128(bytes, nibble));
            let high = _mm_shuffle_epi8(
                load(&test.high),
                _mm_and_si128(_mm_srli_epi16::<4>(bytes), nibble),
            );
            live = _mm_and_si128(live, _mm_and_si128(low, high));
        }
        let dead = _mm_movemask_epi8(_mm_cmpeq_epi8(live, _mm_setzero_si128()));
        u64::from(!dead.cast_unsigned() & 0xffff)
    }

    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    unsafe fn candidates<const N: usize>(&self, block: *const u8) -> u64 {
        use core::arch::aarch64::{
            vandq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vqtbl1q_u8, vreinterpret_u64_u8,
            vreinterpretq_u16_u8, vshrn_n_u16, vshrq_n_u8, vtstq_u8,
        };
        // SAFETY: caller passes at least 16 bytes at every test offset.
        let load = |block: &[u8; 16]| unsafe { vld1q_u8(block.as_ptr()) };
        let mut live = vdupq_n_u8(u8::MAX);
        for test in &self.tests[..N] {
            // SAFETY: advance bounds the entire block plus all tested offsets.
            let bytes = unsafe { vld1q_u8(block.add(test.offset)) };
            let low = vqtbl1q_u8(load(&test.low), vandq_u8(bytes, vdupq_n_u8(0x0f)));
            let high = vqtbl1q_u8(load(&test.high), vshrq_n_u8::<4>(bytes));
            live = vandq_u8(live, vandq_u8(low, high));
        }
        vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(
            vtstq_u8(live, live),
        ))))
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    unsafe fn candidates<const N: usize>(&self, _block: *const u8) -> u64 {
        unreachable!("sieve is not constructed without SIMD support")
    }
}

/// Haystacks shorter than this are searched by a plain loop: the setup of a `memmem`
/// searcher (and even a `memchr` call per candidate) dominates a search of a short string.
const SHORT_HAYSTACK: usize = 64;

/// The first offset of `byte` in a short `bytes` slice, checking eight bytes at a time in
/// a `u64` register so short literal prefilters do not pay per-byte scalar loop overhead.
#[inline]
fn find_byte_short(byte: u8, bytes: &[u8]) -> Option<usize> {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    const HIGH: u64 = u64::from_ne_bytes([0x80; 8]);
    let pattern = ONES * u64::from(byte);
    let (words, tail) = bytes.as_chunks::<8>();
    for (index, word) in words.iter().enumerate() {
        let x = u64::from_le_bytes(*word) ^ pattern;
        // The lowest flagged byte is a zero byte; a borrow can only flag bytes above one.
        let zeros = x.wrapping_sub(ONES) & !x & HIGH;
        if zeros != 0 {
            return Some(index * 8 + (zeros.trailing_zeros() as usize >> 3));
        }
    }
    tail.iter().position(|&b| b == byte).map(|at| words.len() * 8 + at)
}

/// The first position of `needle` (searched by `finder` when long) in `haystack`.
fn find_literal(haystack: &[u8], needle: &[u8], finder: &memchr::memmem::Finder<'_>) -> Option<usize> {
    let Some((&first, rest)) = needle.split_first() else {
        return Some(0);
    };
    if haystack.len() >= SHORT_HAYSTACK {
        return finder.find(haystack);
    }
    let last = haystack.len().checked_sub(needle.len())?;
    let mut pos = 0;
    while pos <= last {
        let off = find_byte_short(first, &haystack[pos..=last])?;
        let at = pos + off;
        if haystack[at + 1..at + needle.len()] == *rest {
            return Some(at);
        }
        pos = at + 1;
    }
    None
}

impl Prefilter {
    /// A [`Self::Literal`] of `bytes` at `offset`, its searcher built.
    #[must_use]
    pub fn literal(bytes: Vec<u8>, offset: usize, exact: bool) -> Self {
        let finder = memchr::memmem::Finder::new(&bytes).into_owned();
        Self::Literal { bytes, offset, exact, finder }
    }

    /// Finds the earliest candidate match start at or after `start` within `haystack[..end]`.
    /// Returns `Some((candidate_start, Some(exact_width)))` if the prefilter proved a complete
    /// match with no captures, `Some((candidate_start, None))` if the full engine must verify
    /// starting at `candidate_start`, or `None` if no match can exist in `[start, end)`.
    #[inline]
    pub fn find(
        &self,
        haystack: &[u8],
        start: usize,
        end: usize,
    ) -> Option<(usize, Option<usize>)> {
        if start >= end {
            return None;
        }
        let slice = &haystack[start..end];
        match self {
            Self::SingleByte { byte, exact } => {
                let off = memchr::memchr(*byte, slice)?;
                Some((start + off, exact.then_some(1)))
            }
            Self::Literal {
                bytes,
                offset,
                exact,
                finder,
            } => {
                let search_from = start.checked_add(*offset)?;
                if search_from + bytes.len() > end {
                    return None;
                }
                let off = find_literal(&haystack[search_from..end], bytes, finder)?;
                Some((start + off, exact.then_some(bytes.len())))
            }
            Self::Bytes23 {
                bytes,
                count,
                exact,
            } => {
                let off = if *count == 2 {
                    memchr::memchr2(bytes[0], bytes[1], slice)?
                } else {
                    memchr::memchr3(bytes[0], bytes[1], bytes[2], slice)?
                };
                Some((start + off, exact.then_some(1)))
            }
            Self::ByteSet { mask, sieve, exact } => {
                let off = scan_byteset(slice, mask, sieve.as_ref())?;
                Some((start + off, exact.then_some(1)))
            }
            Self::Teddy {
                sieve,
                mask,
                first,
                last,
                width,
                exact,
            } => {
                if slice.len() < *width {
                    return None;
                }
                let off = scan_teddy(slice, sieve.as_ref(), mask, *first, *last, *width)?;
                Some((start + off, exact.then_some(*width)))
            }
        }
    }

    /// Visit non-overlapping matches of a proven whole-match filter until `visit` returns
    /// `false`. Keep the scanner across matches instead of restarting SIMD setup and its
    /// scalar lead.
    pub(crate) fn for_each_exact(&self, bytes: &[u8], mut visit: impl FnMut(usize, usize) -> bool) {
        debug_assert!(self.is_exact());
        match self {
            Self::SingleByte { byte, .. } => {
                for at in memchr::memchr_iter(*byte, bytes) {
                    if !visit(at, at + 1) { return; }
                }
            }
            Self::Bytes23 { bytes: set, count: 2, .. } => {
                for at in memchr::memchr2_iter(set[0], set[1], bytes) {
                    if !visit(at, at + 1) { return; }
                }
            }
            Self::Bytes23 { bytes: set, .. } => {
                for at in memchr::memchr3_iter(set[0], set[1], set[2], bytes) {
                    if !visit(at, at + 1) { return; }
                }
            }
            Self::Literal { bytes: needle, offset, finder, .. } => {
                debug_assert_eq!(*offset, 0);
                if bytes.len() >= SHORT_HAYSTACK {
                    for at in finder.find_iter(bytes) {
                        if !visit(at, at + needle.len()) { return; }
                    }
                } else {
                    // A short subject: the SWAR loop, without the searcher's setup.
                    let mut from = 0;
                    while let Some(off) = find_literal(&bytes[from..], needle, finder) {
                        if !visit(from + off, from + off + needle.len()) { return; }
                        from += off + needle.len().max(1);
                        if from > bytes.len() { break; }
                    }
                }
            }
            Self::Teddy { sieve, mask, first, last, width, .. } => {
                let mut next = 0;
                let mut block = 0;
                if let Some(sieve) = sieve {
                    // Every arm is `width` bytes long, so each start the sieve passes is
                    // confirmed from that start alone, without re-reading the bytes between
                    // candidates. The block reads cover `start + width` for every start.
                    let lane = u64::MAX >> (u64::BITS - SIEVE_BITS);
                    while let Some((base, mut found)) = sieve.next_block(bytes, &mut block) {
                        while found != 0 {
                            // A start's bits are all set or all clear, so the lowest set
                            // bit begins its lane.
                            let bit = found.trailing_zeros();
                            found &= !(lane << bit);
                            let at = base + (bit / SIEVE_BITS) as usize;
                            if at < next {
                                continue;
                            }
                            let window = &bytes[at..at + *width];
                            let mut active = *first & mask[usize::from(window[0])];
                            for &byte in &window[1..] {
                                if active == 0 {
                                    break;
                                }
                                active = (active << 1) & mask[usize::from(byte)];
                            }
                            if active & *last != 0 {
                                next = at + *width;
                                if !visit(at, next) { return; }
                            }
                        }
                    }
                }
                // Shift-And from the first start the sieve has not examined.
                let start = block.max(next);
                let mut active = 0;
                for (i, &byte) in bytes.get(start..).unwrap_or_default().iter().enumerate() {
                    active = ((active << 1) | *first) & mask[usize::from(byte)];
                    if active & *last != 0 {
                        if !visit(start + i + 1 - *width, start + i + 1) { return; }
                        active = 0;
                    }
                }
            }
            Self::ByteSet { mask, sieve, .. } => {
                if sieve.is_none() || bytes.len() <= SHORT_HAYSTACK {
                    for (at, &b) in bytes.iter().enumerate() {
                        if (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0
                            && !visit(at, at + 1)
                        {
                            return;
                        }
                    }
                } else {
                    let mut next = 0;
                    while let Some((at, _)) = self.find(bytes, next, bytes.len()) {
                        next = at + 1;
                        if !visit(at, next) { return; }
                    }
                }
            }
        }
    }

    /// Whether this prefilter is an exact whole-match solver (only valid on 1-byte inputs).
    #[inline]
    pub const fn is_exact(&self) -> bool {
        match self {
            Self::SingleByte { exact, .. }
            | Self::Literal { exact, .. }
            | Self::Bytes23 { exact, .. }
            | Self::ByteSet { exact, .. }
            | Self::Teddy { exact, .. } => *exact,
        }
    }
}

#[inline]
fn scan_byteset(window: &[u8], mask: &[u64; 4], sieve: Option<&NibbleSieve>) -> Option<usize> {
    let mut done = 0;
    if let Some(sieve) = sieve {
        done = window.len().min(SIEVE_LEAD);
        if let Some(pos) = window[..done]
            .iter()
            .position(|&b| (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0)
        {
            return Some(pos);
        }
        let mut at = done;
        while let Some(span) = sieve.next_span(window, &mut at) {
            if let Some(pos) = window[span.clone()]
                .iter()
                .position(|&b| (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0)
            {
                return Some(span.start + pos);
            }
            done = span.end;
        }
        if done < at {
            done = at;
        }
    }
    let pos = window[done..]
        .iter()
        .position(|&b| (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0)?;
    Some(done + pos)
}

#[inline]
fn shift_and_resume(
    active: &mut u64,
    bytes: &[u8],
    mask: &[u64; 256],
    first: u64,
    last: u64,
) -> Option<usize> {
    let mut state = *active;
    for (idx, &b) in bytes.iter().enumerate() {
        state = ((state << 1) | first) & mask[usize::from(b)];
        if state & last != 0 {
            *active = state;
            return Some(idx);
        }
    }
    *active = state;
    None
}

#[inline]
fn scan_teddy(
    window: &[u8],
    sieve: Option<&NibbleSieve>,
    mask: &[u64; 256],
    first: u64,
    last: u64,
    width: usize,
) -> Option<usize> {
    let mut done = 0;
    let mut active = 0u64;
    if let Some(sieve) = sieve {
        done = window.len().min(SIEVE_LEAD + width - 1);
        if let Some(pos) = shift_and_resume(&mut active, &window[..done], mask, first, last) {
            return Some(pos + 1 - width);
        }
        let mut at = (done + 1).saturating_sub(width);
        while let Some(span) = sieve.next_span(window, &mut at) {
            if done < span.start {
                done = span.start;
                active = 0;
            }
            if let Some(pos) =
                shift_and_resume(&mut active, &window[done..span.end], mask, first, last)
            {
                return Some(done + pos + 1 - width);
            }
            done = span.end;
        }
        if done < at {
            done = at;
            active = 0;
        }
    }
    let pos = shift_and_resume(&mut active, &window[done..], mask, first, last)?;
    Some(done + pos + 1 - width)
}

/// Computes static properties and prefilters for `hir`.
pub fn analyze(hir: &Hir) -> Analysis {
    let min_len = compute_min_len(&hir.root);
    let fixed_len = compute_fixed_len(&hir.root);
    let anchored_start = is_anchored_start(&hir.root);
    let mut flags = FeatureFlags::default();
    scan_features(&hir.root, &mut flags);
    let is_regular =
        !flags.has_backref && !flags.has_lookaround && !flags.has_conditional && !flags.has_atomic;
    let dfa_eligible = is_regular && !flags.has_large_repeat;
    let (start_bytes, start_closed) = compute_start_bytes(&hir.root);
    let required_literal = extract_required_literal(&hir.root, hir.captures == 0);
    let required_bytes = required_bytes(&hir.root, start_bytes);
    let required_units = required_set(&hir.root, true).and_then(|set| byte_set(&set));
    let prefilter = if anchored_start {
        None
    } else {
        extract_prefilter(
            &hir.root,
            hir.captures == 0,
            required_literal.as_ref(),
            start_bytes,
        )
    };
    Analysis {
        min_len,
        fixed_len,
        anchored_start,
        has_backref: flags.has_backref,
        has_lookaround: flags.has_lookaround,
        has_conditional: flags.has_conditional,
        is_regular,
        dfa_eligible,
        start_bytes,
        start_closed,
        delimited: if hir.captures == 0 { Delimited::from_expr(&hir.root) } else { None },
        atom_then_run: if hir.captures == 0 { AtomThenRun::from_expr(&hir.root) } else { None },
        dispatch: prefilter
            .as_ref()
            .filter(|filter| hir.captures == 0 && !filter.is_exact())
            .and_then(|_| ArmDispatch::from_expr(&hir.root)),
        prefilter,
        prefix_masks: closed_prefix(&hir.root, PREFIX_MASKS),
        required_literal,
        required_bytes,
        required_units,
        bmp_closed: bmp_closed(&hir.root),
    }
}

/// [`Analysis::bmp_closed`] of `expr`.
fn bmp_closed(expr: &Expr) -> bool {
    const fn bmp(point: u32) -> bool {
        point < 0xD800 || (point > 0xDFFF && point <= 0xFFFF)
    }
    match expr {
        Expr::Empty | Expr::Fail | Expr::Assert(_) | Expr::BackRef { .. } => true,
        Expr::Atom(atom) | Expr::RepeatAtom { atom, .. } => match atom {
            Atom::Char(point) | Atom::CharFold { target: point, .. } => bmp(*point),
            Atom::Class { set, negated: false, .. } => {
                set.ranges().iter().all(|&(lo, hi)| bmp(lo) && bmp(hi) && (hi < 0xD800 || lo > 0xDFFF))
            }
            _ => false,
        },
        Expr::Literal(points) => points.iter().all(|&point| bmp(point)),
        Expr::Concat(items) | Expr::Alt(items) => items.iter().all(bmp_closed),
        Expr::Capture { body, .. } | Expr::Atomic(body) | Expr::Repeat { body, .. } | Expr::Look { body, .. } => {
            bmp_closed(body)
        }
        Expr::GroupExists { yes, no, .. } => bmp_closed(yes) && bmp_closed(no),
    }
}

#[derive(Default)]
struct FeatureFlags {
    has_backref: bool,
    has_lookaround: bool,
    has_conditional: bool,
    has_atomic: bool,
    has_large_repeat: bool,
}

fn scan_features(expr: &Expr, f: &mut FeatureFlags) {
    match expr {
        Expr::Empty | Expr::Fail | Expr::Atom(_) | Expr::Literal(_) | Expr::Assert(_) => {}
        Expr::Concat(items) | Expr::Alt(items) => {
            for item in items {
                scan_features(item, f);
            }
        }
        Expr::Capture { body, .. } => scan_features(body, f),
        Expr::RepeatAtom {
            min,
            max,
            possessive,
            ..
        } => {
            if *possessive {
                f.has_atomic = true;
            }
            if *min > 128 || (*max != u32::MAX && *max > 128) {
                f.has_large_repeat = true;
            }
        }
        Expr::Repeat {
            body,
            min,
            max,
            possessive,
            ..
        } => {
            if *possessive {
                f.has_atomic = true;
            }
            if *min > 64 || (*max != u32::MAX && *max > 64) {
                f.has_large_repeat = true;
            }
            scan_features(body, f);
        }
        Expr::Atomic(body) => {
            f.has_atomic = true;
            scan_features(body, f);
        }
        Expr::Look { body, .. } => {
            f.has_lookaround = true;
            scan_features(body, f);
        }
        Expr::BackRef { .. } => f.has_backref = true,
        Expr::GroupExists { yes, no, .. } => {
            f.has_conditional = true;
            scan_features(yes, f);
            scan_features(no, f);
        }
    }
}

fn compute_min_len(expr: &Expr) -> usize {
    match expr {
        Expr::Empty | Expr::Assert(_) | Expr::Look { .. } | Expr::BackRef { .. } => 0,
        Expr::Fail => usize::MAX / 2,
        Expr::Atom(_) => 1,
        Expr::Literal(v) => v.len(),
        Expr::Concat(items) => items
            .iter()
            .fold(0usize, |acc, e| acc.saturating_add(compute_min_len(e))),
        Expr::Alt(items) => items.iter().map(compute_min_len).min().unwrap_or(0),
        Expr::Capture { body, .. } | Expr::Atomic(body) => compute_min_len(body),
        Expr::RepeatAtom { min, .. } => *min as usize,
        Expr::Repeat { body, min, .. } => compute_min_len(body).saturating_mul(*min as usize),
        Expr::GroupExists { yes, no, .. } => compute_min_len(yes).min(compute_min_len(no)),
    }
}

fn compute_fixed_len(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Empty | Expr::Assert(_) | Expr::Look { .. } => Some(0),
        Expr::Fail | Expr::BackRef { .. } => None,
        Expr::Atom(_) => Some(1),
        Expr::Literal(v) => Some(v.len()),
        Expr::Concat(items) => {
            let mut total = 0usize;
            for item in items {
                total = total.checked_add(compute_fixed_len(item)?)?;
            }
            Some(total)
        }
        Expr::Alt(items) => {
            let first = compute_fixed_len(items.first()?)?;
            for item in &items[1..] {
                if compute_fixed_len(item)? != first {
                    return None;
                }
            }
            Some(first)
        }
        Expr::Capture { body, .. } | Expr::Atomic(body) => compute_fixed_len(body),
        Expr::RepeatAtom { min, max, .. } => (*min == *max).then_some(*min as usize),
        Expr::Repeat { body, min, max, .. } => {
            if *min != *max {
                return None;
            }
            compute_fixed_len(body)?.checked_mul(*min as usize)
        }
        Expr::GroupExists { yes, no, .. } => {
            let a = compute_fixed_len(yes)?;
            let b = compute_fixed_len(no)?;
            (a == b).then_some(a)
        }
    }
}

fn is_anchored_start(expr: &Expr) -> bool {
    match expr {
        Expr::Assert(Assertion::StartText) => true,
        Expr::Capture { body, .. } | Expr::Atomic(body) => is_anchored_start(body),
        Expr::Concat(items) => {
            for item in items {
                match item {
                    Expr::Empty => {}
                    Expr::Assert(Assertion::StartText) => return true,
                    Expr::Assert(_) | Expr::Look { .. } => {}
                    other => return is_anchored_start(other),
                }
            }
            false
        }
        Expr::Alt(items) => !items.is_empty() && items.iter().all(is_anchored_start),
        _ => false,
    }
}

/// Computes a conservative 256-bit mask of bytes that can start a match on 1-byte inputs,
/// or `None` if the pattern is nullable or can start with any byte, and whether no wider
/// character can start one ([`Analysis::start_closed`]).
fn compute_start_bytes(expr: &Expr) -> (Option<[u64; 4]>, bool) {
    let mut mask = [0u64; 4];
    let mut closed = true;
    if collect_start_bytes(expr, &mut mask, &mut closed) || mask == [u64::MAX; 4] {
        return (None, false);
    }
    (Some(mask), closed)
}

/// Adds possible leading bytes to `out`, clearing `closed` when a leading atom may also match
/// a character above U+00FF; returns `true` if `expr` may match without consuming a byte (or
/// cannot be bounded).
fn collect_start_bytes(expr: &Expr, out: &mut [u64; 4], closed: &mut bool) -> bool {
    match expr {
        Expr::Empty | Expr::Assert(_) | Expr::Look { .. } => true,
        Expr::BackRef { .. } => {
            *out = [u64::MAX; 4];
            true
        }
        Expr::Fail => false,
        Expr::Atom(atom) => {
            let m = atom.byte_mask();
            for i in 0..4 {
                out[i] |= m[i];
            }
            *closed &= closed_atom(atom);
            false
        }
        Expr::Literal(v) => {
            if let Some(&first) = v.first() {
                match u8::try_from(first) {
                    Ok(b) => out[(b >> 6) as usize] |= 1u64 << (b & 63),
                    Err(_) => *closed = false,
                }
                false
            } else {
                true
            }
        }
        Expr::Concat(items) => {
            for item in items {
                if !collect_start_bytes(item, out, closed) {
                    return false;
                }
            }
            true
        }
        Expr::Alt(items) => {
            let mut nullable = false;
            for item in items {
                nullable |= collect_start_bytes(item, out, closed);
            }
            nullable
        }
        Expr::Capture { body, .. } | Expr::Atomic(body) => collect_start_bytes(body, out, closed),
        Expr::RepeatAtom { atom, min, .. } => {
            let m = atom.byte_mask();
            for i in 0..4 {
                out[i] |= m[i];
            }
            *closed &= closed_atom(atom);
            *min == 0
        }
        Expr::Repeat { body, min, .. } => {
            let body_null = collect_start_bytes(body, out, closed);
            *min == 0 || body_null
        }
        Expr::GroupExists { yes, no, .. } => {
            collect_start_bytes(yes, out, closed) | collect_start_bytes(no, out, closed)
        }
    }
}

/// Extracts the longest 1-byte literal at a known fixed offset from match start.
fn extract_required_literal(expr: &Expr, no_captures: bool) -> Option<RequiredLiteral> {
    let mut best: Option<RequiredLiteral> = None;
    let mut offset = 0usize;
    let mut items = Vec::new();
    flatten_seq(expr, &mut items);
    let whole_literal = items.len() == 1
        && no_captures
        && matches!(items[0], Expr::Literal(_) | Expr::Atom(Atom::Char(_)));
    for item in items {
        match item {
            Expr::Literal(v) => {
                if let Some(bytes) = v
                    .iter()
                    .map(|&c| u8::try_from(c).ok())
                    .collect::<Option<Vec<u8>>>()
                    && !bytes.is_empty()
                    && best.as_ref().is_none_or(|b| bytes.len() > b.bytes.len())
                {
                    best = Some(RequiredLiteral {
                        bytes,
                        offset,
                        exact: whole_literal && offset == 0,
                    });
                }
                offset = offset.saturating_add(v.len());
            }
            Expr::Atom(Atom::Char(c)) => {
                if let Ok(b) = u8::try_from(*c)
                    && best.is_none()
                {
                    best = Some(RequiredLiteral {
                        bytes: vec![b],
                        offset,
                        exact: whole_literal && offset == 0,
                    });
                }
                offset = offset.saturating_add(1);
            }
            other => {
                let Some(w) = compute_fixed_len(other) else {
                    break;
                };
                offset = offset.saturating_add(w);
            }
        }
    }
    best
}

fn flatten_seq<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::Concat(items) => {
            for item in items {
                flatten_seq(item, out);
            }
        }
        Expr::Capture { body, .. } | Expr::Atomic(body) => flatten_seq(body, out),
        Expr::Empty => {}
        other => out.push(other),
    }
}

/// The most leading positions [`Analysis::prefix_masks`] describes.
pub const PREFIX_MASKS: usize = 4;

/// The closed sets of the first `cap` characters of every match of `expr`, as far as each
/// position consumes exactly one character no wider than U+00FF.
fn closed_prefix(expr: &Expr, cap: usize) -> Vec<[u64; 4]> {
    let mut items = Vec::new();
    flatten_seq(expr, &mut items);
    let mut masks = Vec::new();
    for item in items {
        if masks.len() >= cap {
            break;
        }
        match item {
            Expr::Literal(points) => {
                for &point in points.iter().take(cap - masks.len()) {
                    let Ok(byte) = u8::try_from(point) else { return masks };
                    let mut mask = [0u64; 4];
                    mask[usize::from(byte >> 6)] |= 1 << (byte & 63);
                    masks.push(mask);
                }
            }
            Expr::Atom(atom) if closed_atom(atom) => masks.push(atom.byte_mask()),
            Expr::RepeatAtom { atom, min: 1.., .. } if closed_atom(atom) => {
                masks.push(atom.byte_mask());
                return masks;
            }
            Expr::Alt(arms) if !arms.is_empty() => {
                let mut union: Option<Vec<[u64; 4]>> = None;
                for arm in arms {
                    let arm_masks = closed_prefix(arm, cap - masks.len());
                    union = Some(match union {
                        None => arm_masks,
                        Some(mut union) => {
                            union.truncate(arm_masks.len());
                            for (into, mask) in union.iter_mut().zip(arm_masks) {
                                for (word, part) in into.iter_mut().zip(mask) {
                                    *word |= part;
                                }
                            }
                            union
                        }
                    });
                }
                let union = union.unwrap_or_default();
                let complete = union.len() == cap - masks.len();
                masks.extend(union);
                // A shorter arm leaves the positions after it undecided.
                if !complete {
                    return masks;
                }
            }
            _ => return masks,
        }
    }
    masks
}

/// Extracts a prefix sequence of single-byte masks for one alternation arm.
/// Returns `(masks, complete_arm)` where `complete_arm` is true if the arm has nothing else.
fn arm_prefix_masks(expr: &Expr, cap: usize) -> (Vec<[u64; 4]>, bool) {
    let mut items = Vec::new();
    flatten_seq(expr, &mut items);
    let mut masks = Vec::new();
    let mut complete = true;
    for item in items {
        if masks.len() >= cap {
            complete = false;
            break;
        }
        match item {
            Expr::Literal(v) => {
                for &c in v {
                    if masks.len() >= cap {
                        complete = false;
                        break;
                    }
                    let mut m = [0u64; 4];
                    if let Ok(b) = u8::try_from(c) {
                        m[(b >> 6) as usize] |= 1u64 << (b & 63);
                    }
                    masks.push(m);
                }
            }
            Expr::Atom(atom) => {
                masks.push(atom.byte_mask());
            }
            Expr::RepeatAtom { atom, min, .. } if *min > 0 => {
                masks.push(atom.byte_mask());
                complete = false;
                break;
            }
            _ => {
                complete = false;
                break;
            }
        }
    }
    (masks, complete)
}

fn extract_prefilter(
    root: &Expr,
    no_captures: bool,
    required_literal: Option<&RequiredLiteral>,
    start_bytes: Option<[u64; 4]>,
) -> Option<Prefilter> {
    // A whole literal needs no candidate verification. For a literal followed by a
    // class, prefer a scanner that can prove the entire match (e.g. `tHa[Nt]`).
    let literal = required_literal.filter(|req| req.bytes.len() >= 2);
    let literal_filter = |req: &RequiredLiteral| Prefilter::literal(req.bytes.clone(), req.offset, req.exact);
    if let Some(req) = literal.filter(|req| req.exact) {
        return Some(literal_filter(req));
    }

    // 2. Check top-level alternation or single sequence for multi-byte Teddy / Shift-And.
    let mut unwrapped = root;
    while let Expr::Capture { body, .. } | Expr::Atomic(body) = unwrapped {
        unwrapped = body;
    }
    let arms: &[Expr] = match unwrapped {
        Expr::Alt(v) if !v.is_empty() => v.as_slice(),
        other => core::slice::from_ref(other),
    };
    if arms.len() <= 64 {
        let cap = 64 / arms.len();
        let mut arm_prefixes = Vec::with_capacity(arms.len());
        let mut min_width = cap;
        let mut max_width = 0usize;
        let mut all_complete = no_captures;
        let mut ok = true;
        for arm in arms {
            let (masks, complete) = arm_prefix_masks(arm, cap);
            if masks.is_empty() {
                ok = false;
                break;
            }
            min_width = min_width.min(masks.len());
            max_width = max_width.max(masks.len());
            all_complete &= complete;
            arm_prefixes.push(masks);
        }
        let exact = all_complete && min_width == max_width;
        if !exact && let Some(req) = literal {
            return Some(literal_filter(req));
        }
        if ok && min_width >= 2 {
            // Check single-arm pure literal first (could occur inside Capture).
            if arms.len() == 1
                && let Some(lit) = arm_prefixes[0]
                    .iter()
                    .take(min_width)
                    .map(single_byte_of_mask)
                    .collect::<Option<Vec<u8>>>()
            {
                return Some(Prefilter::literal(lit, 0, exact));
            }
            let mut mask = Box::new([0u64; 256]);
            let mut first = 0u64;
            let mut last = 0u64;
            for (arm_idx, prefixes) in arm_prefixes.iter().enumerate() {
                first |= 1u64 << (arm_idx * min_width);
                last |= 1u64 << ((arm_idx + 1) * min_width - 1);
                for (offset, byte_mask) in prefixes.iter().take(min_width).enumerate() {
                    let bit = 1u64 << (arm_idx * min_width + offset);
                    for byte in 0u8..=255 {
                        if (byte_mask[(byte >> 6) as usize] >> (byte & 63)) & 1 != 0 {
                            mask[usize::from(byte)] |= bit;
                        }
                    }
                }
            }
            let sieve = NibbleSieve::build(arms.len(), min_width, |b| mask[usize::from(b)]);
            return Some(Prefilter::Teddy {
                sieve,
                mask,
                first,
                last,
                width: min_width,
                exact,
            });
        }
        // Width-1 exact or non-exact starting byte set.
        if ok && min_width == 1 {
            let mut union = [0u64; 4];
            for p in &arm_prefixes {
                for i in 0..4 {
                    union[i] |= p[0][i];
                }
            }
            if let Some(pf) = prefilter_from_mask(union, exact) {
                return Some(pf);
            }
        }
    }

    // 3. Single-byte required literal at an offset > 0 (if no better start set).
    if let Some(req) = required_literal
        && req.bytes.len() == 1
    {
        if req.offset == 0 {
            return Some(Prefilter::SingleByte {
                byte: req.bytes[0],
                exact: req.exact,
            });
        }
        // Only prefer mid-pattern single byte over start_bytes if start_bytes is absent or wide.
        let start_pop = start_bytes.map_or(256, popcount_mask);
        if start_pop > 3 {
            return Some(Prefilter::literal(req.bytes.clone(), req.offset, false));
        }
    }

    // 4. Fallback to start_bytes set prefilter.
    if let Some(mask) = start_bytes {
        return prefilter_from_mask(mask, false);
    }

    None
}

const fn popcount_mask(mask: [u64; 4]) -> u32 {
    mask[0].count_ones() + mask[1].count_ones() + mask[2].count_ones() + mask[3].count_ones()
}

fn single_byte_of_mask(mask: &[u64; 4]) -> Option<u8> {
    if popcount_mask(*mask) != 1 {
        return None;
    }
    for (word_idx, &w) in mask.iter().enumerate() {
        if w != 0 {
            return Some((word_idx * 64 + w.trailing_zeros() as usize) as u8);
        }
    }
    None
}

fn prefilter_from_mask(mask: [u64; 4], exact: bool) -> Option<Prefilter> {
    let pop = popcount_mask(mask);
    if pop == 0 || pop == 256 {
        return None;
    }
    if pop == 1 {
        return Some(Prefilter::SingleByte {
            byte: single_byte_of_mask(&mask)?,
            exact,
        });
    }
    if pop <= 3 {
        let mut bytes = [0u8; 3];
        let mut idx = 0usize;
        for b in 0u8..=255 {
            if (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0 {
                bytes[idx] = b;
                idx += 1;
            }
        }
        return Some(Prefilter::Bytes23 {
            bytes,
            count: pop as u8,
            exact,
        });
    }
    let sieve = NibbleSieve::build(1, 1, |b| (mask[(b >> 6) as usize] >> (b & 63)) & 1);
    // Only use a ByteSet prefilter when it is reasonably selective (< ~192/256) or exact.
    if exact || sieve.is_some() || pop <= 128 {
        return Some(Prefilter::ByteSet { mask, sieve, exact });
    }
    None
}

/// Helper: computes the union of all 1-byte `CharSet`s accepted by a list of atoms.
pub fn charset_for_byte_mask(mask: &[u64; 4]) -> CharSet {
    let mut ranges = Vec::new();
    let mut b = 0u32;
    while b <= 255 {
        if (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0 {
            let start = b;
            while b <= 255 && (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0 {
                b += 1;
            }
            ranges.push((start, b - 1));
        } else {
            b += 1;
        }
    }
    CharSet::from_ranges(ranges)
}
