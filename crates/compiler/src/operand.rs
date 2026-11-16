//! Typed instruction operands: what each field of an instruction holds before encoding.
//!
//! The emitter checks every operand against the role the opcode table declares for its
//! field, so a register can never land in a constant field or a site of the wrong kind.

use abi::SiteKind;

use crate::code::{CellIdx, ConstIdx, NameIdx};

/// A frame slot `R[i]`, relative to `BASE`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Reg(u32);

impl Reg {
    /// Destination of an instruction whose result register is chosen later.
    pub const PENDING: Self = Self(u32::MAX);

    /// Slot `index`.
    pub const fn new(index: u32) -> Self {
        Self(index)
    }

    /// The slot number.
    pub const fn index(self) -> u32 {
        self.0
    }

    /// The slot `n` places above this one.
    pub const fn offset(self, n: u32) -> Self {
        Self(self.0 + n)
    }
}

/// A jump target inside one emitter, bound to an instruction position once.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Label(u32);

impl Label {
    /// Label number `id`.
    pub const fn new(id: u32) -> Self {
        Self(id)
    }

    /// Position in the emitter's label table.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// An inline-cache site: its kind and its index in that kind's array.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Site {
    /// Which per-kind array.
    pub kind: SiteKind,
    /// Index in that array.
    pub index: u32,
}

/// An unsigned count operand (`Role::Count`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Count(pub u32);

/// A flag or selector operand (`Role::Flags`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Flags(pub u32);

/// A signed immediate operand (`Role::Imm`).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Imm(pub i32);

/// One field of an instruction before encoding.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Operand {
    /// An unused field; pass `()`.
    Zero,
    /// A frame slot or the first slot of a window.
    Reg(Reg),
    /// A constant-pool index.
    Const(ConstIdx),
    /// A names-table index.
    Name(NameIdx),
    /// A cell-descriptor index.
    Cell(CellIdx),
    /// A cache site.
    Site(Site),
    /// A count.
    Count(u32),
    /// Flags or a selector.
    Flags(u32),
    /// A signed immediate.
    Imm(i32),
    /// A jump target.
    Jump(Label),
}

impl Operand {
    /// The unsigned field value; jumps are resolved at layout and read as zero here.
    pub const fn value(self) -> u32 {
        match self {
            Self::Zero | Self::Jump(_) => 0,
            Self::Reg(reg) => reg.index(),
            Self::Const(index) => index.raw(),
            Self::Name(index) => index.raw(),
            Self::Cell(index) => index.raw(),
            Self::Site(site) => site.index,
            Self::Count(value) | Self::Flags(value) => value,
            Self::Imm(value) => value as u32,
        }
    }

    /// Plural noun for limit errors when the value does not fit its field.
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Zero | Self::Jump(_) | Self::Imm(_) | Self::Flags(_) => "operand bits",
            Self::Reg(_) => "registers",
            Self::Const(_) => "constants",
            Self::Name(_) => "names",
            Self::Cell(_) => "cells",
            Self::Site(_) => "cache sites",
            Self::Count(_) => "items in one instruction",
        }
    }
}

impl From<()> for Operand {
    fn from((): ()) -> Self {
        Self::Zero
    }
}

impl From<Reg> for Operand {
    fn from(reg: Reg) -> Self {
        Self::Reg(reg)
    }
}

impl From<ConstIdx> for Operand {
    fn from(index: ConstIdx) -> Self {
        Self::Const(index)
    }
}

impl From<NameIdx> for Operand {
    fn from(index: NameIdx) -> Self {
        Self::Name(index)
    }
}

impl From<CellIdx> for Operand {
    fn from(index: CellIdx) -> Self {
        Self::Cell(index)
    }
}

impl From<Site> for Operand {
    fn from(site: Site) -> Self {
        Self::Site(site)
    }
}

impl From<Count> for Operand {
    fn from(Count(value): Count) -> Self {
        Self::Count(value)
    }
}

impl From<Flags> for Operand {
    fn from(Flags(value): Flags) -> Self {
        Self::Flags(value)
    }
}

impl From<Imm> for Operand {
    fn from(Imm(value): Imm) -> Self {
        Self::Imm(value)
    }
}

impl From<Label> for Operand {
    fn from(label: Label) -> Self {
        Self::Jump(label)
    }
}
