//! Snapshot records and 64-bit snapshot entries (jit-ir.md §5).

use crate::ir::{IrBuf, IrRef};

/// Snapshot flag: the interpreter state is already in memory (after `CALLG`); an exit restores
/// nothing and resumes at the published `(th.pc, th.base)`.
pub const SNAP_SYNC: u8 = 0x01;

/// A root loop's guard that a dict lookup missed.
///
/// The lookup is an exact `dict.get` or a dict subclass subscript that ran `__missing__`. A hot
/// exit through this guard can replace a warm-up trace
/// once; restoring the snapshot is unchanged.
pub const SNAP_DICT_GET_MISS: u8 = 0x02;

/// A guard that a value the trace loaded still is what it was at recording.
///
/// The value is the divisor of a `//` or `%` (`record::divisor`) or the key-filter bit of
/// an absent JS key (`record::js`). Hot exits through it mean
/// the value varies: the site stops speculating, and a root loop is recorded again once;
/// restoring the snapshot is unchanged.
pub const SNAP_SPECULATED: u8 = 0x80;

/// A guard that a helper did not decline (its result is not `MISSING`).
///
/// The helper's `MISSING` only means it declined these inputs (the interpreter re-executes
/// the instruction): a side trace starting at that exit records the same call, so the engine
/// grows no start chain there and unlinks a side trace whose start keeps declining
/// (jit.md §10.5); restoring the snapshot is unchanged.
pub const SNAP_DECLINED: u8 = 0x08;

/// The exit resumes inside running generator frames (ADR 0117, jit-ir.md §5.8).
///
/// The generator
/// markers, which come first, are followed by the function frame markers of the frames
/// inlined above the innermost generator body, whose value entries are value-stack slots. The
/// exit pushes each generator's `GEN` frame as its consumer's resume would (the marker's `aux`
/// is the consumer's A, its data word's flags the frame's `FrameInfo` flags), then the
/// function frames above them.
pub const SNAP_GEN_RUNNING: u8 = 0x04;

/// The snapshot of a branch's outcome guard: the exit resumes at the successor the trace did
/// not take (`record::control`, `record::js`). A guard on the hit or miss of a JS collection
/// probe, which the program branches on, takes it too, resuming before the probing call
/// (`record::access`).
///
/// Side traces of these exits are the other paths through the loop body, bounded by the tree's
/// side budget, not more variants of one access: the per-site side cap
/// (`MAX_SITE_SIDES`) does not count them. Restoring the snapshot is unchanged.
pub const SNAP_BRANCH: u8 = 0x10;

/// The state an exit through one snapshot restores (jit-ir.md §5.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(C)]
pub struct SnapShot {
    /// First word of this snapshot in the snapshot map.
    pub mapofs: u32,
    /// Words of the map (entries plus two per frame marker).
    pub nent: u16,
    /// First instruction covered: guards at refs from here until the next snapshot use it.
    pub ins: IrRef,
    /// Resume pc: word offset of the guarded instruction in the innermost frame's code.
    pub pc: u32,
    /// Highest slot extent (exclusive) over all frames, relative to the loop BASE.
    pub topslot: u16,
    /// Inlined frames in this snapshot.
    pub depth: u8,
    /// `SNAP_*` flags.
    pub flags: u8,
    /// Exits taken through this snapshot (runtime counter).
    pub count: u32,
    /// Machine-code offset of the covered code (set by the assembler).
    pub mcofs: u32,
}

impl SnapShot {
    /// True for `SNAP_SYNC` snapshots.
    pub const fn is_sync(&self) -> bool {
        self.flags & SNAP_SYNC != 0
    }
}

/// One 64-bit snapshot map word (jit-ir.md §5.2).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Default)]
#[repr(transparent)]
pub struct SnapEntry(pub u64);

impl SnapEntry {
    /// Flag: the slot already holds the value.
    pub const NORESTORE: u8 = 0x01;
    /// Flag: a frame marker (the next map word is its [`FrameData`]).
    pub const FRAME: u8 = 0x02;
    /// Flag: the ref is a sunk allocation, materialised by the exit.
    pub const SINK: u8 = 0x04;
    /// Flag (with [`Self::FRAME`]): a generator marker; the ref is the generator object and the
    /// value entries after it are its image slots (jit-ir.md §5.8).
    pub const GEN: u8 = 0x08;
    /// Flag: a deferred store (jit-ir.md §5.10): the exit writes the value into a field or
    /// inline slot of the object in `aux`; the slot bits hold the [`StoreTarget`] code.
    pub const STORE: u8 = 0x10;
    /// Flag: the `i64` ref carries a signed 32-bit integer in its low 32 bits (upper 32 bits
    /// are unspecified); exits sign-extend the low 32 bits and box as an immediate int without
    /// allocating.
    pub const I32: u8 = 0x20;
    /// Highest slot number an entry can hold.
    pub const SLOT_MAX: u32 = (1 << 24) - 1;

    /// A value entry: slot `slot` (relative to the loop BASE) holds `value`.
    pub const fn new(slot: u32, value: IrRef, flags: u8) -> Self {
        Self(value.0 as u64 | ((flags as u64) << 16) | (((slot & Self::SLOT_MAX) as u64) << 24))
    }

    /// The first word of a frame marker: the callee's BASE, callee constant, and result
    /// register. For a fresh function the constant is its code; immediately after the
    /// data word a normal value entry restores the function in the callee's `FUNC_SLOT`.
    pub const fn frame(base_slot: u32, function: IrRef, ret_dst: u16) -> Self {
        Self(Self::new(base_slot, function, Self::FRAME).0 | ((ret_dst as u64) << 48))
    }

    /// The first word of a generator marker for generator object `g` (jit-ir.md §5.8); the
    /// next map word is a [`FrameData`] `(resume, 0, image_top)`.
    pub const fn generator(g: IrRef) -> Self {
        Self::new(0, g, Self::FRAME | Self::GEN)
    }

    /// [`Self::generator`] with the consuming instruction's A, `ret_dst`, in the `aux` field
    /// (the register its resume's `GEN` frame delivers to; used by [`SNAP_GEN_RUNNING`]
    /// snapshots).
    pub const fn consumed_generator(g: IrRef, ret_dst: u16) -> Self {
        Self(Self::generator(g).0 | ((ret_dst as u64) << 48))
    }

    /// The IR ref of the value (the function for a frame marker).
    pub const fn value(self) -> IrRef {
        IrRef(self.0 as u16)
    }

    /// The flag byte.
    pub const fn flags(self) -> u8 {
        (self.0 >> 16) as u8
    }

    /// The slot relative to the loop BASE (the callee BASE for a frame marker).
    pub const fn slot(self) -> u32 {
        ((self.0 >> 24) as u32) & Self::SLOT_MAX
    }

    /// The `aux` field: `ret_dst` of a frame marker (of a generator marker, its consumer's A:
    /// [`Self::consumed_generator`]), the object of a deferred store, else 0.
    pub const fn aux(self) -> u16 {
        (self.0 >> 48) as u16
    }

    /// True for a frame marker.
    pub const fn is_frame(self) -> bool {
        self.flags() & Self::FRAME != 0
    }

    /// A deferred store (jit-ir.md §5.10): the exit writes `value` into `target` of `object`.
    pub const fn store(object: IrRef, target: StoreTarget, value: IrRef) -> Self {
        Self(Self::new(target.code(), value, Self::STORE).0 | ((object.0 as u64) << 48))
    }

    /// True for a deferred store.
    pub const fn is_store(self) -> bool {
        self.flags() & Self::STORE != 0
    }

    /// True when the `i64` ref holds a signed 32-bit integer in its low 32 bits.
    pub const fn is_i32(self) -> bool {
        self.flags() & Self::I32 != 0
    }

    /// The object of a deferred store.
    pub const fn store_object(self) -> IrRef {
        IrRef(self.aux())
    }

    /// The target of a deferred store.
    pub const fn store_target(self) -> StoreTarget {
        StoreTarget::from_code(self.slot())
    }

    /// True for a generator marker.
    pub const fn is_gen(self) -> bool {
        self.flags() & (Self::FRAME | Self::GEN) == Self::FRAME | Self::GEN
    }

    /// True when the slot need not be written.
    pub const fn is_norestore(self) -> bool {
        self.flags() & Self::NORESTORE != 0
    }

    /// True for a sunk allocation.
    pub const fn is_sink(self) -> bool {
        self.flags() & Self::SINK != 0
    }

    /// This entry with flag bits `flags` set.
    pub const fn with_flags(self, flags: u8) -> Self {
        Self(self.0 | ((flags as u64) << 16))
    }

    /// This entry with its value replaced by `value`.
    pub const fn with_value(self, value: IrRef) -> Self {
        Self((self.0 & !0xffff) | value.0 as u64)
    }
}

/// A word offset into a snapshot map. Does not borrow the map between steps, so
/// a pass can inspect the IR and then replace the entry it just visited.
#[derive(Default)]
pub(crate) struct Cursor(usize);

impl Cursor {
    /// The next record's word offset and first word. A frame's second word is
    /// opaque data even when its resume pc looks like a ref or another marker.
    pub(crate) fn next<'a>(&mut self, map: &'a [SnapEntry]) -> Option<(usize, &'a SnapEntry)> {
        let index = self.0;
        let entry = map.get(index)?;
        self.0 += if entry.is_frame() { 2 } else { 1 };
        Some((index, entry))
    }
}

/// Snapshot records with their word offsets, including markers but not their data words.
pub fn records(map: &[SnapEntry]) -> impl Iterator<Item = (usize, &SnapEntry)> {
    let mut cursor = Cursor::default();
    core::iter::from_fn(move || cursor.next(map))
}

/// Mutable record heads, including frame and generator markers.
pub fn records_mut(map: &mut [SnapEntry]) -> impl Iterator<Item = &mut SnapEntry> {
    let mut words = map.iter_mut();
    core::iter::from_fn(move || {
        let entry = words.next()?;
        if entry.is_frame() {
            words.next();
        }
        Some(entry)
    })
}

/// Value and deferred-store entries, skipping markers and their data words.
pub(crate) fn values(map: &[SnapEntry]) -> impl Iterator<Item = &SnapEntry> {
    records(map).filter_map(|(_, entry)| (!entry.is_frame()).then_some(entry))
}

/// Where a deferred store writes into its object (jit-ir.md §5.10).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum StoreTarget {
    /// A field (`FSTORE` through `FREF obj field`), by field id.
    Field(u16),
    /// Instance inline value `i` (`ISTORE` through `IREF obj i`).
    Inline(u16),
    /// Generator image slot `k` (`ASTORE` through `AREF (FREF g gen.image) KI64 k`; its value
    /// is a sunk allocation, jit-ir.md §11.4).
    Image(u16),
    /// Dict entry value word `w` (`ASTORE` through `AREF (FLOAD d dict.entries) KI64 w`).
    DictWord(u16),
    /// Direct value slot in the trailing array of a shape-guarded compact dict.
    DictInline(u16),
}

impl StoreTarget {
    /// Bit 16 of the code marks an inline value.
    const INLINE: u32 = 1 << 16;
    /// Bit 17 of the code marks a generator image slot.
    const IMAGE: u32 = 1 << 17;
    /// Bit 18 of the code marks a dict entry value word.
    const DICT_WORD: u32 = 1 << 18;
    const DICT_INLINE: u32 = 1 << 19;

    /// The entry's slot bits for this target.
    pub const fn code(self) -> u32 {
        match self {
            Self::Field(field) => field as u32,
            Self::Inline(index) => Self::INLINE | index as u32,
            Self::Image(slot) => Self::IMAGE | slot as u32,
            Self::DictWord(word) => Self::DICT_WORD | word as u32,
            Self::DictInline(slot) => Self::DICT_INLINE | slot as u32,
        }
    }

    /// The target of slot bits `code`.
    pub const fn from_code(code: u32) -> Self {
        if code & Self::DICT_INLINE != 0 {
            Self::DictInline(code as u16)
        } else if code & Self::DICT_WORD != 0 {
            Self::DictWord(code as u16)
        } else if code & Self::IMAGE != 0 {
            Self::Image(code as u16)
        } else if code & Self::INLINE != 0 {
            Self::Inline(code as u16)
        } else {
            Self::Field(code as u16)
        }
    }
}

/// The second word of a frame marker: where and how the caller resumes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, Default)]
#[repr(transparent)]
pub struct FrameData(pub u64);

impl FrameData {
    /// Packs the caller's resume pc (a word offset in the caller's code, the word after the
    /// call's X word), the `FrameInfo` flags and the argument count.
    pub const fn new(resume: u32, flags: u16, nargs: u16) -> Self {
        Self(resume as u64 | ((flags as u64) << 32) | ((nargs as u64) << 48))
    }

    /// The caller's resume pc.
    pub const fn resume(self) -> u32 {
        self.0 as u32
    }

    /// The `FrameInfo` flags.
    pub const fn flags(self) -> u16 {
        (self.0 >> 32) as u16
    }

    /// The argument count.
    pub const fn nargs(self) -> u16 {
        (self.0 >> 48) as u16
    }
}

/// The loop-frame pc published to `th.pc` before the instruction at `r` may allocate, raise or
/// collect.
///
/// See jit-ir.md §6, §5.7, §5.8: the pc of its snapshot; inside inlined function frames
/// the loop frame's call instruction (the outermost marker's `resume - 1`); inside an inlined
/// generator body the consumer's `ITER_NEXT` (the marker's `resume`). Before the first
/// snapshot (a side trace's head replaying its parent's sunk objects) the trace is at its
/// start, inlined frames included, which snapshot 0 records; the start pc without one.
pub fn published_pc(buf: &IrBuf, r: IrRef) -> u32 {
    let n = buf.snapshot_at(r).unwrap_or(0);
    if buf.snaps().is_empty() {
        return buf.start_pc;
    }
    root_pc(buf.snaps()[n as usize].pc, buf.snap_entries(n))
}

/// Root-frame word offset represented by an existing snapshot or a copied map.
pub(crate) fn root_pc(pc: u32, entries: &[SnapEntry]) -> u32 {
    match entries.iter().position(|entry| entry.is_frame()) {
        Some(marker) => {
            let data = FrameData(entries.get(marker + 1).map_or(0, |word| word.0));
            if entries[marker].is_gen() {
                data.resume()
            } else {
                data.resume().saturating_sub(1)
            }
        }
        None => pc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_fields() {
        let entry = SnapEntry::new(70_000, IrRef(0x8005), SnapEntry::NORESTORE);
        assert_eq!(entry.slot(), 70_000);
        assert_eq!(entry.value(), IrRef(0x8005));
        assert!(entry.is_norestore() && !entry.is_frame() && !entry.is_sink());
        assert_eq!(entry.aux(), 0);
        let sunk = entry.with_flags(SnapEntry::SINK).with_value(IrRef(0x8009));
        assert!(sunk.is_sink() && sunk.is_norestore());
        assert_eq!(sunk.value(), IrRef(0x8009));
        assert_eq!(sunk.slot(), 70_000);
    }

    #[test]
    fn frame_marker() {
        let marker = SnapEntry::frame(12, IrRef(0x7ff0), 3);
        assert!(marker.is_frame());
        assert_eq!(marker.slot(), 12);
        assert_eq!(marker.value(), IrRef(0x7ff0));
        assert_eq!(marker.aux(), 3);
        let data = FrameData::new(41, 0x2, 2);
        assert_eq!((data.resume(), data.flags(), data.nargs()), (41, 2, 2));
    }
}
