//! On-the-fly optimisation of recorded IR (LuaJIT `lj_opt_fold.c`, jit-study.md §1.6).
//!
//! The recorder emits every instruction through [`Opt::emit`]: the FOLD engine ([`fold`])
//! rewrites, simplifies or constant-folds it, and what remains goes to common-subexpression
//! elimination over the per-opcode chains of the [`IrBuf`], and is appended only when no
//! identical instruction exists. Loads ask the memory optimiser hook ([`MemOpt`], LuaJIT
//! `lj_opt_mem.c`) first and are otherwise CSE'd conservatively; stores go to the hook's
//! dead-store elimination and are otherwise appended.
//!
//! Results ([`Folded`]): a value-producing instruction always yields a reference (possibly an
//! earlier instruction or a constant); a guard that always holds, a redundant bounds check or
//! a removable write barrier yields [`Folded::Drop`]; a guard that can never hold (a constant
//! overflow, a constant false compare, an impossible `UNBOX`) is appended as it is, so the IR
//! stays exact and exits there, and yields [`Folded::Fail`] (LuaJIT aborts the recording with
//! `LJ_TRERR_GFAIL` at that point; [`Opt::failed`] remembers the first one).

/// Compact opcode lists at compile time: the optimiser visits only matching chain heads.
macro_rules! opcodes_where {
    ($op:ident => $predicate:expr) => {{
        const SELECTED: ([IrOp; IrOp::COUNT], usize) = {
            let mut ops = IrOp::ALL;
            let (mut i, mut n) = (0, 0);
            while i < IrOp::COUNT {
                let $op = ops[i];
                if $predicate {
                    ops[n] = $op;
                    n += 1;
                }
                i += 1;
            }
            (ops, n)
        };
        SELECTED.0.split_at(SELECTED.1).0
    }};
}

pub(crate) mod bigfuse;
pub(crate) mod bigint;
pub mod dce;
pub mod defer;
pub mod fold;
pub mod live;
pub mod loop_;
pub mod mem;
pub mod narrow;
pub mod pair;
pub mod sink;
pub(crate) mod vector;

use crate::ir::{IrBuf, IrError, IrIns, IrOp, IrRef, IrType};

/// The most recent instruction with one of the opcodes `ops` (0 when none).
#[inline]
fn last_of(buf: &IrBuf, ops: &[IrOp]) -> u16 {
    ops.iter().map(|op| buf.chain(*op).0).max().unwrap_or(0)
}

/// Which passes run (each a bit).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct OptFlags(pub u8);

impl OptFlags {
    /// No pass: every instruction is appended as given.
    pub const NONE: Self = Self(0);
    /// The FOLD rules.
    pub const FOLD: Self = Self(0x01);
    /// Common-subexpression elimination.
    pub const CSE: Self = Self(0x02);
    /// Array-bounds-check elimination.
    pub const ABC: Self = Self(0x04);
    /// Load forwarding through the [`MemOpt`] hook.
    pub const FWD: Self = Self(0x08);
    /// Dead-store elimination through the [`MemOpt`] hook.
    pub const DSE: Self = Self(0x10);
    /// Every pass.
    pub const ALL: Self = Self(0x1f);

    /// Guest switch names for the independently selectable passes.
    pub(crate) const NAMED: [(&'static str, Self); 5] = [
        ("fold", Self::FOLD),
        ("cse", Self::CSE),
        ("abc", Self::ABC),
        ("fwd", Self::FWD),
        ("dse", Self::DSE),
    ];

    /// True when every pass in `other` is on.
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// These passes plus `other`.
    #[inline]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// These passes without `other`.
    #[inline]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

impl Default for OptFlags {
    fn default() -> Self {
        Self::ALL
    }
}

/// What emitting one instruction produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Folded {
    /// The instruction's value (a new instruction, an earlier one or a constant).
    Ref(IrRef),
    /// A guard that always holds or an instruction without effect: nothing was appended.
    Drop,
    /// A guard that can never hold, appended at this ref: the trace always exits there.
    Fail(IrRef),
}

impl Folded {
    /// The reference: the value for [`Folded::Ref`], the appended guard for
    /// [`Folded::Fail`], ref 0 ("no operand") for [`Folded::Drop`].
    #[inline]
    pub const fn r(self) -> IrRef {
        match self {
            Self::Ref(r) | Self::Fail(r) => r,
            Self::Drop => IrRef::NONE_OPERAND,
        }
    }
}

/// What the memory optimiser decided for a store.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum StoreAction {
    /// Append the store.
    Emit,
    /// The store is dead or redundant: nothing is appended.
    Drop,
}

/// The memory-optimisation hook (alias analysis, load forwarding, dead-store elimination;
/// LuaJIT `lj_opt_mem.c`), implemented by `opt/mem.rs`.
///
/// Without a hook, loads are CSE'd only when no store or call that may write memory lies
/// between the two loads, and stores are always appended.
pub trait MemOpt {
    /// The value of the load `ins` (`FLOAD`, `ALOAD`, `ILOAD`, `XLOAD`, `CALLL`) when it is
    /// known from an earlier store or load (`Some`), or `None` to fall back to the
    /// conservative CSE. The hook may append instructions.
    ///
    /// # Errors
    /// The buffer is full.
    fn load(&mut self, buf: &mut IrBuf, ins: IrIns) -> Result<Option<IrRef>, IrError>;

    /// Whether the store `ins` (`FSTORE`, `ASTORE`, `ISTORE`, `XSTORE`) is appended. The hook
    /// may rewrite earlier stores it makes dead.
    ///
    /// # Errors
    /// The buffer is full.
    fn store(&mut self, buf: &mut IrBuf, ins: IrIns) -> Result<StoreAction, IrError>;
}

/// The optimiser state of one trace being recorded.
pub struct Opt {
    /// The passes that run.
    flags: OptFlags,
    /// The memory optimiser, when installed.
    mem: Option<Box<dyn MemOpt>>,
    /// The first guard found to always fail.
    failed: Option<IrRef>,
    /// While the loop optimisation copies the recorded iteration after `LOOP`, the end of that
    /// iteration (`opt::loop_`'s `invar`): pre-roll instructions below it get body copies, so a
    /// body instruction over loop-carried refs may CSE onto one (it becomes a `PHI`), but not
    /// onto the loop-entry proofs between it and `LOOP`, which run once. 0 otherwise.
    recorded: u16,
}

impl core::fmt::Debug for Opt {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Opt")
            .field("flags", &self.flags)
            .field("mem", &self.mem.is_some())
            .field("failed", &self.failed)
            .field("recorded", &self.recorded)
            .finish()
    }
}

impl Default for Opt {
    fn default() -> Self {
        Self::new()
    }
}

impl Opt {
    /// Every pass on, no memory optimiser.
    pub const fn new() -> Self {
        Self::with_flags(OptFlags::ALL)
    }

    /// The passes `flags`, no memory optimiser.
    pub const fn with_flags(flags: OptFlags) -> Self {
        Self {
            flags,
            mem: None,
            failed: None,
            recorded: 0,
        }
    }

    /// The passes that run.
    pub const fn flags(&self) -> OptFlags {
        self.flags
    }

    /// Changes the passes that run.
    pub const fn set_flags(&mut self, flags: OptFlags) {
        self.flags = flags;
    }

    /// Installs the memory optimiser.
    pub fn set_mem(&mut self, mem: Box<dyn MemOpt>) {
        self.mem = Some(mem);
    }

    /// The first guard emitted that always fails, if any.
    pub const fn failed(&self) -> Option<IrRef> {
        self.failed
    }

    /// Marks the copy of the recorded iteration `FIRST..end` after `LOOP` as running (`Some`)
    /// or over (`None`) for the CSE of loop-carried operands ([`Opt`]'s `recorded`).
    pub(crate) const fn set_recorded(&mut self, end: Option<IrRef>) {
        self.recorded = match end {
            Some(end) => end.0,
            None => 0,
        };
    }

    /// Emits `op t op1 op2` through FOLD, CSE and the memory hook.
    ///
    /// # Errors
    /// The buffer is full.
    pub fn emit(
        &mut self,
        buf: &mut IrBuf,
        op: IrOp,
        t: IrType,
        op1: u16,
        op2: u16,
    ) -> Result<Folded, IrError> {
        self.emit_ins(buf, IrIns::new(op, t, op1, op2))
    }

    /// Emits `ins` (its `prev` is ignored) through FOLD, CSE and the memory hook.
    ///
    /// # Errors
    /// The buffer is full.
    pub fn emit_ins(&mut self, buf: &mut IrBuf, ins: IrIns) -> Result<Folded, IrError> {
        let folded = fold::fold(buf, self.flags, self.mem.as_deref_mut(), self.recorded, ins)?;
        if let Folded::Fail(r) = folded
            && self.failed.is_none()
        {
            self.failed = Some(r);
        }
        Ok(folded)
    }
}

#[cfg(test)]
mod tests;
