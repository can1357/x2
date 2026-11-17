//! Snapshot records and 64-bit snapshot entries (jit-ir.md §5).

use crate::ir::IrRef;

/// Snapshot flag: the interpreter state is already in memory (after `CALLG`); an exit restores
/// nothing and resumes at the published `(th.pc, th.base)`.
pub const SNAP_SYNC: u8 = 0x01;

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
    /// Highest slot number an entry can hold.
    pub const SLOT_MAX: u32 = (1 << 24) - 1;

    /// A value entry: slot `slot` (relative to the loop BASE) holds `value`.
    pub const fn new(slot: u32, value: IrRef, flags: u8) -> Self {
        Self(
            value.0 as u64
                | ((flags as u64) << 16)
                | (((slot & Self::SLOT_MAX) as u64) << 24),
        )
    }

    /// The first word of a frame marker: the callee's BASE at slot `base_slot`, the callee
    /// function `function` (a `KOBJ`), the caller register `ret_dst` that receives the result.
    pub const fn frame(base_slot: u32, function: IrRef, ret_dst: u16) -> Self {
        Self(Self::new(base_slot, function, Self::FRAME).0 | ((ret_dst as u64) << 48))
    }

    /// The first word of a generator marker for generator object `g` (jit-ir.md §5.8); the
    /// next map word is a [`FrameData`] `(resume, 0, image_top)`.
    pub const fn generator(g: IrRef) -> Self {
        Self::new(0, g, Self::FRAME | Self::GEN)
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

    /// The `aux` field: `ret_dst` of a frame marker, else 0.
    pub const fn aux(self) -> u16 {
        (self.0 >> 48) as u16
    }

    /// True for a frame marker.
    pub const fn is_frame(self) -> bool {
        self.flags() & Self::FRAME != 0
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
