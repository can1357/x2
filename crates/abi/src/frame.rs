//! Frame header layout on the value stack (contract v1, `docs/contracts/frames-calls.md`).
//!
//! ```text
//! BASE-4  caller_base   raw *mut Value                       CallerBase
//! BASE-3  ret           raw *const Ins, low 2 bits = kind     FrameRet
//! BASE-2  func          Value: the function being run
//! BASE-1  info          raw: ret_dst u16 | flags u16 | nargs   FrameInfo
//! BASE+0… parameters, other locals, temporaries
//! ```
//!
//! The three raw words keep bit 63 clear, so the collector's linear stack scan reads them as
//! floats and never as heap pointers (F1). Every constructor here enforces that.

use core::ptr::{with_exposed_provenance, with_exposed_provenance_mut};

use crate::ins::Ins;
use crate::value::Value;

/// Slot of the caller's `BASE`, relative to `BASE`.
pub const CALLER_BASE_SLOT: isize = -4;
/// Slot of the return word ([`FrameRet`]), relative to `BASE`.
pub const RET_SLOT: isize = -3;
/// Slot of the function being run, relative to `BASE`.
pub const FUNC_SLOT: isize = -2;
/// Slot of the [`FrameInfo`] word, relative to `BASE`.
pub const INFO_SLOT: isize = -1;
/// Number of header slots below `BASE`.
pub const FRAME_HEADER_SLOTS: usize = 4;

/// Bit 63 of a raw header word, which must stay clear.
const SIGN_BIT: u64 = 1 << 63;

/// Returns `bits` unchanged after checking that it is a valid raw header word.
///
/// # Panics
/// If bit 63 is set, which would let the word alias a tagged value.
#[inline(always)]
const fn checked(bits: u64) -> u64 {
    assert!(bits & SIGN_BIT == 0, "raw frame word with bit 63 set");
    bits
}

/// Returns a stored header word unchanged. Words in header slots come only from the
/// constructors, which already checked bit 63, so decoding re-checks it in debug builds only
/// and keeps the call/return path free of a panic branch.
#[inline(always)]
const fn decoded(bits: u64) -> u64 {
    debug_assert!(bits & SIGN_BIT == 0, "raw frame word with bit 63 set");
    bits
}

/// What returning from a frame resumes: the low two bits of the [`FrameRet`] word.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum FrameKind {
    /// Return into the caller's Python code at the saved PC.
    Py = 0,
    /// Return to Rust: the frame was pushed by `vm::call` and its driver exits (F5).
    Entry = 1,
    /// A resumed generator or coroutine frame; returning copies its slots back (F8).
    Gen = 2,
    /// Reserved for continuation frames (F5).
    Cont = 3,
}

impl FrameKind {
    const MASK: u64 = 0b11;

    #[inline(always)]
    const fn from_low_bits(bits: u64) -> Self {
        match bits & Self::MASK {
            0 => Self::Py,
            1 => Self::Entry,
            2 => Self::Gen,
            _ => Self::Cont,
        }
    }
}

/// The `ret` header word: the PC to resume in the caller, with the [`FrameKind`] in its low
/// two bits (code words are 4-byte aligned, so those bits are free).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct FrameRet(u64);

impl FrameRet {
    /// Packs a resume PC and frame kind, exposing the PC's provenance. `pc` may be null for
    /// frames that never resume Python code.
    ///
    /// # Panics
    /// If the address has bit 63 set.
    #[inline(always)]
    pub fn new(pc: *const Ins, kind: FrameKind) -> Self {
        let addr = pc.expose_provenance() as u64;
        debug_assert!(addr & FrameKind::MASK == 0, "resume PC not 4-byte aligned");
        Self(checked(addr | kind as u64))
    }

    /// Packs a resume PC and frame kind like [`Self::new`], without the release-mode check.
    ///
    /// For hot frame pushes: no panic branch, so the caller needs no stack frame for it.
    ///
    /// # Safety
    /// `pc` is null or a code address below `2**63` (every mapped address on supported
    /// targets) and 4-byte aligned; debug builds assert both.
    #[inline(always)]
    pub unsafe fn new_unchecked(pc: *const Ins, kind: FrameKind) -> Self {
        let addr = pc.expose_provenance() as u64;
        debug_assert!(addr & FrameKind::MASK == 0, "resume PC not 4-byte aligned");
        Self(decoded(addr | kind as u64))
    }

    /// The frame kind.
    #[inline(always)]
    pub const fn kind(self) -> FrameKind {
        FrameKind::from_low_bits(self.0)
    }

    /// The resume PC, with the provenance exposed by [`Self::new`].
    #[inline(always)]
    pub const fn pc(self) -> *const Ins {
        with_exposed_provenance((self.0 & !FrameKind::MASK) as usize)
    }

    /// The word as stored in the `ret` slot.
    #[inline(always)]
    pub const fn to_value(self) -> Value {
        Value::from_bits(self.0)
    }

    /// Reads a word stored by [`Self::to_value`]; debug builds assert bit 63 is clear.
    #[inline(always)]
    pub const fn from_value(value: Value) -> Self {
        Self(decoded(value.to_bits()))
    }
}

/// The `caller_base` header word: the caller's `BASE`, restored on return (F4).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct CallerBase(u64);

impl CallerBase {
    /// Packs the caller's `BASE`, exposing its provenance.
    ///
    /// # Panics
    /// If the address has bit 63 set.
    #[inline(always)]
    pub fn new(base: *mut Value) -> Self {
        Self(checked(base.expose_provenance() as u64))
    }

    /// Packs the caller's `BASE` like [`Self::new`], without the release-mode check.
    ///
    /// # Safety
    /// `base` is a value-stack address below `2**63`; debug builds assert it.
    #[inline(always)]
    pub unsafe fn new_unchecked(base: *mut Value) -> Self {
        Self(decoded(base.expose_provenance() as u64))
    }

    /// The caller's `BASE`, with the provenance exposed by [`Self::new`].
    #[inline(always)]
    pub const fn base(self) -> *mut Value {
        with_exposed_provenance_mut(self.0 as usize)
    }

    /// The word as stored in the `caller_base` slot.
    #[inline(always)]
    pub const fn to_value(self) -> Value {
        Value::from_bits(self.0)
    }

    /// Reads a word stored by [`Self::to_value`]; debug builds assert bit 63 is clear.
    #[inline(always)]
    pub const fn from_value(value: Value) -> Self {
        Self(decoded(value.to_bits()))
    }
}

/// The `info` header word: `ret_dst` in bits 0–15, flags in bits 16–31, `nargs` in bits
/// 32–62. `nargs` is below `2**31`, so bit 63 is always clear.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct FrameInfo(u64);

impl FrameInfo {
    /// Largest argument count a frame can record.
    pub const MAX_NARGS: u32 = (1 << 31) - 1;

    const FLAGS_SHIFT: u32 = 16;
    const NARGS_SHIFT: u32 = 32;
    const FIELD16_MASK: u64 = 0xffff;

    /// Packs the caller register that receives the result, the vm's call flags and the
    /// number of arguments passed.
    ///
    /// # Panics
    /// If `nargs` exceeds [`Self::MAX_NARGS`]. Callers passing a `u16` count never panic, and
    /// the check compiles away for them.
    #[inline(always)]
    pub const fn new(ret_dst: u16, flags: u16, nargs: u32) -> Self {
        assert!(nargs <= Self::MAX_NARGS, "frame nargs above 2**31 - 1");
        Self(
            (ret_dst as u64)
                | ((flags as u64) << Self::FLAGS_SHIFT)
                | ((nargs as u64) << Self::NARGS_SHIFT),
        )
    }

    /// Packs the header word like [`Self::new`] from a `u16` argument count, without a
    /// release-mode check.
    ///
    /// Safe to call: a `u16` count is always below [`Self::MAX_NARGS`], so bit 63 stays clear
    /// (debug builds assert the checked form's condition anyway).
    #[inline(always)]
    pub const fn new_unchecked(ret_dst: u16, flags: u16, nargs: u16) -> Self {
        debug_assert!(
            nargs as u32 <= Self::MAX_NARGS,
            "frame nargs above 2**31 - 1"
        );
        Self(
            (ret_dst as u64)
                | ((flags as u64) << Self::FLAGS_SHIFT)
                | ((nargs as u64) << Self::NARGS_SHIFT),
        )
    }

    /// Register in the caller's frame that receives the return value (F4).
    #[inline(always)]
    pub const fn ret_dst(self) -> usize {
        (self.0 & Self::FIELD16_MASK) as usize
    }

    /// Call-protocol flags; their meaning belongs to the `vm` crate.
    #[inline(always)]
    pub const fn flags(self) -> u16 {
        ((self.0 >> Self::FLAGS_SHIFT) & Self::FIELD16_MASK) as u16
    }

    /// Number of arguments the caller passed.
    #[inline(always)]
    pub const fn nargs(self) -> usize {
        (self.0 >> Self::NARGS_SHIFT) as usize
    }

    /// The word as stored in the `info` slot.
    #[inline(always)]
    pub const fn to_value(self) -> Value {
        Value::from_bits(self.0)
    }

    /// Reads a word stored by [`Self::to_value`]; debug builds assert bit 63 is clear.
    #[inline(always)]
    pub const fn from_value(value: Value) -> Self {
        Self(decoded(value.to_bits()))
    }
}

#[cfg(test)]
mod tests {
    use core::ptr::{null, with_exposed_provenance};

    use super::{
        CALLER_BASE_SLOT, CallerBase, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind,
        FrameRet, INFO_SLOT, RET_SLOT,
    };
    use crate::ins::Ins;
    use crate::value::Value;

    #[test]
    fn header_slots_sit_directly_below_base() {
        let mut slots = [CALLER_BASE_SLOT, RET_SLOT, FUNC_SLOT, INFO_SLOT];
        slots.sort_unstable();
        assert_eq!(slots, [-4, -3, -2, -1]);
        assert_eq!(FRAME_HEADER_SLOTS as isize, -CALLER_BASE_SLOT);
    }

    #[test]
    fn info_round_trips_and_reads_as_a_float() {
        for (ret_dst, flags, nargs) in [
            (0, 0, 0),
            (u16::MAX, 0, 0),
            (0, u16::MAX, 0),
            (0, 0, FrameInfo::MAX_NARGS),
            (u16::MAX, u16::MAX, FrameInfo::MAX_NARGS),
            (17, 0x8001, 3),
        ] {
            let info = FrameInfo::new(ret_dst, flags, nargs);
            let word = info.to_value();
            assert!(word.is_float() && !word.is_heap(), "{word:?}");
            assert_eq!(word.to_bits() >> 63, 0);
            let back = FrameInfo::from_value(word);
            assert_eq!(back, info);
            assert_eq!(back.ret_dst(), usize::from(ret_dst));
            assert_eq!(back.flags(), flags);
            assert_eq!(back.nargs(), nargs as usize);
        }
    }

    #[test]
    #[should_panic(expected = "nargs above")]
    fn info_rejects_nargs_that_would_set_bit_63() {
        let _ = FrameInfo::new(0, 0, FrameInfo::MAX_NARGS + 1);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "bit 63")]
    fn reading_a_tagged_word_as_info_panics() {
        let _ = FrameInfo::from_value(Value::NONE);
    }

    #[test]
    fn ret_round_trips_pc_and_kind() {
        let code = [Ins::from_bits(0); 4];
        for (i, kind) in [
            FrameKind::Py,
            FrameKind::Entry,
            FrameKind::Gen,
            FrameKind::Cont,
        ]
        .into_iter()
        .enumerate()
        {
            let pc = code[i..].as_ptr();
            let ret = FrameRet::from_value(FrameRet::new(pc, kind).to_value());
            assert_eq!((ret.pc(), ret.kind()), (pc, kind));
            assert!(ret.to_value().is_float());
        }
        let entry = FrameRet::new(null(), FrameKind::Entry);
        assert!(entry.pc().is_null() && entry.kind() == FrameKind::Entry);
    }

    #[test]
    #[should_panic(expected = "bit 63")]
    fn ret_rejects_addresses_with_bit_63() {
        let _ = FrameRet::new(with_exposed_provenance(1 << 63), FrameKind::Py);
    }

    #[test]
    fn caller_base_round_trips() {
        let mut stack = [Value::NONE; 8];
        let base = stack[4..].as_mut_ptr();
        let word = CallerBase::new(base).to_value();
        assert!(word.is_float());
        assert_eq!(CallerBase::from_value(word).base(), base);
    }

    #[test]
    fn unchecked_constructors_match_the_checked_ones() {
        let mut stack = [Value::NONE; 8];
        let base = stack[4..].as_mut_ptr();
        let code = [Ins::from_bits(0); 2];
        // SAFETY: real stack and code addresses: aligned, below 2**63.
        let (caller, ret) = unsafe {
            (
                CallerBase::new_unchecked(base),
                FrameRet::new_unchecked(code[1..].as_ptr(), FrameKind::Cont),
            )
        };
        assert_eq!(caller, CallerBase::new(base));
        assert_eq!(ret, FrameRet::new(code[1..].as_ptr(), FrameKind::Cont));
        assert_eq!(
            FrameInfo::new_unchecked(u16::MAX, 3, u16::MAX),
            FrameInfo::new(u16::MAX, 3, u32::from(u16::MAX))
        );
    }
}
