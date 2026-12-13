//! The on-disk form of a [`CodeUnit`]: little-endian, canonical words only,
//! never quickened state, laid out so a loader reads it in place.
//!
//! A blob is `b"X2CO"`, the 64-bit [`magic`] (the format version and a hash of the opcode
//! table, so a build with other opcodes never accepts a stale blob), the string table, then
//! the root unit:
//!
//! - the string table, written once per blob: a `u32` count, one kind byte per string (ASCII,
//!   UTF-8, or the compiler's generalised UTF-8 with lone surrogates as three-byte sequences;
//!   plus a flag for strings the runtime interns), the `u32` end offset of each string, then
//!   the bytes of all of them. Units name strings (`name`, `qualname`, `filename`, the names,
//!   string constants) by `u32` index, so a name every function of a module uses is stored
//!   and built once;
//! - a unit: its three string indices, then `first_line`, `flags`, `argcount`, `posonly`,
//!   `kwonly`, `nlocals`, `framesize` as `u32`; then tables, each a `u32` count and
//!   fixed-size little-endian records a loader reads as slices of the blob ([`Records`]): the
//!   code words, the names (string indices), the slot names, the cells, the attribute and
//!   global site names, the call sites' keyword-name constants ([`NO_INDEX`] for none), the
//!   item-site count (one `u32`), the iterator kinds, the exception table, the position
//!   table (one width byte, then the records), the loop headers, the docstring constant (one `u32`, [`NO_INDEX`] for none), the
//!   live-top table (`u16`s); then the child count, the constants (a count, then each a tag
//!   byte and its payload) and the child units (recursively).
//!
//! [`decode`] trusts nothing: every length is checked against the bytes left before
//! anything is allocated, nesting is bounded, strings must be well formed, every index a
//! loader follows (strings, earlier constants, names, children, keyword-name and docstring
//! constants) must be in range, and the decoded tree must pass [`crate::verify`] (mandatory
//! for anything loaded from disk). Any failure is a [`CacheError`]; decoding never panics.
//! [`Blob::new`] is the same checked parse without the verifier, for bytes whose integrity is
//! established otherwise ([`checksum`]); it indexes the blob without copying it, and
//! [`decode_unverified`] turns that index into a [`CodeUnit`].

use core::hint::cold_path;
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::fmt;
use std::marker::PhantomData;

use abi::Ins;
use frontend::ast::PyString;
use fast_hash::FastMap;

use crate::code::{
    CallSite, CellDesc, CellSource, ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant,
    EnvSpec, ExceptionEntry, FunctionInputs, FunctionSpec, Int, Intrinsic, IterSite, Location, NameIdx,
    MembershipRegion, PositionEntry, Sites, VirtualTuple,
};
use crate::decode::StepSites;

/// Version of this serialised form, part of [`magic`].
///
/// The code cache shares entries between every x2 build with the same magic and decodes them
/// without verifying again (ADR 0033). Edits to the compiler's, front end's, `abi`'s and
/// `unicode`'s sources change [`magic`] by themselves (the build script hashes them); bump this
/// for a deliberate format change.
pub const FORMAT_VERSION: u32 = 17;

/// The first bytes of every blob.
const TAG: [u8; 4] = *b"X2CO";

/// Deepest nesting of child units accepted (the compiler's own nesting limit is lower).
const MAX_DEPTH: usize = 256;

/// The smallest unit: three string indices, seven scalars, fifteen table counts, the item
/// count, the docstring index, the child and constant counts, and the position-width byte.
const MIN_UNIT_BYTES: usize = 4 * (3 + 7 + 15 + 2 + 2 + 3) + 1;

/// The index a blob stores for "none": a call site without keyword names, a unit without a
/// docstring (the runtime's `NO_KWNAMES` has the same value).
pub const NO_INDEX: u32 = u32::MAX;

/// String-table kind: ASCII text.
const STR_ASCII: u8 = 0;
/// String-table kind: UTF-8 text with a non-ASCII character.
const STR_TEXT: u8 = 1;
/// String-table kind: generalised UTF-8 with a lone surrogate.
const STR_SURROGATES: u8 = 2;
/// The kind bits of a string-table kind byte.
const STR_KIND: u8 = 0x03;
/// String-table flag: the runtime interns the string (a name, or a constant that looks like
/// an identifier).
const STR_INTERNED: u8 = 0x80;

/// Why a blob was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheError {
    /// What was wrong.
    pub detail: String,
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid code cache: {}", self.detail)
    }
}

impl std::error::Error for CacheError {}

/// A [`CacheError`] with `detail`.
fn invalid(detail: impl Into<String>) -> CacheError {
    CacheError {
        detail: detail.into(),
    }
}

/// The 64-bit FNV-1a hash of `bytes` continued from `hash`.
const fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    let mut index = 0;
    while index < bytes.len() {
        hash ^= bytes[index] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        index += 1;
    }
    hash
}

/// The FNV-1a offset basis.
const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// The 64-bit FNV-1a hash of `bytes` (also used for cache file names).
pub const fn fnv1a64(bytes: &[u8]) -> u64 {
    fnv1a(FNV_BASIS, bytes)
}

/// The blob magic, a hash of everything that decides the emitted bytecode.
///
/// `X2_CODEGEN_HASH` covers the compiler, frontend, Unicode tables and the entire ABI
/// source, including the opcode bytes, operands and canonical forms. Formatting the opcode
/// table at process startup adds no separate compatibility information.
pub const fn magic() -> u64 {
    const MAGIC: u64 = fnv1a(fnv1a(FNV_BASIS, &FORMAT_VERSION.to_le_bytes()), env!("X2_CODEGEN_HASH").as_bytes());
    MAGIC
}

/// Serialises `unit` (and its children) into a blob [`decode`] and [`Blob::new`] accept.
pub fn encode(unit: &CodeUnit) -> Vec<u8> {
    encode_with_filenames(unit, true)
}

/// Encodes a file-compiled JS/TS module without its path. Its loader supplies the filename
/// for every unit; `Constant::Filename` uses that same name, not a string-table substitution.
pub fn encode_js_module(unit: &CodeUnit) -> Vec<u8> {
    encode_with_filenames(unit, false)
}

fn encode_with_filenames(unit: &CodeUnit, keep_filenames: bool) -> Vec<u8> {
    let mut strings = StringTable::default();
    let mut units = Writer(Vec::with_capacity(64 + unit.code.len() * 8));
    units.unit(unit, &mut strings, keep_filenames);
    let text_len: usize = strings.entries.iter().map(|entry| entry.0.len()).sum();
    let capacity = 16 + strings.entries.len() * 5 + text_len + units.0.len();
    let mut out = Writer(Vec::with_capacity(capacity));
    out.0.extend_from_slice(&TAG);
    out.u64(magic());
    out.count(strings.entries.len());
    for &(_, kind) in &strings.entries {
        out.u8(kind);
    }
    let mut end = 0;
    for &(text, _) in &strings.entries {
        end += text.len();
        out.count(end);
    }
    for &(text, _) in &strings.entries {
        out.0.extend_from_slice(text);
    }
    out.0.extend_from_slice(&units.0);
    out.0
}

/// Deserialises a blob [`encode`] produced and verifies the result.
///
/// # Errors
/// A [`CacheError`] for a wrong tag or magic, truncated or trailing bytes, any malformed
/// field, a unit the verifier rejects, or stored step sites ([`UnitView::step_sites`]) that
/// are not its code's.
pub fn decode(bytes: &[u8]) -> Result<CodeUnit, CacheError> {
    let index = Index::new(bytes)?;
    let strings: Vec<CachedStr<'_>> = index.strings(bytes).collect();
    let root = index.view(bytes, 0).expect("indexed root");
    let unit = root.to_unit(&strings)?;
    verify_unit(root, &unit)?;
    Ok(unit)
}

/// Runs the verifier on `unit`, which `view` decoded, and checks the step sites the blob
/// stores against its code: a loader sizes and indexes binary sites by them.
fn verify_unit(view: UnitView<'_>, unit: &CodeUnit) -> Result<(), CacheError> {
    crate::verify(unit).map_err(|error| invalid(error.to_string()))?;
    fn same_steps(view: UnitView<'_>, unit: &CodeUnit) -> bool {
        view.step_sites() == crate::decode::step_sites(&unit.code)
            && unit.children.iter().enumerate().all(|(index, child)| {
                view.child(index).is_some_and(|view| same_steps(view, child))
            })
    }
    if same_steps(view, unit) { Ok(()) } else { Err(invalid("bad step sites")) }
}

/// [`decode`] without the verifier, for a blob known to hold a unit that already passed it.
///
/// The parse is the same strict, bounds-checked one (it never panics). Use it only for bytes
/// of a unit that passed [`crate::verify`] when it was encoded (the runtime's code cache:
/// verified before writing, then matched against [`checksum`] on reading).
///
/// # Errors
/// As [`decode`], except that the verifier does not run.
pub fn decode_unverified(bytes: &[u8]) -> Result<CodeUnit, CacheError> {
    let index = Index::new(bytes)?;
    let strings: Vec<CachedStr<'_>> = index.strings(bytes).collect();
    index
        .view(bytes, 0)
        .expect("indexed root")
        .to_unit(&strings)
}

/// Builds a verified, preindexed image for `include_bytes!`.
///
/// The prefix is a regular cache blob; only executable-embedded data carries this private
/// trailer of little-endian unit offsets and the byte offset of the trailer. Disk caches
/// still take the strict reader.
pub fn encode_embedded(unit: &CodeUnit) -> Result<Vec<u8>, CacheError> {
    let blob = Blob::new(encode(unit))?;
    blob.verify()?;
    let Cow::Owned(mut bytes) = blob.bytes else { unreachable!("owned build-time blob") };
    let end = u32::try_from(bytes.len()).expect("checked by the index");
    bytes.extend_from_slice(blob.index.units.as_flattened());
    bytes.extend_from_slice(&end.to_le_bytes());
    Ok(bytes)
}

/// A blob checked by the strict parse and indexed for loading in place.
///
/// Building it checks everything [`decode_unverified`] checks (it is that parse) but copies
/// nothing: the string table, the tables of every unit and the constants are read from the
/// blob's bytes when a loader asks for them. Only the per-unit index (two `u32` offsets per unit) is allocated.
#[derive(Debug)]
pub struct Blob {
    /// The encoded blob.
    bytes: Cow<'static, [u8]>,
    /// Where its parts are.
    index: Index,
}

impl Blob {
    /// Checks and indexes `bytes`, a blob [`encode`] produced.
    ///
    /// # Errors
    /// As [`decode_unverified`].
    pub fn new(bytes: Vec<u8>) -> Result<Self, CacheError> {
        Self::index(Cow::Owned(bytes))
    }

    /// Opens an immutable image that was verified and indexed while building the executable.
    ///
    /// # Safety
    /// `image` must be the unchanged result of this build's [`encode_embedded`]. In particular,
    /// every string marked UTF-8 must actually be UTF-8. Never use for files or overrides.
    pub unsafe fn from_embedded(image: &'static [u8]) -> Self {
        let (image, end) = image.split_last_chunk::<4>().expect("embedded image trailer");
        let (bytes, offsets) = image.split_at(u32::from_le_bytes(*end) as usize);
        let (units, rest) = offsets.as_chunks::<8>();
        debug_assert!(rest.is_empty() && !units.is_empty());
        // TAG, magic, u32 string count, then the kind bytes and u32 end offsets.
        let kinds_at = TAG.len() + 8 + 4;
        let strings = u32::from_le_bytes(bytes[TAG.len() + 8..kinds_at].try_into().expect("count")) as usize;
        let ends_at = kinds_at + strings;
        Self {
            bytes: Cow::Borrowed(bytes),
            index: Index {
                strings, kinds_at, ends_at, text_at: ends_at + strings * 4,
                units: Cow::Borrowed(units),
            },
        }
    }

    /// Verifies the indexed unit and all its descendants before execution of untrusted bytes.
    ///
    /// # Errors
    /// A [`CacheError`] if conversion to a unit or bytecode verification fails.
    pub fn verify(&self) -> Result<(), CacheError> {
        let strings: Vec<_> = self.strings().collect();
        let root = self.root();
        let unit = root.to_unit(&strings)?;
        verify_unit(root, &unit)
    }

    fn index(bytes: Cow<'static, [u8]>) -> Result<Self, CacheError> {
        let index = Index::new(&bytes)?;
        Ok(Self { bytes, index })
    }

    /// The encoded blob.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The string table, in index order.
    pub fn strings(&self) -> impl ExactSizeIterator<Item = CachedStr<'_>> {
        self.index.strings(&self.bytes)
    }

    /// The number of entries in the string table.
    pub const fn string_count(&self) -> usize {
        self.index.strings
    }

    /// Reads one string from its table index, without walking its predecessors.
    pub fn string_at(&self, index: u32) -> Option<CachedStr<'_>> {
        let index = index as usize;
        if index >= self.index.strings {
            cold_path();
            return None;
        }
        let ends = self.index.ends_at;
        let offset = |index: usize| {
            let (word, _) = self.bytes[ends + index * 4..]
                .split_first_chunk::<4>()
                .expect("indexed string end");
            u32::from_le_bytes(*word) as usize
        };
        let end = offset(index);
        let start = index.checked_sub(1).map_or(0, offset);
        let data = self.index.text_at;
        Some(cached_str(
            self.bytes[self.index.kinds_at + index],
            &self.bytes[data + start..data + end],
        ))
    }

    /// The root unit.
    pub fn root(&self) -> UnitView<'_> {
        self.unit(0).expect("an indexed blob has a root unit")
    }

    /// A unit by its blob-local index ([`UnitView::index`]).
    pub fn unit(&self, index: u32) -> Option<UnitView<'_>> {
        self.index.view(&self.bytes, index)
    }
}

const fn cached_str(kind: u8, bytes: &[u8]) -> CachedStr<'_> {
    CachedStr {
        bytes,
        kind: match kind & STR_KIND {
            STR_ASCII => StrKind::Ascii,
            STR_TEXT => StrKind::Text,
            _ => StrKind::Surrogates,
        },
        interned: kind & STR_INTERNED != 0,
    }
}

/// How a string of a blob's string table is encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrKind {
    /// ASCII text.
    Ascii,
    /// UTF-8 text with a non-ASCII character.
    Text,
    /// The compiler's generalised UTF-8 with a lone surrogate (a three-byte sequence).
    Surrogates,
}

/// One string of a blob's string table, validated for its kind.
#[derive(Clone, Copy, Debug)]
pub struct CachedStr<'a> {
    /// The encoded bytes.
    bytes: &'a [u8],
    /// How they are encoded.
    kind: StrKind,
    /// Whether the runtime interns the string.
    interned: bool,
}

impl<'a> CachedStr<'a> {
    /// How the string is encoded.
    pub const fn kind(self) -> StrKind {
        self.kind
    }

    /// Whether the runtime interns it: a name (`co_name`, `co_names`) or a constant made of
    /// ASCII letters, digits and `_` only (CPython's `all_name_chars`).
    pub const fn interned(self) -> bool {
        self.interned
    }

    /// The text, unless it holds a surrogate.
    pub const fn as_str(self) -> Option<&'a str> {
        match self.kind {
            StrKind::Surrogates => None,
            StrKind::Ascii | StrKind::Text => {
                // SAFETY: the blob's parse accepted an ASCII or UTF-8 kind only for bytes
                // that `str::from_utf8` accepts.
                Some(unsafe { std::str::from_utf8_unchecked(self.bytes) })
            }
        }
    }

    /// The string as the compiler's constant.
    pub fn to_py_string(self) -> PyString {
        if let Some(text) = self.as_str() {
            let mut value = PyString::new();
            value.push_str(text);
            return value;
        }
        // The parse accepted these bytes with this very function.
        py_string(self.bytes).unwrap_or_default()
    }
}

/// A table record of `N` little-endian bytes.
pub trait Record<const N: usize>: Copy {
    /// The record encoded in `bytes`.
    fn read(bytes: &[u8; N]) -> Self;
}

impl Record<4> for u32 {
    #[inline]
    fn read(bytes: &[u8; 4]) -> Self {
        Self::from_le_bytes(*bytes)
    }
}

impl Record<2> for u16 {
    #[inline]
    fn read(bytes: &[u8; 2]) -> Self {
        Self::from_le_bytes(*bytes)
    }
}

impl Record<4> for Ins {
    #[inline]
    fn read(bytes: &[u8; 4]) -> Self {
        Self::from_bits(u32::from_le_bytes(*bytes))
    }
}

impl Record<4> for NameIdx {
    #[inline]
    fn read(bytes: &[u8; 4]) -> Self {
        Self::new(u32::from_le_bytes(*bytes))
    }
}

impl Record<4> for ConstIdx {
    #[inline]
    fn read(bytes: &[u8; 4]) -> Self {
        Self::new(u32::from_le_bytes(*bytes))
    }
}

impl Record<12> for VirtualTuple {
    #[inline]
    fn read(bytes: &[u8; 12]) -> Self {
        let [slot, first, len] = words(bytes);
        Self { slot, first, len }
    }
}

impl Record<16> for MembershipRegion {
    #[inline]
    fn read(bytes: &[u8; 16]) -> Self {
        Self::from_words(words(bytes))
    }
}

/// The cell record's tag bit of a `const` binding ([`CellDesc::constant`]).
const CELL_CONST: u8 = 0x80;

impl Record<9> for CellDesc {
    #[inline]
    fn read(bytes: &[u8; 9]) -> Self {
        let [n0, n1, n2, n3, tag, v0, v1, v2, v3] = *bytes;
        let value = u32::from_le_bytes([v0, v1, v2, v3]);
        Self {
            name: NameIdx::new(u32::from_le_bytes([n0, n1, n2, n3])),
            // The parse accepted only tags 0 through 3, with the `const` bit.
            source: match tag & !CELL_CONST {
                0 => CellSource::Slot(value),
                1 => CellSource::Closure(value),
                2 => CellSource::LazySlot(value),
                _ => CellSource::Value(value),
            },
            constant: tag & CELL_CONST != 0,
        }
    }
}

impl Record<1> for IterSite {
    #[inline]
    fn read(&[tag]: &[u8; 1]) -> Self {
        // The parse accepted only tags 0 to 2.
        match tag {
            0 => Self::For,
            1 => Self::AsyncFor,
            _ => Self::YieldFrom,
        }
    }
}

impl Record<16> for ExceptionEntry {
    #[inline]
    fn read(bytes: &[u8; 16]) -> Self {
        let [start, end, target, exc_dst] = words(bytes);
        Self {
            start,
            end,
            target,
            exc_dst,
        }
    }
}

impl Record<20> for PositionEntry {
    #[inline]
    fn read(bytes: &[u8; 20]) -> Self {
        let [pc, line, end_line, col, end_col] = words(bytes);
        Self {
            pc,
            location: Location {
                line,
                end_line,
                col,
                end_col,
            },
        }
    }
}

/// A position run with a relative line and narrow columns, shared by blobs and loaded code.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NarrowPosition {
    /// The run's first word.
    pub pc: u16,
    /// `line - first_line + 1`, or 0 for a run at line 0: without a position
    /// ([`Location::NONE`]) when `end_lines` is 0, a module's prologue
    /// ([`Location::MODULE_PROLOGUE`]) when it is 1.
    line: u16,
    /// `end_line - line`.
    end_lines: u8,
    /// First column.
    col: u8,
    /// End column.
    end_col: u8,
}

// A blob's narrow rows are this record's bytes on a little-endian machine (the eighth is
// the padding), so a loader copies a table in one move.
const _: () = assert!(
    size_of::<NarrowPosition>() == 8
        && core::mem::offset_of!(NarrowPosition, line) == 2
        && core::mem::offset_of!(NarrowPosition, end_lines) == 4
        && core::mem::offset_of!(NarrowPosition, col) == 5
        && core::mem::offset_of!(NarrowPosition, end_col) == 6
);

impl NarrowPosition {
    /// `entry` of code whose first line is `first_line` in eight bytes, if it fits.
    pub fn of(entry: &PositionEntry, first_line: u32) -> Option<Self> {
        let location = entry.location;
        let pc = u16::try_from(entry.pc).ok()?;
        if location.line == 0 {
            let end_lines = if location == Location::NONE {
                0
            } else if location == Location::MODULE_PROLOGUE {
                1
            } else {
                return None;
            };
            return Some(Self {
                pc,
                line: 0,
                end_lines,
                col: 0,
                end_col: 0,
            });
        }
        Some(Self {
            pc,
            line: u16::try_from(location.line.checked_sub(first_line)?.checked_add(1)?).ok()?,
            end_lines: u8::try_from(location.end_line.checked_sub(location.line)?).ok()?,
            col: u8::try_from(location.col).ok()?,
            end_col: u8::try_from(location.end_col).ok()?,
        })
    }

    /// The run this represents in the unit it came from.
    ///
    /// # Panics
    /// A different `first_line` can make the line delta overflow.
    pub fn entry(self, first_line: u32) -> PositionEntry {
        let location = if self.line == 0 {
            if self.end_lines == 0 {
                Location::NONE
            } else {
                Location::MODULE_PROLOGUE
            }
        } else {
            let line = first_line + (u32::from(self.line) - 1);
            Location {
                line,
                end_line: line + u32::from(self.end_lines),
                col: u32::from(self.col),
                end_col: u32::from(self.end_col),
            }
        };
        PositionEntry {
            pc: u32::from(self.pc),
            location,
        }
    }
}

impl Record<8> for NarrowPosition {
    #[inline]
    fn read(&[pc0, pc1, line0, line1, end_lines, col, end_col, _]: &[u8; 8]) -> Self {
        Self {
            pc: u16::from_le_bytes([pc0, pc1]),
            line: u16::from_le_bytes([line0, line1]),
            end_lines,
            col,
            end_col,
        }
    }
}

/// `N` little-endian `u32`s from their `B = 4 * N` bytes.
fn words<const B: usize, const N: usize>(bytes: &[u8; B]) -> [u32; N] {
    let (chunks, _) = bytes.as_chunks::<4>();
    let mut words = [0; N];
    for (word, chunk) in words.iter_mut().zip(chunks) {
        *word = u32::from_le_bytes(*chunk);
    }
    words
}

/// A table of a blob read in place: its records, decoded as they are iterated.
#[derive(Clone, Debug)]
pub struct Records<'a, T, const N: usize> {
    /// The records' bytes.
    chunks: &'a [[u8; N]],
    /// What they decode to.
    item: PhantomData<T>,
}

impl<'a, T, const N: usize> Records<'a, T, N> {
    /// No records.
    pub const fn empty() -> Self {
        Self {
            chunks: &[],
            item: PhantomData,
        }
    }

    /// The records encoded in `bytes` (a whole number of them).
    const fn of(bytes: &'a [u8]) -> Self {
        Self {
            chunks: bytes.as_chunks::<N>().0,
            item: PhantomData,
        }
    }

    /// The encoded records, back to back (each little-endian): a reader whose in-memory
    /// layout is that encoding copies them in one move.
    #[inline]
    pub fn bytes(&self) -> &'a [u8] {
        self.chunks.as_flattened()
    }
}

impl<T: Record<N>, const N: usize> Iterator for Records<'_, T, N> {
    type Item = T;

    // Inline: loaders iterate tables of thousands of records once per prepared code object.
    #[inline]
    fn next(&mut self) -> Option<T> {
        let (first, rest) = self.chunks.split_first()?;
        self.chunks = rest;
        Some(T::read(first))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.chunks.len(), Some(self.chunks.len()))
    }
}

impl<T: Record<N>, const N: usize> DoubleEndedIterator for Records<'_, T, N> {
    #[inline]
    fn next_back(&mut self) -> Option<T> {
        let (last, rest) = self.chunks.split_last()?;
        self.chunks = rest;
        Some(T::read(last))
    }
}

impl<T: Record<N>, const N: usize> ExactSizeIterator for Records<'_, T, N> {}

/// A constant of a unit, read in place ([`Constant`] with borrowed payloads).
#[derive(Clone, Debug)]
pub enum ConstView<'a> {
    /// `None`.
    None,
    /// `...`.
    Ellipsis,
    /// `JavaScript`'s `undefined`.
    Undefined,
    /// `True` or `False`.
    Bool(bool),
    /// An integer that fits a machine word.
    Word {
        /// Whether this holds a BigInt primitive rather than a Python int.
        bigint: bool,
        /// The exact signed value.
        value: i64,
    },
    /// A larger integer: its sign and its little-endian base-2**32 limbs.
    Limbs {
        /// Whether this holds a BigInt primitive rather than a Python int.
        bigint: bool,
        /// Whether it is negative.
        negative: bool,
        /// The limbs of its absolute value.
        magnitude: Records<'a, u32, 4>,
    },
    /// A float's bits.
    Float(u64),
    /// A complex number's bits.
    Complex {
        /// The real part's bits.
        real: u64,
        /// The imaginary part's bits.
        imag: u64,
    },
    /// A str: its index in the string table.
    Str(u32),
    /// The owning code object's filename.
    Filename,
    /// A bytes object.
    Bytes(&'a [u8]),
    /// A tuple of earlier constants.
    Tuple(Records<'a, ConstIdx, 4>),
    /// A frozenset of earlier constants.
    FrozenSet(Records<'a, ConstIdx, 4>),
    /// A slice of earlier constants.
    Slice {
        /// `start`.
        start: ConstIdx,
        /// `stop`.
        stop: ConstIdx,
        /// `step`.
        step: ConstIdx,
    },
    /// Child unit `.0`.
    Code(u32),
    /// A `MAKE_FUNCTION` spec.
    Function(FunctionSpec),
    /// Keyword names of a call.
    KwNames(Records<'a, NameIdx, 4>),
    /// Ordered key constants for a fixed-key dictionary.
    DictShape(Records<'a, ConstIdx, 4>),
    /// A `match` class pattern.
    ClassPattern {
        /// Number of positional sub-patterns.
        positional: u32,
        /// The keyword names.
        keywords: Records<'a, NameIdx, 4>,
    },
    /// The strings of a template string (earlier constants).
    Template(Records<'a, ConstIdx, 4>),
    /// An intrinsic.
    Intrinsic(Intrinsic),
}

/// One unit of a [`Blob`], read in place.
#[derive(Clone, Copy, Debug)]
pub struct UnitView<'a> {
    /// The blob.
    bytes: &'a [u8],
    /// Its index.
    index: &'a Index,
    /// This unit's part of it.
    header: Header,
    /// This unit's index in the blob.
    unit: u32,
}

impl<'a> UnitView<'a> {
    /// The unit's blob-local index, for later lookup through [`Blob::unit`].
    pub const fn index(&self) -> u32 {
        self.unit
    }

    /// The string-table index of `co_name`.
    pub const fn name(&self) -> u32 {
        self.header.name
    }

    /// The string-table index of `co_qualname`.
    pub const fn qualname(&self) -> u32 {
        self.header.qualname
    }

    /// The string-table index of `co_filename`.
    pub const fn filename(&self) -> u32 {
        self.header.filename
    }

    /// [`CodeUnit::first_line`].
    pub const fn first_line(&self) -> u32 {
        self.header.first_line
    }

    /// [`CodeUnit::flags`].
    pub const fn flags(&self) -> CodeFlags {
        CodeFlags::from_bits_retain(self.header.flags)
    }

    /// [`CodeUnit::argcount`].
    pub const fn argcount(&self) -> u32 {
        self.header.argcount
    }

    /// [`CodeUnit::posonly`].
    pub const fn posonly(&self) -> u32 {
        self.header.posonly
    }

    /// [`CodeUnit::kwonly`].
    pub const fn kwonly(&self) -> u32 {
        self.header.kwonly
    }

    /// [`CodeUnit::nlocals`].
    pub const fn nlocals(&self) -> u32 {
        self.header.nlocals
    }

    /// [`CodeUnit::framesize`].
    pub const fn framesize(&self) -> u32 {
        self.header.framesize
    }

    /// [`CodeUnit::param_base`].
    pub const fn param_base(&self) -> u32 {
        self.flags().param_base()
    }

    /// [`CodeUnit::param_count`].
    pub const fn param_count(&self) -> u32 {
        let header = self.header;
        self.flags().param_count(header.argcount, header.kwonly)
    }

    /// [`Sites::item`].
    pub const fn item_count(&self) -> u32 {
        self.header.item
    }

    /// [`CodeUnit::docstring`].
    pub const fn docstring(&self) -> Option<ConstIdx> {
        match self.header.docstring {
            NO_INDEX => None,
            index => Some(ConstIdx::new(index)),
        }
    }

    /// The table at `span`.
    fn records<T, const N: usize>(&self, span: Span) -> Records<'a, T, N> {
        self.bytes
            .get(span.at..span.at + span.len * N)
            .map_or_else(Records::empty, Records::of)
    }

    /// The code words.
    pub fn code(&self) -> Records<'a, Ins, 4> {
        self.records(self.header.code)
    }

    /// The names (`co_names`) as string-table indices.
    pub fn names(&self) -> Records<'a, u32, 4> {
        self.records(self.header.names)
    }

    /// [`CodeUnit::slot_names`].
    pub fn slot_names(&self) -> Records<'a, NameIdx, 4> {
        self.records(self.header.slot_names)
    }

    /// [`CodeUnit::virtual_tuples`].
    pub fn virtual_tuples(&self) -> Records<'a, VirtualTuple, 12> {
        self.records(self.header.virtual_tuples)
    }

    /// [`CodeUnit::membership`].
    pub fn membership(&self) -> Records<'a, MembershipRegion, 16> {
        self.records(self.header.membership)
    }

    /// [`CodeUnit::cells`].
    pub fn cells(&self) -> Records<'a, CellDesc, 9> {
        self.records(self.header.cells)
    }

    /// [`Sites::attr`].
    pub fn attr_names(&self) -> Records<'a, NameIdx, 4> {
        self.records(self.header.attr)
    }

    /// [`Sites::fields`].
    pub fn field_sites(&self) -> Records<'a, u32, 4> {
        self.records(self.header.fields)
    }

    /// [`Sites::global`].
    pub fn global_names(&self) -> Records<'a, NameIdx, 4> {
        self.records(self.header.global)
    }

    /// The call sites' keyword-name constants, [`NO_INDEX`] for none ([`Sites::call`]).
    pub fn call_kwnames(&self) -> Records<'a, u32, 4> {
        self.records(self.header.call)
    }

    /// [`Sites::iter`].
    pub fn iter_sites(&self) -> Records<'a, IterSite, 1> {
        self.records(self.header.iter)
    }

    /// [`CodeUnit::exceptions`].
    pub fn exceptions(&self) -> Records<'a, ExceptionEntry, 16> {
        self.records(self.header.exceptions)
    }

    /// The positions, when every run fits the narrow format.
    pub fn narrow_positions(&self) -> Option<Records<'a, NarrowPosition, 8>> {
        self.header
            .narrow_positions
            .then(|| self.records(self.header.positions))
    }

    /// The positions when a wide record was necessary; empty for a narrow table.
    pub fn wide_positions(&self) -> Records<'a, PositionEntry, 20> {
        if self.header.narrow_positions {
            Records::empty()
        } else {
            self.records(self.header.positions)
        }
    }

    /// [`CodeUnit::positions`].
    pub fn positions(&self) -> impl Iterator<Item = PositionEntry> + 'a {
        let first_line = self.first_line();
        self.narrow_positions()
            .unwrap_or_else(Records::empty)
            .map(move |entry| entry.entry(first_line))
            .chain(self.wide_positions())
    }

    /// [`CodeUnit::loops`].
    pub fn loops(&self) -> Records<'a, u32, 4> {
        self.records(self.header.loops)
    }

    /// [`CodeUnit::live_tops`].
    pub fn live_tops(&self) -> Records<'a, u16, 2> {
        self.records(self.header.live_tops)
    }

    /// [`crate::step_sites`] of the code words, computed when the unit was written.
    pub const fn step_sites(&self) -> StepSites {
        let [unit_steps, binary_first, binary_end] = self.header.steps;
        StepSites {
            unit_steps: unit_steps != 0,
            binary_first,
            binary_end,
        }
    }

    /// Number of constants.
    pub const fn consts_len(&self) -> usize {
        self.header.consts.len
    }

    /// The constants in order.
    pub const fn constants(&self) -> Constants<'a> {
        Constants {
            input: Reader {
                bytes: self.bytes,
                at: self.header.consts.at,
            },
            context: self.context(),
            index: 0,
            len: self.header.consts.len,
        }
    }

    /// Number of child units.
    pub const fn children_len(&self) -> usize {
        self.header.children.len
    }

    /// Child unit `index`, if there is one.
    pub fn child(&self, index: usize) -> Option<Self> {
        if index >= self.header.children.len {
            return None;
        }
        let index = self.header.children.at + index;
        self.index.view(self.bytes, index as u32)
    }

    /// What the constants of this unit may refer to.
    const fn context(&self) -> Context {
        Context {
            strings: self.index.strings,
            names: self.header.names.len,
            children: self.header.children.len,
        }
    }

    /// The unit as the compiler built it; `strings` is the blob's string table.
    fn to_unit(self, strings: &[CachedStr<'_>]) -> Result<CodeUnit, CacheError> {
        let string = |index: u32| {
            strings
                .get(index as usize)
                .copied()
                .ok_or_else(|| invalid("bad string index"))
        };
        let text = |index: u32| -> Result<Box<str>, CacheError> {
            string(index)?
                .as_str()
                .map(Box::from)
                .ok_or_else(|| invalid("malformed UTF-8"))
        };
        let mut consts = Vec::with_capacity(self.consts_len());
        for constant in self.constants() {
            consts.push(match constant? {
                ConstView::None => Constant::None,
                ConstView::Ellipsis => Constant::Ellipsis,
                ConstView::Undefined => Constant::Undefined,
                ConstView::Filename => Constant::Filename,
                ConstView::Bool(value) => Constant::Bool(value),
                ConstView::Word { bigint, value } => {
                    if bigint { Constant::BigInt(Int::Small(value)) } else { Constant::Int(Int::Small(value)) }
                }
                ConstView::Limbs {
                    bigint,
                    negative,
                    magnitude,
                } => {
                    let limbs: Vec<u32> = magnitude.collect();
                    let magnitude = Int::from_limbs(&limbs);
                    let n = if negative { magnitude.negated() } else { magnitude };
                    if bigint { Constant::BigInt(n) } else { Constant::Int(n) }
                }
                ConstView::Float(bits) => Constant::Float(bits),
                ConstView::Complex { real, imag } => Constant::Complex { real, imag },
                ConstView::Str(index) => Constant::Str(string(index)?.to_py_string()),
                ConstView::Bytes(bytes) => Constant::Bytes(bytes.into()),
                ConstView::Tuple(items) => Constant::Tuple(items.collect()),
                ConstView::FrozenSet(items) => Constant::FrozenSet(items.collect()),
                ConstView::Slice { start, stop, step } => Constant::Slice { start, stop, step },
                ConstView::Code(child) => Constant::Code(child),
                ConstView::Function(spec) => Constant::Function(spec),
                ConstView::KwNames(names) => Constant::KwNames(names.collect()),
                ConstView::DictShape(names) => Constant::DictShape(names.collect()),
                ConstView::ClassPattern {
                    positional,
                    keywords,
                } => Constant::ClassPattern(ClassPattern {
                    positional,
                    keywords: keywords.collect(),
                }),
                ConstView::Template(items) => Constant::Template(items.collect()),
                ConstView::Intrinsic(intrinsic) => Constant::Intrinsic(intrinsic),
            });
        }
        let children = (0..self.children_len())
            .map(|index| {
                self.child(index)
                    .ok_or_else(|| invalid("bad child index"))?
                    .to_unit(strings)
            })
            .collect::<Result<_, _>>()?;
        Ok(CodeUnit {
            name: text(self.name())?,
            qualname: text(self.qualname())?,
            filename: text(self.filename())?,
            first_line: self.first_line(),
            flags: self.flags(),
            argcount: self.argcount(),
            posonly: self.posonly(),
            kwonly: self.kwonly(),
            nlocals: self.nlocals(),
            framesize: self.framesize(),
            code: self.code().collect(),
            consts,
            children,
            names: self.names().map(text).collect::<Result<_, _>>()?,
            slot_names: self.slot_names().collect(),
            virtual_tuples: self.virtual_tuples().collect(),
            membership: self.membership().collect(),
            cells: self.cells().collect(),
            sites: Sites {
                attr: self.attr_names().collect(),
                fields: self.field_sites().collect(),
                global: self.global_names().collect(),
                call: self
                    .call_kwnames()
                    .map(|index| CallSite {
                        kwnames: (index != NO_INDEX).then(|| ConstIdx::new(index)),
                    })
                    .collect(),
                item: self.item_count(),
                iter: self.iter_sites().collect(),
            },
            exceptions: self.exceptions().collect(),
            positions: self.positions().collect(),
            loops: self.loops().collect(),
            docstring: self.docstring(),
            live_tops: self.live_tops().collect(),
        })
    }
}

/// The constants of a unit in order ([`UnitView::constants`]).
#[derive(Clone, Debug)]
pub struct Constants<'a> {
    /// At the next constant.
    input: Reader<'a, true>,
    /// What they may refer to.
    context: Context,
    /// The next constant's index.
    index: usize,
    /// Number of constants.
    len: usize,
}

impl<'a> Iterator for Constants<'a> {
    type Item = Result<ConstView<'a>, CacheError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index == self.len {
            return None;
        }
        let constant = self.input.constant(self.context, self.index);
        // A parse that fails here failed when the blob was indexed: stop after the error.
        self.index = if constant.is_ok() {
            self.index + 1
        } else {
            cold_path();
            self.len
        };
        Some(constant)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.len - self.index;
        (left, Some(left))
    }
}

/// A run of a blob: a byte offset and a record count (for [`Header::children`], the index of
/// the first child's header and the child count).
#[derive(Clone, Copy, Debug, Default)]
struct Span {
    /// Where it starts.
    at: usize,
    /// Number of items.
    len: usize,
}

/// Where one unit's parts lie in its blob.
#[derive(Clone, Copy, Debug, Default)]
struct Header {
    name: u32,
    qualname: u32,
    filename: u32,
    first_line: u32,
    flags: u32,
    argcount: u32,
    posonly: u32,
    kwonly: u32,
    nlocals: u32,
    framesize: u32,
    code: Span,
    names: Span,
    slot_names: Span,
    virtual_tuples: Span,
    membership: Span,
    cells: Span,
    attr: Span,
    fields: Span,
    global: Span,
    call: Span,
    item: u32,
    iter: Span,
    exceptions: Span,
    positions: Span,
    narrow_positions: bool,
    loops: Span,
    docstring: u32,
    live_tops: Span,
    /// [`StepSites`]: the unit-step flag (0 or 1), then the binary span.
    steps: [u32; 3],
    consts: Span,
    children: Span,
}

/// The blob's string table and a compact index of units, with the root first.
#[derive(Debug)]
struct Index {
    /// Number of strings.
    strings: usize,
    /// Offset of the strings' kind bytes.
    kinds_at: usize,
    /// Offset of their `u32` end offsets.
    ends_at: usize,
    /// Offset of their bytes.
    text_at: usize,
    /// `(start, first_child)` in little-endian bytes, borrowable directly from an
    /// embedded image without alignment requirements, relocations or a per-process copy.
    units: Cow<'static, [[u8; 8]]>,
}

impl Index {
    /// Parses and checks `bytes` ([`Blob::new`]).
    fn new(bytes: &[u8]) -> Result<Self, CacheError> {
        if u32::try_from(bytes.len()).is_err() {
            return Err(invalid("code blob exceeds its offset range"));
        }
        let mut input = Reader { bytes, at: 0 };
        if input.take(TAG.len())? != TAG {
            return Err(invalid("not a code cache blob"));
        }
        if input.u64()? != magic() {
            return Err(invalid("written by another x2 build"));
        }
        let strings = input.count(5)?;
        let kinds_at = input.at;
        let kinds = input.take(strings)?;
        let ends_at = input.at;
        let ends = input.take(strings * 4)?;
        let text_at = input.at;
        // Most modules contain long runs of ASCII names and literals. Validate their
        // concatenated bytes once rather than starting a separate ASCII scan per name.
        let ends = ends.as_chunks::<4>().0;
        let text = input.take(ends.last().map_or(0, |end| u32::from_le_bytes(*end) as usize))?;
        let mut start = 0;
        let mut ascii_start = 0;
        for (&kind, end) in kinds.iter().zip(ends) {
            let end = u32::from_le_bytes(*end) as usize;
            if end < start || end > text.len() {
                cold_path();
                return Err(invalid("bad string table"));
            }
            let kind = kind & !STR_INTERNED;
            if kind != STR_ASCII {
                let word = &text[start..end];
                if !text[ascii_start..start].is_ascii() || !match kind {
                    STR_TEXT => std::str::from_utf8(word).is_ok(),
                    STR_SURROGATES => py_string(word).is_ok(),
                    _ => false,
                } {
                    return Err(invalid("malformed string"));
                }
                ascii_start = end;
            }
            start = end;
        }
        if !text[ascii_start..].is_ascii() { return Err(invalid("malformed string")); }
        let mut units = vec![[0; 8]];
        Self::index_unit(&mut input, strings, &mut units, 0, 0)?;
        let index = Self { strings, kinds_at, ends_at, text_at, units: Cow::Owned(units) };
        if input.at != bytes.len() {
            return Err(invalid("trailing bytes"));
        }
        Ok(index)
    }

    /// The string table of `bytes`, the blob this indexes.
    fn strings<'a>(&self, bytes: &'a [u8]) -> impl ExactSizeIterator<Item = CachedStr<'a>> {
        let kinds = bytes
            .get(self.kinds_at..self.kinds_at + self.strings)
            .unwrap_or_default();
        let ends = bytes
            .get(self.ends_at..self.ends_at + self.strings * 4)
            .unwrap_or_default()
            .as_chunks::<4>()
            .0;
        let text = bytes.get(self.text_at..).unwrap_or_default();
        let mut start = 0;
        kinds.iter().zip(ends).map(move |(&kind, end)| {
            let end = u32::from_le_bytes(*end) as usize;
            let bytes = text.get(start..end).unwrap_or_default();
            start = end;
            cached_str(kind, bytes)
        })
    }

    /// Parses the unit at `input` into header `slot`, then its children.
    fn index_unit(
        input: &mut Reader<'_>,
        strings: usize,
        units: &mut Vec<[u8; 8]>,
        slot: usize,
        depth: usize,
    ) -> Result<(), CacheError> {
        if depth > MAX_DEPTH {
            return Err(invalid("code units nested too deeply"));
        }
        // Every unit consumes at least MIN_UNIT_BYTES, so a u32 byte range also bounds
        // the unit indices.
        let start = input.at as u32;
        let children = units.len() as u32;
        let header = input.header(children)?;
        if [header.name, header.qualname, header.filename]
            .iter()
            .any(|&id| id as usize >= strings)
        {
            return Err(invalid("bad string index"));
        }
        let mut names: Records<'_, u32, 4> = Records::of(input.spanned(header.names, 4));
        if names.any(|index| index as usize >= strings) {
            return Err(invalid("bad string index"));
        }
        let (cells, _) = input.spanned(header.cells, 9).as_chunks::<9>();
        if cells.iter().any(|cell| cell[4] & !CELL_CONST > 3) {
            return Err(invalid("bad cell source"));
        }
        if input.spanned(header.iter, 1).iter().any(|&kind| kind > 2) {
            return Err(invalid("bad iterator site"));
        }
        // Only very large caller-supplied line numbers can overflow the narrow deltas.
        if header.narrow_positions
            && header.first_line > u32::MAX - u32::from(u16::MAX) - u32::from(u8::MAX)
        {
            let rows: Records<'_, NarrowPosition, 8> =
                Records::of(input.spanned(header.positions, 8));
            for row in rows {
                if row.line != 0
                    && header
                        .first_line
                        .checked_add(u32::from(row.line) - 1 + u32::from(row.end_lines))
                        .is_none()
                {
                    return Err(invalid("narrow position line overflow"));
                }
            }
        }
        let context = Context {
            strings,
            names: header.names.len,
            children: header.children.len,
        };
        for index in 0..header.consts.len {
            input.constant(context, index)?;
        }
        let in_consts = |index: u32| index == NO_INDEX || (index as usize) < header.consts.len;
        let mut calls: Records<'_, u32, 4> = Records::of(input.spanned(header.call, 4));
        if !in_consts(header.docstring) || !calls.all(in_consts) {
            return Err(invalid("bad constant index"));
        }
        let [unit_steps, binary_first, binary_end] = header.steps;
        if unit_steps > 1 || binary_first > binary_end || binary_end as usize > header.code.len {
            return Err(invalid("bad step sites"));
        }
        units[slot][..4].copy_from_slice(&start.to_le_bytes());
        units[slot][4..].copy_from_slice(&children.to_le_bytes());
        let first = children as usize;
        units.resize(first + header.children.len, [0; 8]);
        for child in 0..header.children.len {
            Self::index_unit(input, strings, units, first + child, depth + 1)?;
        }
        Ok(())
    }

    /// Decodes a fixed header without revalidating its tables, constants or children.
    fn view<'a>(&'a self, bytes: &'a [u8], unit: u32) -> Option<UnitView<'a>> {
        let (start, children) = self.units.get(unit as usize)?.split_at(4);
        let mut input = Reader::<true> {
            bytes,
            at: u32::from_le_bytes(start.try_into().expect("start")) as usize,
        };
        let children = u32::from_le_bytes(children.try_into().expect("first child"));
        let header = input.header(children).expect("indexed unit framing");
        Some(UnitView {
            bytes,
            index: self,
            header,
            unit,
        })
    }
}

/// What a unit's constants may refer to.
#[derive(Clone, Copy, Debug)]
struct Context {
    /// Strings in the blob.
    strings: usize,
    /// The unit's names.
    names: usize,
    /// The unit's children.
    children: usize,
}

/// A fast 64-bit checksum of `bytes` (eight bytes per step; detects corruption, not
/// tampering).
pub fn checksum(bytes: &[u8]) -> u64 {
    const PRIME: u64 = 0x9e37_79b9_7f4a_7c15;
    #[inline(always)]
    const fn mix(hash: u64, word: u64) -> u64 {
        (hash ^ word).wrapping_mul(PRIME).rotate_left(29)
    }
    let mut hash = FNV_BASIS ^ (bytes.len() as u64).wrapping_mul(PRIME);
    let (words, tail) = bytes.as_chunks::<8>();
    let (groups, rest) = words.as_chunks::<4>();
    if !groups.is_empty() {
        // Independent streams hide the integer multiply latency on large blobs.
        let mut lanes = [hash; 4];
        for group in groups {
            for i in 0..4 {
                lanes[i] = mix(lanes[i], u64::from_le_bytes(group[i]));
            }
        }
        for lane in lanes { hash = mix(hash, lane); }
    }
    for word in rest { hash = mix(hash, u64::from_le_bytes(*word)); }
    let mut last = [0_u8; 8];
    last[..tail.len()].copy_from_slice(tail);
    hash = (hash ^ u64::from_le_bytes(last)).wrapping_mul(PRIME);
    hash ^ (hash >> 32)
}

/// The string table an encoding collects: each distinct string once, in first-use order.
#[derive(Default)]
struct StringTable<'u> {
    /// Each string's index.
    indices: FastMap<&'u [u8], u32>,
    /// Each string and its kind byte.
    entries: Vec<(&'u [u8], u8)>,
}

/// Name-like string constants are canonical without interning a key at execution time.
pub fn interned_literal(text: &[u8]) -> bool {
    text.iter().all(|&byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

impl<'u> StringTable<'u> {
    /// The index of `text`, added if new; `name` marks a name (always interned).
    fn add(&mut self, text: &'u [u8], name: bool) -> u32 {
        let interned = if name || interned_literal(text) { STR_INTERNED } else { 0 };
        match self.indices.entry(text) {
            Entry::Occupied(entry) => {
                let index = *entry.get();
                self.entries[index as usize].1 |= interned;
                index
            }
            Entry::Vacant(entry) => {
                let index = self.entries.len() as u32;
                let kind = if text.is_ascii() {
                    STR_ASCII
                } else if std::str::from_utf8(text).is_ok() {
                    STR_TEXT
                } else {
                    STR_SURROGATES
                };
                self.entries.push((text, kind | interned));
                *entry.insert(index)
            }
        }
    }
}

/// Encoder state: the bytes so far.
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn count(&mut self, count: usize) {
        self.u32(u32::try_from(count).expect("code unit tables fit u32 counts"));
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.count(bytes.len());
        self.0.extend_from_slice(bytes);
    }

    fn indices(&mut self, indices: impl ExactSizeIterator<Item = u32>) {
        self.count(indices.len());
        for index in indices {
            self.u32(index);
        }
    }

    fn unit<'u>(&mut self, unit: &'u CodeUnit, strings: &mut StringTable<'u>, keep_filenames: bool) {
        self.u32(strings.add(unit.name.as_bytes(), true));
        self.u32(strings.add(unit.qualname.as_bytes(), false));
        self.u32(strings.add(if keep_filenames { unit.filename.as_bytes() } else { b"" }, false));
        for value in [
            unit.first_line,
            unit.flags.bits(),
            unit.argcount,
            unit.posonly,
            unit.kwonly,
            unit.nlocals,
            unit.framesize,
        ] {
            self.u32(value);
        }
        self.indices(unit.code.iter().map(|ins| ins.bits()));
        self.indices(
            unit.names
                .iter()
                .map(|name| strings.add(name.as_bytes(), true)),
        );
        self.indices(unit.slot_names.iter().map(|name| name.raw()));
        self.count(unit.virtual_tuples.len());
        for tuple in &unit.virtual_tuples {
            self.u32(tuple.slot);
            self.u32(tuple.first);
            self.u32(tuple.len);
        }
        self.count(unit.membership.len());
        for region in &unit.membership {
            for word in region.to_words() {
                self.u32(word);
            }
        }
        self.count(unit.cells.len());
        for cell in &unit.cells {
            self.u32(cell.name.raw());
            let constant = if cell.constant { CELL_CONST } else { 0 };
            match cell.source {
                CellSource::Slot(slot) => {
                    self.u8(constant);
                    self.u32(slot);
                }
                CellSource::Closure(index) => {
                    self.u8(1 | constant);
                    self.u32(index);
                }
                CellSource::LazySlot(slot) => {
                    self.u8(2 | constant);
                    self.u32(slot);
                }
                CellSource::Value(index) => {
                    self.u8(3 | constant);
                    self.u32(index);
                }
            }
        }
        self.indices(unit.sites.attr.iter().map(|name| name.raw()));
        self.indices(unit.sites.fields.iter().copied());
        self.indices(unit.sites.global.iter().map(|name| name.raw()));
        self.indices(
            unit.sites
                .call
                .iter()
                .map(|site| site.kwnames.map_or(NO_INDEX, ConstIdx::raw)),
        );
        self.u32(unit.sites.item);
        self.count(unit.sites.iter.len());
        for site in &unit.sites.iter {
            self.u8(match site {
                IterSite::For => 0,
                IterSite::AsyncFor => 1,
                IterSite::YieldFrom => 2,
            });
        }
        self.count(unit.exceptions.len());
        for entry in &unit.exceptions {
            for value in [entry.start, entry.end, entry.target, entry.exc_dst] {
                self.u32(value);
            }
        }
        let narrow = unit
            .positions
            .iter()
            .all(|row| NarrowPosition::of(row, unit.first_line).is_some());
        self.u8(u8::from(narrow));
        self.count(unit.positions.len());
        if narrow {
            for row in &unit.positions {
                let row = NarrowPosition::of(row, unit.first_line).expect("position fits");
                self.u16(row.pc);
                self.u16(row.line);
                // The eighth byte is the in-memory record's padding: loaders copy the rows.
                self.0
                    .extend_from_slice(&[row.end_lines, row.col, row.end_col, 0]);
            }
        } else {
            for entry in &unit.positions {
                let location = entry.location;
                for value in [
                    entry.pc,
                    location.line,
                    location.end_line,
                    location.col,
                    location.end_col,
                ] {
                    self.u32(value);
                }
            }
        }
        self.indices(unit.loops.iter().copied());
        self.u32(unit.docstring.map_or(NO_INDEX, ConstIdx::raw));
        self.count(unit.live_tops.len());
        for &top in &unit.live_tops {
            self.u16(top);
        }
        let steps = crate::decode::step_sites(&unit.code);
        self.u32(u32::from(steps.unit_steps));
        self.u32(steps.binary_first);
        self.u32(steps.binary_end);
        self.count(unit.children.len());
        self.count(unit.consts.len());
        for constant in &unit.consts {
            self.constant(constant, strings);
        }
        for child in &unit.children {
            self.unit(child, strings, keep_filenames);
        }
    }

    fn constant<'u>(&mut self, constant: &'u Constant, strings: &mut StringTable<'u>) {
        match constant {
            Constant::None => self.u8(0),
            Constant::Ellipsis => self.u8(1),
            Constant::Bool(value) => {
                self.u8(2);
                self.u8(u8::from(*value));
            }
            Constant::Int(Int::Small(value)) | Constant::BigInt(Int::Small(value)) => {
                self.u8(if matches!(constant, Constant::BigInt(_)) { 20 } else { 3 });
                self.u64(*value as u64);
            }
            Constant::Int(Int::Big { negative, magnitude })
            | Constant::BigInt(Int::Big { negative, magnitude }) => {
                self.u8(if matches!(constant, Constant::BigInt(_)) { 21 } else { 4 });
                self.u8(u8::from(*negative));
                self.indices(magnitude.iter().copied());
            }
            Constant::Float(bits) => {
                self.u8(5);
                self.u64(*bits);
            }
            Constant::Complex { real, imag } => {
                self.u8(6);
                self.u64(*real);
                self.u64(*imag);
            }
            Constant::Str(text) => {
                self.u8(7);
                self.u32(strings.add(text.as_py_str().as_bytes(), false));
            }
            Constant::Bytes(bytes) => {
                self.u8(8);
                self.bytes(bytes);
            }
            Constant::Tuple(items) => {
                self.u8(9);
                self.indices(items.iter().map(|item| item.raw()));
            }
            Constant::FrozenSet(items) => {
                self.u8(10);
                self.indices(items.iter().map(|item| item.raw()));
            }
            Constant::Slice { start, stop, step } => {
                self.u8(11);
                for part in [start, stop, step] {
                    self.u32(part.raw());
                }
            }
            Constant::Code(child) => {
                self.u8(12);
                self.u32(*child);
            }
            Constant::Function(spec) => {
                // Tag 23: the same with a shared environment (slot, length, targets).
                self.u8(if spec.env.is_some() { 23 } else { 13 });
                self.u32(spec.inputs.bits());
                self.u32(spec.base);
                self.u32(spec.cells);
                if let Some(env) = &spec.env {
                    self.u32(env.slot);
                    self.u32(env.len);
                    self.indices(env.targets.iter().copied());
                }
            }
            Constant::KwNames(names) => {
                self.u8(14);
                self.indices(names.iter().map(|name| name.raw()));
            }
            Constant::ClassPattern(pattern) => {
                self.u8(15);
                self.u32(pattern.positional);
                self.indices(pattern.keywords.iter().map(|name| name.raw()));
            }
            Constant::Template(items) => {
                self.u8(16);
                self.indices(items.iter().map(|item| item.raw()));
            }
            Constant::Intrinsic(intrinsic) => {
                self.u8(17);
                self.u8(*intrinsic as u8);
            }
            Constant::Undefined => self.u8(18),
            Constant::Filename => self.u8(22),
            Constant::DictShape(names) => {
                self.u8(19);
                self.indices(names.iter().map(|name| name.raw()));
            }
        }
    }
}

/// Every [`Intrinsic`], in tag order.
pub const INTRINSICS: [Intrinsic; 35] = [
    Intrinsic::StopAsyncIteration,
    Intrinsic::PrintExpr,
    Intrinsic::TypeVar,
    Intrinsic::TypeVarWithBound,
    Intrinsic::TypeVarWithConstraints,
    Intrinsic::ParamSpec,
    Intrinsic::TypeVarTuple,
    Intrinsic::SetTypeParamDefault,
    Intrinsic::SubscriptGeneric,
    Intrinsic::TypeAlias,
    Intrinsic::JsNew,
    Intrinsic::JsDeleteProp,
    Intrinsic::JsEnumKeys,
    Intrinsic::JsConstructorResult,
    Intrinsic::JsUnwrapExc,
    Intrinsic::JsObjectRest,
    Intrinsic::JsImport,
    Intrinsic::JsControl,
    Intrinsic::JsObjectSpread,
    Intrinsic::JsObjectDefine,
    Intrinsic::JsObjectWithProto,
    Intrinsic::JsObjectAccessors,
    Intrinsic::JsAwait,
    Intrinsic::JsGetAsyncIterator,
    Intrinsic::JsImportAsync,
    Intrinsic::JsAddDisposable,
    Intrinsic::JsDispose,
    Intrinsic::JsReadonly,
    Intrinsic::JsCloseIterator,
    Intrinsic::JsDirectEval,
    Intrinsic::JsPrivate,
    Intrinsic::JsSetGlobal,
    Intrinsic::JsRegExpLiteral,
    Intrinsic::JsReferenceCall,
    Intrinsic::JsReferenceApply,
];

const _: () = {
    let mut i = 0;
    while i < INTRINSICS.len() {
        assert!(INTRINSICS[i] as usize == i);
        i += 1;
    }
};

/// The [`FunctionInputs`] bits a blob may carry.
const FUNCTION_INPUT_BITS: u32 = FunctionInputs::DEFAULTS.bits()
    | FunctionInputs::KWDEFAULTS.bits()
    | FunctionInputs::ANNOTATE.bits()
    | FunctionInputs::TYPE_PARAMS.bits();

/// `INDEXED` readers only revisit an immutable unit after the strict indexer has checked
/// every table extent and reference (at build time for an embedded image). In particular
/// constructing a view doesn't need to scan index arrays to prove their bounds again.
#[derive(Clone, Debug)]
struct Reader<'a, const INDEXED: bool = false> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a, const INDEXED: bool> Reader<'a, INDEXED> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], CacheError> {
        let end = self
            .at
            .checked_add(len)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| invalid("truncated"))?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], CacheError> {
        let rest = self.bytes.get(self.at..).unwrap_or_default();
        let (&array, _) = rest
            .split_first_chunk::<N>()
            .ok_or_else(|| invalid("truncated"))?;
        self.at += N;
        Ok(array)
    }

    fn u8(&mut self) -> Result<u8, CacheError> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32, CacheError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, CacheError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn flag(&mut self) -> Result<bool, CacheError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => {
                cold_path();
                Err(invalid("bad boolean"))
            }
        }
    }

    /// A count of items at least `item_size` bytes each, checked against the bytes left.
    #[inline]
    fn count(&mut self, item_size: usize) -> Result<usize, CacheError> {
        let count = self.u32()? as usize;
        if !INDEXED && count
            .checked_mul(item_size)
            .is_none_or(|needed| needed > self.bytes.len() - self.at)
        {
            cold_path();
            return Err(invalid("count exceeds the blob"));
        }
        Ok(count)
    }

    fn bytes(&mut self) -> Result<&'a [u8], CacheError> {
        let len = self.count(1)?;
        self.take(len)
    }

    /// A string-table index below `strings`.
    fn string(&mut self, strings: usize) -> Result<u32, CacheError> {
        let index = self.u32()?;
        if !INDEXED && index as usize >= strings {
            cold_path();
            return Err(invalid("bad string index"));
        }
        Ok(index)
    }

    /// Reads the unit's scalar fields and table spans, leaving the reader at its constants.
    fn header(&mut self, children_at: u32) -> Result<Header, CacheError> {
        let [
            name,
            qualname,
            filename,
            first_line,
            flags,
            argcount,
            posonly,
            kwonly,
            nlocals,
            framesize,
        ] = words(&self.array::<40>()?);
        let code = self.span(4)?;
        let names = self.span(4)?;
        let slot_names = self.span(4)?;
        let virtual_tuples = self.span(12)?;
        let membership = self.span(16)?;
        let cells = self.span(9)?;
        let attr = self.span(4)?;
        let fields = self.span(4)?;
        let global = self.span(4)?;
        let call = self.span(4)?;
        let item = self.u32()?;
        let iter = self.span(1)?;
        let exceptions = self.span(16)?;
        let narrow_positions = self.flag()?;
        let positions = self.span(if narrow_positions { 8 } else { 20 })?;
        let loops = self.span(4)?;
        let docstring = self.u32()?;
        let live_tops = self.span(2)?;
        let [unit_steps, binary_first, binary_end] = words(&self.array::<12>()?);
        let children = self.count(MIN_UNIT_BYTES)?;
        let nconsts = self.count(1)?;
        Ok(Header {
            name,
            qualname,
            filename,
            first_line,
            flags,
            argcount,
            posonly,
            kwonly,
            nlocals,
            framesize,
            code,
            names,
            slot_names,
            virtual_tuples,
            membership,
            cells,
            attr,
            fields,
            global,
            call,
            item,
            iter,
            exceptions,
            positions,
            narrow_positions,
            loops,
            docstring,
            live_tops,
            steps: [unit_steps, binary_first, binary_end],
            consts: Span {
                at: self.at,
                len: nconsts,
            },
            children: Span {
                at: children_at as usize,
                len: children,
            },
        })
    }

    /// A table of records of `size` bytes: its count, then the records.
    #[inline]
    fn span(&mut self, size: usize) -> Result<Span, CacheError> {
        let len = self.count(size)?;
        let at = self.at;
        // `count` checked the extent here or when indexing these same immutable bytes.
        self.at += len * size;
        Ok(Span { at, len })
    }

    /// The bytes of `span`, a table of records of `size` bytes this reader passed.
    fn spanned(&self, span: Span, size: usize) -> &'a [u8] {
        self.bytes
            .get(span.at..span.at + span.len * size)
            .unwrap_or_default()
    }

    fn records<T, const N: usize>(&mut self) -> Result<Records<'a, T, N>, CacheError> {
        let span = self.span(N)?;
        Ok(Records::of(self.spanned(span, N)))
    }

    /// Indices of constants before constant `index`.
    fn earlier(&mut self, index: usize) -> Result<Records<'a, ConstIdx, 4>, CacheError> {
        let items = self.records()?;
        if INDEXED || below(items.clone(), index, ConstIdx::index) {
            Ok(items)
        } else {
            Err(invalid("bad constant index"))
        }
    }

    /// Indices of the unit's names.
    fn names(&mut self, context: Context) -> Result<Records<'a, NameIdx, 4>, CacheError> {
        let names = self.records()?;
        if INDEXED || below(names.clone(), context.names, NameIdx::index) {
            Ok(names)
        } else {
            Err(invalid("bad name index"))
        }
    }

    /// Constant `index` of a unit whose references `context` bounds.
    fn constant(&mut self, context: Context, index: usize) -> Result<ConstView<'a>, CacheError> {
        Ok(match self.u8()? {
            0 => ConstView::None,
            1 => ConstView::Ellipsis,
            2 => ConstView::Bool(self.flag()?),
            tag @ (3 | 20) => ConstView::Word { bigint: tag == 20, value: self.u64()? as i64 },
            tag @ (4 | 21) => ConstView::Limbs {
                bigint: tag == 21,
                negative: self.flag()?,
                magnitude: self.records()?,
            },
            5 => ConstView::Float(self.u64()?),
            6 => ConstView::Complex {
                real: self.u64()?,
                imag: self.u64()?,
            },
            7 => ConstView::Str(self.string(context.strings)?),
            8 => ConstView::Bytes(self.bytes()?),
            9 => ConstView::Tuple(self.earlier(index)?),
            10 => ConstView::FrozenSet(self.earlier(index)?),
            11 => {
                let mut part = || {
                    let part = self.u32()?;
                    if !INDEXED && part as usize >= index {
                        cold_path();
                        return Err(invalid("bad constant index"));
                    }
                    Ok(ConstIdx::new(part))
                };
                ConstView::Slice {
                    start: part()?,
                    stop: part()?,
                    step: part()?,
                }
            }
            12 => {
                let child = self.u32()?;
                if !INDEXED && child as usize >= context.children {
                    cold_path();
                    return Err(invalid("bad child index"));
                }
                ConstView::Code(child)
            }
            tag @ (13 | 23) => {
                let inputs = self.u32()?;
                if !INDEXED && inputs & !FUNCTION_INPUT_BITS != 0 {
                    cold_path();
                    return Err(invalid("bad function inputs"));
                }
                let (base, cells) = (self.u32()?, self.u32()?);
                let env = if tag == 23 {
                    let (slot, len) = (self.u32()?, self.u32()?);
                    let targets: Records<'a, u32, 4> = self.records()?;
                    Some(EnvSpec { slot, len, targets: targets.collect() })
                } else {
                    None
                };
                ConstView::Function(FunctionSpec {
                    inputs: FunctionInputs::from_bits_retain(inputs),
                    base,
                    cells,
                    env,
                })
            }
            14 => ConstView::KwNames(self.names(context)?),
            15 => ConstView::ClassPattern {
                positional: self.u32()?,
                keywords: self.names(context)?,
            },
            16 => ConstView::Template(self.earlier(index)?),
            17 => {
                let tag = usize::from(self.u8()?);
                ConstView::Intrinsic(
                    *INTRINSICS
                        .get(tag)
                        .ok_or_else(|| invalid("bad intrinsic"))?,
                )
            }
            18 => ConstView::Undefined,
            22 => ConstView::Filename,
            19 => ConstView::DictShape(self.earlier(index)?),
            _ => return Err(invalid("bad constant tag")),
        })
    }
}

/// Whether every index in `items` is below `bound`.
fn below<T: Record<4>>(mut items: Records<'_, T, 4>, bound: usize, index: fn(T) -> usize) -> bool {
    items.all(|item| index(item) < bound)
}

/// A constant string from the compiler's generalised UTF-8 (surrogates allowed, overlong
/// forms and values past U+10FFFF rejected).
fn py_string(bytes: &[u8]) -> Result<PyString, CacheError> {
    let malformed = || invalid("malformed string constant");
    let mut text = PyString::new();
    let mut at = 0;
    while let Some(&lead) = bytes.get(at) {
        let (len, initial, minimum) = match lead {
            0x00..=0x7f => (1, u32::from(lead), 0),
            0xc0..=0xdf => (2, u32::from(lead & 0x1f), 0x80),
            0xe0..=0xef => (3, u32::from(lead & 0x0f), 0x800),
            0xf0..=0xf7 => (4, u32::from(lead & 0x07), 0x1_0000),
            _ => return Err(malformed()),
        };
        let tail = bytes.get(at + 1..at + len).ok_or_else(malformed)?;
        let mut code_point = initial;
        for &byte in tail {
            if byte & 0xc0 != 0x80 {
                return Err(malformed());
            }
            code_point = (code_point << 6) | u32::from(byte & 0x3f);
        }
        if code_point < minimum || code_point > 0x10_ffff {
            return Err(malformed());
        }
        text.push_code_point(code_point);
        at += len;
    }
    Ok(text)
}
