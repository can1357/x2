//! The on-disk form of a [`CodeUnit`] (PLAN.md §2.6): little-endian, canonical words only,
//! never quickened state.
//!
//! A blob is `b"X2CO"`, the 64-bit [`magic`] (the format version and a hash of the opcode
//! table, so a build with other opcodes never accepts a stale blob), then the root unit:
//!
//! - strings: `u32` byte length and UTF-8 bytes (constant strings: the compiler's generalised
//!   UTF-8, lone surrogates as three-byte sequences);
//! - scalars: `name`, `qualname`, `filename`, then `first_line`, `flags`, `argcount`,
//!   `posonly`, `kwonly`, `nlocals`, `framesize` as `u32`;
//! - sequences, each a `u32` count then the items: the code words, the constants (a tag
//!   byte and its payload), the child units (recursively), the names, the slot names, the
//!   cells, the sites (attribute and global names, call sites, the item count, iterator
//!   kinds), the exception table, the position table, the loop headers;
//! - the docstring index (a presence byte and a `u32`) and the live-top table (`u16`s).
//!
//! [`decode`] trusts nothing: every length is checked against the bytes left before
//! anything is allocated, nesting is bounded, strings must be well formed, and the decoded
//! tree must pass [`crate::verify`] (mandatory for anything loaded from disk). Any failure
//! is a [`CacheError`]; decoding never panics. [`decode_unverified`] is the same parse
//! without the verifier, for bytes whose integrity is established otherwise ([`checksum`]).

use std::fmt;
use std::sync::LazyLock;

use abi::{Ins, Op};
use frontend::ast::PyString;

use crate::code::{
    CallSite, CellDesc, CellSource, ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant,
    ExceptionEntry, FunctionInputs, FunctionSpec, Int, Intrinsic, IterSite, Location, NameIdx,
    PositionEntry, Sites,
};

/// Version of this serialised form, part of [`magic`].
///
/// The code cache shares entries between every x2 build with the same magic and decodes them
/// without verifying again (ADR 0033). Edits to the compiler's, front end's, `abi`'s and
/// `unicode`'s sources change [`magic`] by themselves (the build script hashes them); bump this
/// for a deliberate format change.
pub const FORMAT_VERSION: u32 = 2;

/// The first bytes of every blob.
const TAG: [u8; 4] = *b"X2CO";

/// Deepest nesting of child units accepted (the compiler's own nesting limit is lower).
const MAX_DEPTH: usize = 256;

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
/// It covers [`FORMAT_VERSION`], every opcode's byte, mnemonic, operand layout and canonical
/// opcode, and `X2_CODEGEN_HASH` (the build script's hash of this crate's, the front end's,
/// `abi`'s and `unicode`'s sources): any edit to that code changes it.
pub fn magic() -> u64 {
    *MAGIC
}

/// [`magic`], computed once.
static MAGIC: LazyLock<u64> = LazyLock::new(|| {
    let mut hash = fnv1a(FNV_BASIS, &FORMAT_VERSION.to_le_bytes());
    hash = fnv1a(hash, env!("X2_CODEGEN_HASH").as_bytes());
    for &op in Op::ALL {
        hash = fnv1a(hash, &[op as u8, op.canonical() as u8]);
        hash = fnv1a(hash, op.name().as_bytes());
        hash = fnv1a(hash, format!("{:?}", op.info()).as_bytes());
    }
    hash
});

/// Serialises `unit` (and its children) into a blob [`decode`] accepts.
pub fn encode(unit: &CodeUnit) -> Vec<u8> {
    let mut out = Writer(Vec::with_capacity(64 + unit.code.len() * 8));
    out.0.extend_from_slice(&TAG);
    out.u64(magic());
    out.unit(unit);
    out.0
}

/// Deserialises a blob [`encode`] produced and verifies the result.
///
/// # Errors
/// A [`CacheError`] for a wrong tag or magic, truncated or trailing bytes, any malformed
/// field, or a unit the verifier rejects.
pub fn decode(bytes: &[u8]) -> Result<CodeUnit, CacheError> {
    let unit = decode_unverified(bytes)?;
    crate::verify(&unit).map_err(|error| invalid(error.to_string()))?;
    Ok(unit)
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
    let mut input = Reader { bytes, at: 0 };
    if input.take(TAG.len())? != TAG {
        return Err(invalid("not a code cache blob"));
    }
    if input.u64()? != magic() {
        return Err(invalid("written by another x2 build"));
    }
    let unit = input.unit(0)?;
    if input.at != bytes.len() {
        return Err(invalid("trailing bytes"));
    }
    Ok(unit)
}

/// A fast 64-bit checksum of `bytes` (eight bytes per step; detects corruption, not
/// tampering).
pub fn checksum(bytes: &[u8]) -> u64 {
    const MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;
    let (words, tail) = bytes.as_chunks::<8>();
    let mut hash = FNV_BASIS ^ (bytes.len() as u64).wrapping_mul(MULTIPLIER);
    for word in words {
        hash = (hash ^ u64::from_le_bytes(*word))
            .wrapping_mul(MULTIPLIER)
            .rotate_left(29);
    }
    let mut last = [0_u8; 8];
    last[..tail.len()].copy_from_slice(tail);
    hash = (hash ^ u64::from_le_bytes(last)).wrapping_mul(MULTIPLIER);
    hash ^ (hash >> 32)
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

    fn unit(&mut self, unit: &CodeUnit) {
        self.bytes(unit.name.as_bytes());
        self.bytes(unit.qualname.as_bytes());
        self.bytes(unit.filename.as_bytes());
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
        self.count(unit.consts.len());
        for constant in &unit.consts {
            self.constant(constant);
        }
        self.count(unit.children.len());
        for child in &unit.children {
            self.unit(child);
        }
        self.count(unit.names.len());
        for name in &unit.names {
            self.bytes(name.as_bytes());
        }
        self.indices(unit.slot_names.iter().map(|name| name.raw()));
        self.count(unit.cells.len());
        for cell in &unit.cells {
            self.u32(cell.name.raw());
            match cell.source {
                CellSource::Slot(slot) => {
                    self.u8(0);
                    self.u32(slot);
                }
                CellSource::Closure(index) => {
                    self.u8(1);
                    self.u32(index);
                }
            }
        }
        self.indices(unit.sites.attr.iter().map(|name| name.raw()));
        self.indices(unit.sites.global.iter().map(|name| name.raw()));
        self.count(unit.sites.call.len());
        for site in &unit.sites.call {
            self.optional(site.kwnames.map(ConstIdx::raw));
        }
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
        self.count(unit.positions.len());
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
        self.indices(unit.loops.iter().copied());
        self.optional(unit.docstring.map(ConstIdx::raw));
        self.count(unit.live_tops.len());
        for &top in &unit.live_tops {
            self.u16(top);
        }
    }

    fn optional(&mut self, value: Option<u32>) {
        match value {
            Some(value) => {
                self.u8(1);
                self.u32(value);
            }
            None => self.u8(0),
        }
    }

    fn constant(&mut self, constant: &Constant) {
        match constant {
            Constant::None => self.u8(0),
            Constant::Ellipsis => self.u8(1),
            Constant::Bool(value) => {
                self.u8(2);
                self.u8(u8::from(*value));
            }
            Constant::Int(Int::Small(value)) => {
                self.u8(3);
                self.u64(*value as u64);
            }
            Constant::Int(Int::Big {
                negative,
                magnitude,
            }) => {
                self.u8(4);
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
                self.bytes(text.as_py_str().as_bytes());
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
                self.u8(13);
                self.u32(spec.inputs.bits());
                self.u32(spec.base);
                self.u32(spec.cells);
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
                self.u8(INTRINSICS
                    .iter()
                    .position(|known| known == intrinsic)
                    .expect("every intrinsic is listed") as u8);
            }
        }
    }
}

/// Every [`Intrinsic`], in tag order.
pub const INTRINSICS: [Intrinsic; 10] = [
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
];

/// The [`FunctionInputs`] bits a blob may carry.
const FUNCTION_INPUT_BITS: u32 = FunctionInputs::DEFAULTS.bits()
    | FunctionInputs::KWDEFAULTS.bits()
    | FunctionInputs::ANNOTATE.bits()
    | FunctionInputs::TYPE_PARAMS.bits();

/// Decoder state over untrusted bytes.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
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
        let bytes = self.take(N)?;
        let mut array = [0; N];
        array.copy_from_slice(bytes);
        Ok(array)
    }

    fn u8(&mut self) -> Result<u8, CacheError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, CacheError> {
        Ok(u16::from_le_bytes(self.array()?))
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
            _ => Err(invalid("bad boolean")),
        }
    }

    /// A count of items at least `item_size` bytes each, checked against the bytes left.
    fn count(&mut self, item_size: usize) -> Result<usize, CacheError> {
        let count = self.u32()? as usize;
        let left = self.bytes.len() - self.at;
        if count
            .checked_mul(item_size)
            .is_none_or(|needed| needed > left)
        {
            return Err(invalid("count exceeds the blob"));
        }
        Ok(count)
    }

    fn bytes(&mut self) -> Result<&'a [u8], CacheError> {
        let len = self.count(1)?;
        self.take(len)
    }

    fn text(&mut self) -> Result<Box<str>, CacheError> {
        std::str::from_utf8(self.bytes()?)
            .map(Box::from)
            .map_err(|_| invalid("malformed UTF-8"))
    }

    fn indices(&mut self) -> Result<Vec<u32>, CacheError> {
        let count = self.count(4)?;
        (0..count).map(|_| self.u32()).collect()
    }

    fn optional(&mut self) -> Result<Option<u32>, CacheError> {
        if self.flag()? {
            Ok(Some(self.u32()?))
        } else {
            Ok(None)
        }
    }

    fn unit(&mut self, depth: usize) -> Result<CodeUnit, CacheError> {
        if depth > MAX_DEPTH {
            return Err(invalid("code units nested too deeply"));
        }
        let name = self.text()?;
        let qualname = self.text()?;
        let filename = self.text()?;
        let first_line = self.u32()?;
        let flags = CodeFlags::from_bits_retain(self.u32()?);
        let argcount = self.u32()?;
        let posonly = self.u32()?;
        let kwonly = self.u32()?;
        let nlocals = self.u32()?;
        let framesize = self.u32()?;
        let count = self.count(4)?;
        let code = (0..count)
            .map(|_| self.u32().map(Ins::from_bits))
            .collect::<Result<_, _>>()?;
        let count = self.count(1)?;
        let consts = (0..count)
            .map(|_| self.constant())
            .collect::<Result<_, _>>()?;
        let count = self.count(1)?;
        let children = (0..count)
            .map(|_| self.unit(depth + 1))
            .collect::<Result<_, _>>()?;
        let count = self.count(4)?;
        let names = (0..count).map(|_| self.text()).collect::<Result<_, _>>()?;
        let slot_names = names_of(self.indices()?);
        let count = self.count(9)?;
        let cells = (0..count)
            .map(|_| {
                let name = NameIdx::new(self.u32()?);
                let source = match self.u8()? {
                    0 => CellSource::Slot(self.u32()?),
                    1 => CellSource::Closure(self.u32()?),
                    _ => return Err(invalid("bad cell source")),
                };
                Ok(CellDesc { name, source })
            })
            .collect::<Result<_, _>>()?;
        let attr = names_of(self.indices()?);
        let global = names_of(self.indices()?);
        let count = self.count(1)?;
        let call = (0..count)
            .map(|_| {
                Ok(CallSite {
                    kwnames: self.optional()?.map(ConstIdx::new),
                })
            })
            .collect::<Result<_, _>>()?;
        let item = self.u32()?;
        let count = self.count(1)?;
        let iter = (0..count)
            .map(|_| match self.u8()? {
                0 => Ok(IterSite::For),
                1 => Ok(IterSite::AsyncFor),
                2 => Ok(IterSite::YieldFrom),
                _ => Err(invalid("bad iterator site")),
            })
            .collect::<Result<_, _>>()?;
        let count = self.count(16)?;
        let exceptions = (0..count)
            .map(|_| {
                Ok(ExceptionEntry {
                    start: self.u32()?,
                    end: self.u32()?,
                    target: self.u32()?,
                    exc_dst: self.u32()?,
                })
            })
            .collect::<Result<_, _>>()?;
        let count = self.count(20)?;
        let positions = (0..count)
            .map(|_| {
                Ok(PositionEntry {
                    pc: self.u32()?,
                    location: Location {
                        line: self.u32()?,
                        end_line: self.u32()?,
                        col: self.u32()?,
                        end_col: self.u32()?,
                    },
                })
            })
            .collect::<Result<_, _>>()?;
        let loops = self.indices()?;
        let docstring = self.optional()?.map(ConstIdx::new);
        let count = self.count(2)?;
        let live_tops = (0..count).map(|_| self.u16()).collect::<Result<_, _>>()?;
        Ok(CodeUnit {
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
            consts,
            children,
            names,
            slot_names,
            cells,
            sites: Sites {
                attr,
                global,
                call,
                item,
                iter,
            },
            exceptions,
            positions,
            loops,
            docstring,
            live_tops,
        })
    }

    fn constant(&mut self) -> Result<Constant, CacheError> {
        Ok(match self.u8()? {
            0 => Constant::None,
            1 => Constant::Ellipsis,
            2 => Constant::Bool(self.flag()?),
            3 => Constant::Int(Int::Small(self.u64()? as i64)),
            4 => {
                let negative = self.flag()?;
                let magnitude = Int::from_limbs(&self.indices()?);
                Constant::Int(if negative {
                    magnitude.negated()
                } else {
                    magnitude
                })
            }
            5 => Constant::Float(self.u64()?),
            6 => Constant::Complex {
                real: self.u64()?,
                imag: self.u64()?,
            },
            7 => Constant::Str(py_string(self.bytes()?)?),
            8 => Constant::Bytes(self.bytes()?.into()),
            9 => Constant::Tuple(constants_of(self.indices()?)),
            10 => Constant::FrozenSet(constants_of(self.indices()?)),
            11 => Constant::Slice {
                start: ConstIdx::new(self.u32()?),
                stop: ConstIdx::new(self.u32()?),
                step: ConstIdx::new(self.u32()?),
            },
            12 => Constant::Code(self.u32()?),
            13 => {
                let inputs = self.u32()?;
                if inputs & !FUNCTION_INPUT_BITS != 0 {
                    return Err(invalid("bad function inputs"));
                }
                Constant::Function(FunctionSpec {
                    inputs: FunctionInputs::from_bits_retain(inputs),
                    base: self.u32()?,
                    cells: self.u32()?,
                })
            }
            14 => Constant::KwNames(names_of(self.indices()?).into()),
            15 => Constant::ClassPattern(ClassPattern {
                positional: self.u32()?,
                keywords: names_of(self.indices()?).into(),
            }),
            16 => Constant::Template(constants_of(self.indices()?)),
            17 => {
                let tag = usize::from(self.u8()?);
                Constant::Intrinsic(
                    *INTRINSICS
                        .get(tag)
                        .ok_or_else(|| invalid("bad intrinsic"))?,
                )
            }
            _ => return Err(invalid("bad constant tag")),
        })
    }
}

/// Raw indices as [`NameIdx`]es.
fn names_of(indices: Vec<u32>) -> Vec<NameIdx> {
    indices.into_iter().map(NameIdx::new).collect()
}

/// Raw indices as [`ConstIdx`]es.
fn constants_of(indices: Vec<u32>) -> Box<[ConstIdx]> {
    indices.into_iter().map(ConstIdx::new).collect()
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
