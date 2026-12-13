//! The IR buffer of one trace: instructions growing up from `REF_BIAS`, constants growing down,
//! per-opcode CSE chains and the snapshots (jit-ir.md §1, §5).

use core::fmt;

use crate::ir::types::{box_bits, canonical_f64, int_raw};
use crate::ir::{IrIns, IrOp, IrRef, IrType, REF_BIAS, SnapEntry, SnapShot};
use crate::trace::SampleSite;

/// Why an IR buffer refused to grow.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum IrError {
    /// More than `0x7fff` instructions.
    TooManyInstructions,
    /// More constant slots than fit below the bias.
    TooManyConstants,
    /// A snapshot map larger than `u16` words per snapshot or `u32` words in total.
    SnapshotTooLarge,
}

impl fmt::Display for IrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooManyInstructions => "too many IR instructions",
            Self::TooManyConstants => "too many IR constants",
            Self::SnapshotTooLarge => "snapshot too large",
        })
    }
}

/// Lowest usable constant ref: ref 0 means "no operand" and ends constant chains.
const MIN_CONST_REF: u16 = 1;

/// The IR of one trace.
#[derive(PartialEq, Eq, Debug)]
pub struct IrBuf {
    /// Trace number.
    pub id: u32,
    /// Word offset of the trace's start instruction in its code.
    pub start_pc: u32,
    /// True once the assembler has replaced the chain links by registers and spill slots.
    pub assembled: bool,
    /// True once the sink pass has replaced every chain link by a register word (`RID_SINK` or
    /// `RID_NONE`); from then on `prev` is never a chain link.
    pub sink_tags: bool,
    /// True for a side trace that replays its parent exit's sunk objects
    /// ([`crate::ir::inherit`]): its head writes their values instead of materialising them.
    pub inherits: bool,
    /// Constant slots: `consts[i]` is ref `REF_BIAS - 1 - i`.
    consts: Vec<IrIns>,
    /// Instruction slots: `insts[i]` is ref `REF_BIAS + i`.
    insts: Vec<IrIns>,
    /// Most recent ref per opcode (0 = none).
    chain: [u16; IrOp::COUNT],
    /// Snapshots in instruction order.
    snaps: Vec<SnapShot>,
    /// Snapshot map words.
    snapmap: Vec<SnapEntry>,
    /// Index bounds of range iterators proved once in the pre-roll (jit-ir.md §11.2).
    range_bounds: Vec<RangeBound>,
    /// Loop counters whose increments cannot overflow ([`Self::counter_bounds`]).
    counter_bounds: Vec<CounterBound>,
    /// The first `RENAME` (the register allocator appends them after the trace body), so a
    /// register lookup at an exit scans only from there.
    first_rename: Option<IrRef>,
    /// The class address of the iterator a `NEWITER` of kind 0 (list iterator) and 1 (tuple
    /// iterator) makes, as the recorder found it (0 when it made none).
    iter_classes: [u64; 2],
    /// The address of the runtime's table of one-character Latin-1 strs, when the trace
    /// loads from it (0 otherwise).
    char_table: u64,
    /// Immutable allocation facts, keyed by the rooted constant: the shape of a dict
    /// template, or a fresh instance of a class's initial `hdr.aux`. Empty for parsed IR.
    allocation_shapes: Vec<(IrRef, u32)>,
    /// The sites `PROF` op1 names (`--cpu-prof`); the installed trace keeps them.
    pub sample_sites: Vec<SampleSite>,
    /// The fused big-int regions `INT_FUSEDn` calls name (`opt::bigfuse`); the installed
    /// trace keeps them.
    pub fused_sites: Vec<FusedSiteRef>,
    /// The hash index of the constants [`Self::find_const`] interns through.
    kindex: ConstIndex,
}

/// A fused big-int region a trace's `INT_FUSEDn` calls name by address; buffers compare it
/// by identity.
#[derive(Clone, Debug)]
pub struct FusedSiteRef(pub std::rc::Rc<crate::helpers::bigint::FusedSite>);

impl PartialEq for FusedSiteRef {
    fn eq(&self, other: &Self) -> bool {
        std::rc::Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for FusedSiteRef {}

/// A hash index of an [`IrBuf`]'s constant slots: a cache brought up to date on use (a
/// rollback rebuilds it) whose hits [`IrBuf::find_const`] checks against the slots, so it
/// never decides equality itself. It takes no part in comparing buffers.
#[derive(Clone)]
struct ConstIndex {
    table: fast_hash::IndexTable,
    /// The lowest constant ref indexed: the constants from here up to `REF_BIAS` are.
    low: u16,
}

impl ConstIndex {
    const fn new() -> Self {
        Self { table: fast_hash::IndexTable::new(), low: REF_BIAS }
    }

    /// The hash of a constant's opcode, type, operands and (two-slot) payload.
    fn hash(o: u8, t: IrType, op12: (u16, u16), payload: Option<u64>) -> u64 {
        fast_hash::hash_of(&(o, t, op12, payload))
    }
}

impl PartialEq for ConstIndex {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for ConstIndex {}

impl fmt::Debug for ConstIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConstIndex")
    }
}

/// The emptied vectors of a dropped [`IrBuf`], parked per thread for the next buffer: a
/// recording (and the copy each assembly attempt works on) writes into memory an earlier trace
/// already grew and touched instead of allocating and regrowing its own. A trace's buffers
/// live from its recording to its installation.
struct Spare {
    consts: Vec<IrIns>,
    insts: Vec<IrIns>,
    snaps: Vec<SnapShot>,
    snapmap: Vec<SnapEntry>,
    /// The constant index's table, emptied.
    kindex: fast_hash::IndexTable,
}

thread_local! {
    /// Room for a compile's buffers: the recorded one, its unoptimised copy (the fallback
    /// when loop optimisation fails) and the copy an assembly attempt works on.
    static SPARES: [core::cell::Cell<Option<Spare>>; 3] =
        const { [const { core::cell::Cell::new(None) }; 3] };
}

impl Spare {
    /// The most slots of a kind a parked buffer may hold: a larger trace's memory goes back
    /// to the allocator.
    const MAX_SLOTS: usize = 1 << 12;

    /// Parked vectors, or fresh ones with room for a typical trace (a strip-unrolled loop
    /// body of a few dozen instructions and its snapshots).
    fn take() -> Self {
        SPARES
            .try_with(|slots| slots.iter().find_map(core::cell::Cell::take))
            .ok()
            .flatten()
            .unwrap_or_else(|| Self {
                consts: Vec::with_capacity(64),
                insts: Vec::with_capacity(256),
                snaps: Vec::with_capacity(32),
                snapmap: Vec::with_capacity(256),
                kindex: fast_hash::IndexTable::new(),
            })
    }
}

impl Drop for IrBuf {
    fn drop(&mut self) {
        if self.insts.capacity() > Spare::MAX_SLOTS
            || self.snapmap.capacity() > Spare::MAX_SLOTS
            || self.consts.capacity() > Spare::MAX_SLOTS
            || self.snaps.capacity() > Spare::MAX_SLOTS
        {
            return;
        }
        let mut spare = Spare {
            consts: core::mem::take(&mut self.consts),
            insts: core::mem::take(&mut self.insts),
            snaps: core::mem::take(&mut self.snaps),
            snapmap: core::mem::take(&mut self.snapmap),
            kindex: core::mem::take(&mut self.kindex.table),
        };
        spare.kindex.clear();
        spare.consts.clear();
        spare.insts.clear();
        spare.snaps.clear();
        spare.snapmap.clear();
        // With every place taken, this buffer's vectors are freed.
        let _ = SPARES.try_with(|slots| {
            if let Some(free) = slots.iter().find(|slot| {
                let parked = slot.take();
                let empty = parked.is_none();
                slot.set(parked);
                empty
            }) {
                free.set(Some(spare));
            }
        });
    }
}

impl Clone for IrBuf {
    /// A copy in parked vectors when there are some ([`Spare`]).
    fn clone(&self) -> Self {
        let Spare {
            mut consts,
            mut insts,
            mut snaps,
            mut snapmap,
            kindex,
        } = Spare::take();
        consts.extend_from_slice(&self.consts);
        insts.extend_from_slice(&self.insts);
        snaps.extend_from_slice(&self.snaps);
        snapmap.extend_from_slice(&self.snapmap);
        Self {
            id: self.id,
            start_pc: self.start_pc,
            assembled: self.assembled,
            sink_tags: self.sink_tags,
            inherits: self.inherits,
            consts,
            insts,
            chain: self.chain,
            snaps,
            snapmap,
            range_bounds: self.range_bounds.clone(),
            counter_bounds: self.counter_bounds.clone(),
            first_rename: self.first_rename,
            iter_classes: self.iter_classes,
            char_table: self.char_table,
            allocation_shapes: self.allocation_shapes.clone(),
            sample_sites: self.sample_sites.clone(),
            fused_sites: self.fused_sites.clone(),
            // The copy indexes its constants when it first interns one.
            kindex: ConstIndex { table: kindex, low: REF_BIAS },
        }
    }
}

/// The index bounds of a loop, proved once in the pre-roll.
///
/// See jit-ir.md §11.2: every item a later step yields lies between the lowest and the highest index the
/// bound checked, so the loop body needs no `ABC len` or `GE 0` check of them. A counted-loop
/// induction counter (`iterator` `NONE_OPERAND`) reuses this type for the same purpose.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RangeBound {
    /// The range iterator, or `NONE_OPERAND` for a counted-loop induction counter.
    pub iterator: IrRef,
    /// The sequence length the bound was checked against.
    pub len: IrRef,
    /// The index key at the bound: the loop's item (its slot's load, or the step's item) for a
    /// range iterator, or the counter's first index.
    pub current: IrRef,
    /// The checked interval covers the item and every shift between zero and this offset.
    pub shift: i64,
    /// Whether the step is positive (later items are larger).
    pub ascending: bool,
    /// Iterator endpoint calculations (for rollback), the guard bounding the remaining count
    /// at position 1, and the low and high guards at positions 6 and 7. Only the guards may be
    /// omitted: a computation can be shared with ordinary code or another proof. Counter proofs
    /// use the first entries for their preheader guards. `NONE` for an absent or folded
    /// instruction.
    pub members: [IrRef; 8],
}

/// A loop counter whose body updates cannot overflow (jit-ir.md §11.5).
///
/// It is the pre-roll's last value `carried` of a slot the loop raises or lowers by `step` each
/// iteration, in step with a counter that a strict bound guard keeps beyond a loop-invariant
/// limit, under the pre-roll guard `guard` on their difference.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CounterBound {
    /// The counter's value at the end of the pre-roll (the left operand of its `PHI`).
    pub carried: IrRef,
    /// What one iteration adds (negative when the loop descends).
    pub step: i64,
    /// The pre-roll guard that bounds it.
    pub guard: IrRef,
}

impl IrBuf {
    /// An empty trace: the fixed constants `None`, `False`, `True` and the instructions
    /// `BASE` (op1 `parent`, op2 `exitno`) and `TH`.
    pub fn new(id: u32, start_pc: u32, parent: u16, exitno: u16) -> Self {
        let Spare {
            consts,
            insts,
            snaps,
            snapmap,
            kindex,
        } = Spare::take();
        let mut buf = Self {
            id,
            start_pc,
            assembled: false,
            sink_tags: false,
            inherits: false,
            consts,
            insts,
            chain: [0; IrOp::COUNT],
            snaps,
            snapmap,
            range_bounds: Vec::new(),
            counter_bounds: Vec::new(),
            first_rename: None,
            iter_classes: [0; 2],
            char_table: 0,
            allocation_shapes: Vec::new(),
            sample_sites: Vec::new(),
            fused_sites: Vec::new(),
            kindex: ConstIndex { table: kindex, low: REF_BIAS },
        };
        for t in [IrType::NONE, IrType::FALSE, IrType::TRUE] {
            buf.push_const(IrIns::new(IrOp::KPRI, t, 0, 0), None);
        }
        buf.push_ins(IrIns::new(
            IrOp::BASE,
            IrType::PTR,
            parent & 0x7fff,
            exitno & 0x7fff,
        ));
        buf.push_ins(IrIns::new(IrOp::TH, IrType::PTR, 0, 0));
        buf
    }

    /// An empty buffer without fixed slots, for the parser.
    pub(crate) const fn empty(id: u32, start_pc: u32, assembled: bool, sink_tags: bool) -> Self {
        Self {
            id,
            start_pc,
            assembled,
            sink_tags,
            inherits: false,
            consts: Vec::new(),
            insts: Vec::new(),
            chain: [0; IrOp::COUNT],
            snaps: Vec::new(),
            snapmap: Vec::new(),
            range_bounds: Vec::new(),
            counter_bounds: Vec::new(),
            first_rename: None,
            iter_classes: [0; 2],
            char_table: 0,
            allocation_shapes: Vec::new(),
            sample_sites: Vec::new(),
            fused_sites: Vec::new(),
            kindex: ConstIndex::new(),
        }
    }

    // ── slots ────────────────────────────────────────────────────────────────────────

    /// The slot at `r`, or `None` outside the buffer.
    pub fn get(&self, r: IrRef) -> Option<IrIns> {
        if r.is_const() {
            let index = (REF_BIAS - 1).checked_sub(r.0)? as usize;
            self.consts.get(index).copied()
        } else {
            self.insts.get((r.0 - REF_BIAS) as usize).copied()
        }
    }

    /// The slot at `r`; an all-zero slot outside the buffer.
    pub fn ins(&self, r: IrRef) -> IrIns {
        self.get(r).unwrap_or_default()
    }

    /// The slot at `r`, mutably.
    pub fn ins_mut(&mut self, r: IrRef) -> Option<&mut IrIns> {
        if r.is_const() {
            let index = (REF_BIAS - 1).checked_sub(r.0)? as usize;
            self.consts.get_mut(index)
        } else {
            self.insts.get_mut((r.0 - REF_BIAS) as usize)
        }
    }

    /// The opcode at `r`.
    pub fn op(&self, r: IrRef) -> IrOp {
        self.ins(r).op()
    }

    /// The result type at `r`, flags included.
    pub fn ty(&self, r: IrRef) -> IrType {
        self.ins(r).t
    }

    /// The 64-bit payload of the two-slot constant at `r`.
    pub fn payload(&self, r: IrRef) -> u64 {
        self.ins(IrRef(r.0.wrapping_sub(1))).to_bits()
    }

    /// The ref the next instruction gets.
    pub const fn nins(&self) -> IrRef {
        IrRef(REF_BIAS + self.insts.len() as u16)
    }

    /// The lowest constant slot.
    pub const fn nk(&self) -> IrRef {
        IrRef(REF_BIAS - self.consts.len() as u16)
    }

    /// The most recent instruction or constant with opcode `op` (0 when none).
    pub const fn chain(&self, op: IrOp) -> IrRef {
        IrRef(self.chain[op as usize])
    }

    /// Every instruction ref, from `BASE` up.
    pub fn inst_refs(&self) -> impl Iterator<Item = IrRef> + use<> {
        (REF_BIAS..self.nins().0).map(IrRef)
    }

    /// Every constant ref (instruction slots only, payload slots skipped), from `REF_NONE` down.
    pub fn const_refs(&self) -> Vec<IrRef> {
        self.iter_consts().collect()
    }

    /// As [`Self::const_refs`], without collecting the refs for a mutating pass.
    pub fn iter_consts(&self) -> impl Iterator<Item = IrRef> + '_ {
        let low = self.nk().0.max(MIN_CONST_REF);
        let first = (REF_BIAS > low).then_some(IrRef(REF_BIAS - 1));
        core::iter::successors(first, move |&r| {
            let step = if self.ins(r).op().info().two_slot() { 2 } else { 1 };
            r.0.checked_sub(step).filter(|&next| next >= low).map(IrRef)
        })
    }

    /// True when `r` is the instruction slot of a constant (not a payload slot).
    pub fn is_const_slot(&self, r: IrRef) -> bool {
        r.is_const() && r >= self.nk() && self.iter_consts().any(|k| k == r)
    }

    // ── emission ─────────────────────────────────────────────────────────────────────

    /// True when `prev` holds register words instead of chain links (after sinking or during
    /// and after assembly).
    pub const fn regsp_mode(&self) -> bool {
        self.assembled || self.sink_tags
    }

    /// Appends an instruction slot, linking it into its chain unless in register mode.
    fn push_ins(&mut self, mut ins: IrIns) -> IrRef {
        let r = self.nins();
        if !self.regsp_mode() {
            ins.prev = self.chain[ins.o as usize % IrOp::COUNT];
            self.chain[ins.o as usize % IrOp::COUNT] = r.0;
        }
        if ins.op() == IrOp::RENAME && self.first_rename.is_none() {
            self.first_rename = Some(r);
        }
        self.insts.push(ins);
        r
    }

    /// Appends a constant slot (and its payload slot), linking it into its chain unless in
    /// register mode.
    fn push_const(&mut self, mut ins: IrIns, payload: Option<u64>) -> IrRef {
        let r = self.nk();
        let r = IrRef(r.0 - 1);
        if !self.regsp_mode() {
            ins.prev = self.chain[ins.o as usize % IrOp::COUNT];
            self.chain[ins.o as usize % IrOp::COUNT] = r.0;
        }
        self.consts.push(ins);
        if let Some(bits) = payload {
            self.consts.push(IrIns::from_bits(bits));
        }
        r
    }

    /// Room for `slots` more constant slots.
    const fn const_room(&self, slots: u16) -> Result<(), IrError> {
        if self.nk().0 < MIN_CONST_REF + slots {
            Err(IrError::TooManyConstants)
        } else {
            Ok(())
        }
    }

    /// Appends `op t op1 op2` without CSE.
    pub fn emit(&mut self, op: IrOp, t: IrType, op1: u16, op2: u16) -> Result<IrRef, IrError> {
        if self.insts.len() >= 0x7fff {
            return Err(IrError::TooManyInstructions);
        }
        Ok(self.push_ins(IrIns::new(op, t, op1, op2)))
    }

    /// Returns an earlier identical instruction (same opcode, operands and type) if one exists
    /// after both operands, else appends one. The caller decides whether CSE is valid (loads
    /// need no intervening aliasing store). In register mode there are no chains: it appends.
    pub fn cse(&mut self, op: IrOp, t: IrType, op1: u16, op2: u16) -> Result<IrRef, IrError> {
        if self.regsp_mode() {
            return self.emit(op, t, op1, op2);
        }
        let limit = op1.max(op2);
        let mut r = self.chain[op as usize];
        while r > limit && r >= REF_BIAS {
            let ins = self.ins(IrRef(r));
            if ins.op1 == op1 && ins.op2 == op2 && ins.t == t {
                return Ok(IrRef(r));
            }
            r = ins.prev;
        }
        self.emit(op, t, op1, op2)
    }

    /// Removes every instruction at or above `r` (before assembly), restoring the chains and
    /// dropping snapshots that start there.
    pub fn rollback(&mut self, r: IrRef) {
        while self.nins() > r && self.insts.len() > 2 {
            if let Some(ins) = self.insts.pop()
                && !self.regsp_mode()
            {
                self.chain[ins.o as usize % IrOp::COUNT] = ins.prev;
            }
        }
        while let Some(last) = self.snaps.last() {
            if last.ins < r {
                break;
            }
            self.snapmap.truncate(last.mapofs as usize);
            self.snaps.pop();
        }
        self.range_bounds
            .retain(|bound| bound.members.iter().all(|member| *member < r));
        self.counter_bounds.retain(|bound| bound.guard < r);
        if self.first_rename.is_some_and(|first| first >= r) {
            self.first_rename = None;
        }
    }

    /// Removes every constant interned below `mark` (an earlier [`Self::nk`]), restoring the
    /// chains: for a pass that interned constants and then gave up before any instruction or
    /// snapshot used them.
    pub fn rollback_consts(&mut self, mark: IrRef) {
        let dropped: Vec<IrRef> = self.iter_consts().filter(|&r| r < mark).collect();
        // `iter_consts` runs from the oldest down: the newest link of each chain goes first.
        for &r in dropped.iter().rev() {
            if !self.regsp_mode() {
                let ins = self.ins(r);
                self.chain[ins.o as usize % IrOp::COUNT] = ins.prev;
            }
        }
        self.consts.truncate(usize::from(REF_BIAS - mark.0.min(REF_BIAS)));
    }

    /// The range bounds proved so far (jit-ir.md §11.2).
    pub fn range_bounds(&self) -> &[RangeBound] {
        &self.range_bounds
    }

    /// Records a range bound whose instructions are on the buffer.
    pub fn add_range_bound(&mut self, bound: RangeBound) {
        self.range_bounds.push(bound);
    }

    /// The loop counters proved not to overflow in the loop body (jit-ir.md §11.5).
    pub fn counter_bounds(&self) -> &[CounterBound] {
        &self.counter_bounds
    }

    /// Records a counter bound whose guard is on the buffer.
    pub fn add_counter_bound(&mut self, bound: CounterBound) {
        self.counter_bounds.push(bound);
    }

    /// The class of the iterator a `NEWITER` of kind `kind` makes (0 list, 1 tuple), when the
    /// recorder noted it ([`Self::note_iter_class`]).
    pub fn iter_class(&self, kind: u16) -> Option<u64> {
        self.iter_classes
            .get(usize::from(kind))
            .copied()
            .filter(|class| *class != 0)
    }

    /// The address of the runtime's one-character Latin-1 str table, when the recorder noted
    /// it ([`Self::note_char_table`]): its entries are exact one-unit strs that never change
    /// but for their hash cache and interned bit.
    pub fn char_table(&self) -> Option<u64> {
        (self.char_table != 0).then_some(self.char_table)
    }

    /// Only live recording supplies this proof; an IR constant is not itself a safe address.
    pub(crate) fn allocation_shape(&self, template: IrRef) -> Option<u32> {
        self.allocation_shapes.iter().find(|entry| entry.0 == template).map(|entry| entry.1)
    }

    pub(crate) fn note_allocation_shape(&mut self, template: IrRef, shape: u32) {
        if self.allocation_shape(template).is_none() {
            self.allocation_shapes.push((template, shape));
        }
    }

    /// Notes the address of the runtime's one-character Latin-1 str table.
    pub const fn note_char_table(&mut self, table: u64) {
        self.char_table = table;
    }

    /// Notes the class address of the iterator a `NEWITER` of kind `kind` makes.
    pub fn note_iter_class(&mut self, kind: u16, class: u64) {
        if let Some(slot) = self.iter_classes.get_mut(usize::from(kind)) {
            *slot = class;
        }
    }

    /// Replaces the instruction at `r` by a `NOP` and unlinks it from its chain (LuaJIT
    /// `lj_ir_nop`); nothing may use its value any more.
    pub fn nop(&mut self, r: IrRef) {
        if r < IrRef::FIRST || r >= self.nins() {
            return;
        }
        let old = self.ins(r);
        if !self.regsp_mode() {
            let op = old.o as usize % IrOp::COUNT;
            if self.chain[op] == r.0 {
                self.chain[op] = old.prev;
            } else {
                let mut cursor = self.chain[op];
                while cursor > r.0 {
                    let link = self.ins(IrRef(cursor));
                    if link.prev == r.0 {
                        if let Some(slot) = self.ins_mut(IrRef(cursor)) {
                            slot.prev = old.prev;
                        }
                        break;
                    }
                    cursor = link.prev;
                }
            }
        }
        if let Some(slot) = self.ins_mut(r) {
            *slot = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
        }
    }

    /// Replaces the instructions by `insts`, a reordering of them with instructions added or
    /// replaced, where `map[i]` is the new ref of the value old instruction `REF_BIAS + i`
    /// computed (the operands of `insts` are new refs already). Snapshot entries and range
    /// bounds follow `map`; each snapshot starts right after the instructions that came
    /// before it, so a guard keeps its snapshot as long as guards keep their order and no
    /// instruction moves down past one. Chains are rebuilt.
    ///
    /// Only before sinking and assembly (chain mode), with the fixed slots `BASE` and `TH` in
    /// place.
    ///
    /// # Errors
    /// `TooManyInstructions` when `insts` does not fit; the buffer is unchanged then.
    pub fn reorder(&mut self, insts: Vec<IrIns>, map: &[IrRef]) -> Result<(), IrError> {
        debug_assert!(!self.regsp_mode() && map.len() == self.insts.len());
        if insts.len() > 0x7fff {
            return Err(IrError::TooManyInstructions);
        }
        // `after[i]`: the first ref after every instruction that came before old index `i`.
        let mut after = Vec::with_capacity(map.len() + 1);
        let mut top = REF_BIAS;
        after.push(top);
        for r in map {
            top = top.max(r.0 + 1);
            after.push(top);
        }
        for snap in &mut self.snaps {
            let index = usize::from(snap.ins.0.saturating_sub(REF_BIAS)).min(map.len());
            snap.ins = IrRef(after[index]);
        }
        self.remap_metadata(map);
        self.insts = insts;
        self.rebuild_chains();
        Ok(())
    }

    /// Replaces `self.insts[start..]` by `tail`, updating snapshot instruction boundaries
    /// (`snap.ins`) from `step_map` (where `step_map[j]` is the new ref of old instruction
    /// `REF_BIAS + start + j`; instructions before `start` stay put) or from `explicit_starts`
    /// when given.
    ///
    /// Snapshot maps, range/counter bounds and opcode chains are left untouched so a pass can
    /// apply several moves and finish once with [`Self::remap_metadata`] and
    /// [`Self::rebuild_chains`].
    pub(crate) fn replace_tail_and_snap_ins(
        &mut self,
        start: usize,
        tail: &[IrIns],
        step_map: &[IrRef],
        explicit_starts: Option<&[IrRef]>,
        after: &mut Vec<u16>,
    ) -> Result<(), IrError> {
        debug_assert!(!self.regsp_mode() && start + step_map.len() == self.insts.len());
        if start + tail.len() > 0x7fff {
            return Err(IrError::TooManyInstructions);
        }
        if let Some(starts) = explicit_starts {
            for (snap, &ins) in self.snaps.iter_mut().zip(starts) {
                snap.ins = ins;
            }
        } else {
            let lo = REF_BIAS + start as u16;
            after.clear();
            let mut top = lo;
            after.push(top);
            for &r in step_map {
                top = top.max(r.0 + 1);
                after.push(top);
            }
            for snap in &mut self.snaps {
                if snap.ins.0 > lo {
                    let index = usize::from(snap.ins.0 - lo).min(step_map.len());
                    snap.ins = IrRef(after[index]);
                }
            }
        }
        self.insts.truncate(start);
        self.insts.extend_from_slice(tail);
        Ok(())
    }

    /// Remaps snapshot entries, range bounds and counter bounds through `map` (`map[i]` is the
    /// new ref of old instruction `REF_BIAS + i`).
    pub(crate) fn remap_metadata(&mut self, map: &[IrRef]) {
        let remap = |r: IrRef| {
            if r.0 >= REF_BIAS {
                map.get(usize::from(r.0 - REF_BIAS)).copied().unwrap_or(r)
            } else {
                r
            }
        };
        for entry in crate::ir::snap::records_mut(&mut self.snapmap) {
            let mut word = entry.with_value(remap(entry.value()));
            if entry.is_store() {
                word = SnapEntry(
                    (word.0 & !(0xffff << 48)) | (u64::from(remap(entry.store_object()).0) << 48),
                );
            }
            *entry = word;
        }
        for bound in &mut self.range_bounds {
            bound.iterator = remap(bound.iterator);
            bound.len = remap(bound.len);
            bound.current = remap(bound.current);
            for member in &mut bound.members {
                *member = remap(*member);
            }
        }
        for bound in &mut self.counter_bounds {
            bound.carried = remap(bound.carried);
            bound.guard = remap(bound.guard);
        }
    }

    /// Recomputes the chains of every instruction opcode from the instructions in order (after
    /// a pass replaced instructions in place); constant chains are kept. Does nothing in
    /// register mode.
    pub fn rebuild_chains(&mut self) {
        if self.regsp_mode() {
            return;
        }
        for op in IrOp::ALL {
            if op.info().class != crate::ir::OpClass::Const {
                self.chain[op as usize] = 0;
            }
        }
        for index in 0..self.insts.len() {
            let r = REF_BIAS + index as u16;
            let op = self.insts[index].o as usize % IrOp::COUNT;
            self.insts[index].prev = self.chain[op];
            self.chain[op] = r;
        }
    }

    /// Finds an interned constant: same opcode, type and (for two-slot constants) payload,
    /// through the hash index ([`ConstIndex`]) in either mode: one probe, not a walk of the
    /// opcode's chain (or, in register mode, of every constant).
    fn find_const(
        &mut self,
        op: IrOp,
        t: IrType,
        op12: (u16, u16),
        payload: Option<u64>,
    ) -> Option<IrRef> {
        self.index_consts();
        let hash = ConstIndex::hash(op as u8, t, op12, payload);
        let nk = self.nk().0.max(MIN_CONST_REF);
        let found = self.kindex.table.find(hash, |entry| {
            // An entry a rollback dropped, or a slot rewritten since, is no match.
            let r = IrRef(entry as u16);
            if r.0 < nk || r.0 >= REF_BIAS {
                return false;
            }
            let ins = self.ins(r);
            ins.o == op as u8
                && ins.t == t
                && (ins.op1, ins.op2) == op12
                && payload.is_none_or(|bits| self.payload(r) == bits)
        });
        found.map(|entry| IrRef(entry as u16))
    }

    /// Brings the constant index up to the current constants: indexes the ones added since
    /// it last did, or all of them after a rollback dropped indexed ones.
    fn index_consts(&mut self) {
        let nk = self.nk().0.max(MIN_CONST_REF);
        if self.kindex.low < nk {
            self.kindex.table.clear();
            self.kindex.low = REF_BIAS;
        }
        // Constants are laid out downward from `REF_BIAS - 1`, a two-slot one's payload in
        // the slot below it: each indexed boundary is the start of the next constant.
        let mut boundary = self.kindex.low;
        while boundary > nk {
            let r = IrRef(boundary - 1);
            let ins = self.ins(r);
            let two_slot = ins.op().info().two_slot();
            let payload = two_slot.then(|| self.payload(r));
            let hash = ConstIndex::hash(ins.o, ins.t, (ins.op1, ins.op2), payload);
            self.kindex.table.insert(hash, u32::from(r.0));
            boundary = r.0 - u16::from(two_slot);
        }
        self.kindex.low = boundary;
    }

    /// Interns a two-slot constant.
    fn k64(&mut self, op: IrOp, t: IrType, payload: u64) -> Result<IrRef, IrError> {
        if let Some(r) = self.find_const(op, t, (0, 0), Some(payload)) {
            return Ok(r);
        }
        self.const_room(2)?;
        Ok(self.push_const(IrIns::new(op, t, 0, 0), Some(payload)))
    }

    /// The fixed constant of type `false` or `true`; `REF_NONE` for every other type.
    pub const fn kpri(t: IrType) -> IrRef {
        match t.base() {
            IrType::FALSE => IrRef::FALSE,
            IrType::TRUE => IrRef::TRUE,
            _ => IrRef::NONE,
        }
    }

    /// The constant `bool` of `b` as a fixed `true`/`false` constant.
    pub const fn kbool(b: bool) -> IrRef {
        if b { IrRef::TRUE } else { IrRef::FALSE }
    }

    /// A 32-bit raw constant of type `t` (`i32`, `u32`, `u16`, `u8`).
    pub fn k32(&mut self, t: IrType, bits: u32) -> Result<IrRef, IrError> {
        let op12 = (bits as u16, (bits >> 16) as u16);
        let t = t.base();
        if let Some(r) = self.find_const(IrOp::K32, t, op12, None) {
            return Ok(r);
        }
        self.const_room(1)?;
        Ok(self.push_const(IrIns::new(IrOp::K32, t, op12.0, op12.1), None))
    }

    /// An int constant (the Python value, unshifted).
    pub fn kint(&mut self, value: i64) -> Result<IrRef, IrError> {
        self.k64(IrOp::KINT, IrType::INT, value as u64)
    }

    /// A float constant (canonicalised like `Value::from_f64`).
    pub fn kflt(&mut self, value: f64) -> Result<IrRef, IrError> {
        self.k64(IrOp::KFLT, IrType::FLT, canonical_f64(value.to_bits()))
    }

    /// A heap object constant of heap type `t` at `addr`.
    pub fn kobj(&mut self, t: IrType, addr: u64) -> Result<IrRef, IrError> {
        self.k64(IrOp::KOBJ, t.base(), addr)
    }

    /// A raw address constant.
    pub fn kptr(&mut self, addr: u64) -> Result<IrRef, IrError> {
        self.k64(IrOp::KPTR, IrType::PTR, addr)
    }

    /// A boxed `Value` constant.
    pub fn kval(&mut self, bits: u64) -> Result<IrRef, IrError> {
        self.k64(IrOp::KVAL, IrType::VAL, bits)
    }

    /// A raw 64-bit integer constant.
    pub fn ki64(&mut self, value: i64) -> Result<IrRef, IrError> {
        self.k64(IrOp::KI64, IrType::I64, value as u64)
    }

    /// Appends a constant slot exactly as given (parser), with its payload for two-slot ones.
    pub(crate) fn push_const_raw(
        &mut self,
        ins: IrIns,
        payload: Option<u64>,
    ) -> Result<IrRef, IrError> {
        self.const_room(if payload.is_some() { 2 } else { 1 })?;
        Ok(self.push_const(ins, payload))
    }

    /// Appends an instruction slot exactly as given (parser); `prev` is kept in register mode.
    pub(crate) fn push_ins_raw(&mut self, ins: IrIns) -> Result<IrRef, IrError> {
        if self.insts.len() >= 0x7fff {
            return Err(IrError::TooManyInstructions);
        }
        Ok(self.push_ins(ins))
    }

    // ── constant values ──────────────────────────────────────────────────────────────

    /// The register contents of the constant at `r` (jit-ir.md §2): shifted for `int`, f64
    /// bits for `flt`, the address for heap kinds, the boxed bits for `none`/`false`/`true`
    /// and `val`, raw bits otherwise.
    pub fn const_raw(&self, r: IrRef) -> Option<u64> {
        if !r.is_const() {
            return None;
        }
        let ins = self.get(r)?;
        Some(match ins.op() {
            IrOp::KPRI => box_bits(ins.t, 0)?,
            IrOp::K32 => {
                let bits = ins.op1 as u32 | ((ins.op2 as u32) << 16);
                if ins.t.base() == IrType::I32 {
                    bits as i32 as i64 as u64
                } else {
                    bits as u64
                }
            }
            IrOp::KINT => int_raw(self.payload(r) as i64)?,
            IrOp::KFLT | IrOp::KOBJ | IrOp::KPTR | IrOp::KVAL | IrOp::KI64 => self.payload(r),
            _ => return None,
        })
    }

    /// The `Value` bits of the constant at `r`, for value types.
    pub fn const_bits(&self, r: IrRef) -> Option<u64> {
        box_bits(self.ty(r), self.const_raw(r)?)
    }

    // ── snapshots ────────────────────────────────────────────────────────────────────

    /// Adds a snapshot covering the instructions from `nins()` on; when the previous snapshot
    /// covers no instruction yet it is replaced (merged). Returns the snapshot number.
    pub fn snapshot(
        &mut self,
        pc: u32,
        topslot: u16,
        depth: u8,
        flags: u8,
        entries: &[SnapEntry],
    ) -> Result<u32, IrError> {
        let ins = self.nins();
        if let Some(last) = self.snaps.last()
            && last.ins == ins
        {
            self.snapmap.truncate(last.mapofs as usize);
            self.snaps.pop();
        }
        self.push_snapshot(
            SnapShot {
                ins,
                pc,
                topslot,
                depth,
                flags,
                ..SnapShot::default()
            },
            entries,
        )
    }

    /// Appends a snapshot exactly as given (no merging); `mapofs` and `nent` are set from
    /// `entries`. Returns its number.
    pub fn push_snapshot(
        &mut self,
        mut snap: SnapShot,
        entries: &[SnapEntry],
    ) -> Result<u32, IrError> {
        let mapofs = u32::try_from(self.snapmap.len()).map_err(|_| IrError::SnapshotTooLarge)?;
        snap.nent = u16::try_from(entries.len()).map_err(|_| IrError::SnapshotTooLarge)?;
        snap.mapofs = mapofs;
        let number = u32::try_from(self.snaps.len()).map_err(|_| IrError::SnapshotTooLarge)?;
        self.snapmap.extend_from_slice(entries);
        self.snaps.push(snap);
        Ok(number)
    }

    /// Add a second copy directly after `n`, with an independent writable map.
    /// A pass inserting guards at a snapshot boundary can move the copy to the
    /// old instruction and leave the original on the new guards.
    pub(crate) fn duplicate_snapshot(&mut self, n: u32) -> Result<(), IrError> {
        let n = n as usize;
        let mut copy = self.snaps[n];
        let words = usize::from(copy.nent);
        let start = copy.mapofs as usize;
        let end = start + words;
        u32::try_from(self.snapmap.len() + words).map_err(|_| IrError::SnapshotTooLarge)?;
        self.snapmap.extend_from_within(start..end);
        self.snapmap[end..].rotate_right(words);
        copy.mapofs += u32::from(copy.nent);
        for later in &mut self.snaps[n + 1..] {
            later.mapofs += u32::from(copy.nent);
        }
        self.snaps.insert(n + 1, copy);
        Ok(())
    }

    /// Redirect each inclusive range's guards to its first snapshot, keeping
    /// snapshot numbers, instruction boundaries and independent writable maps.
    /// The caller proved the region replayable. Ranges are sorted and disjoint.
    pub(crate) fn replay_snapshot_ranges(&mut self, ranges: &[(u32, u32)]) -> Result<(), IrError> {
        let mut map = Vec::with_capacity(self.snapmap.len());
        let mut snaps = self.snaps.clone();
        let mut ranges = ranges.iter().copied().peekable();
        for (index, snap) in snaps.iter_mut().enumerate() {
            let index = index as u32;
            if ranges.peek().is_some_and(|&(_, end)| end < index) { let _ = ranges.next(); }
            let from = ranges.peek().filter(|&&(start, _)| start <= index).map_or(index, |&(start, _)| start);
            let ins = snap.ins;
            *snap = self.snaps[from as usize];
            snap.ins = ins;
            snap.mapofs = u32::try_from(map.len()).map_err(|_| IrError::SnapshotTooLarge)?;
            map.extend_from_slice(self.snap_entries(from));
        }
        self.snaps = snaps;
        self.snapmap = map;
        Ok(())
    }

    /// Drops body snapshots (after `lp`, not first or last, `flags == 0`) whose covered
    /// instructions cannot exit: no guard, nothing outside `Pure`/`Addr`/`Load`/`NOP` and no
    /// `CALLL`. Values kept alive solely by those snapshots can then be eliminated by DCE.
    pub(crate) fn drop_exitless_body_snaps(&mut self, lp: IrRef) {
        let len = self.snaps.len();
        if len < 3 {
            return;
        }
        let mut keep = vec![true; len];
        let mut any = false;
        for i in 1..(len - 1) {
            let snap = self.snaps[i];
            let next_ins = self.snaps[i + 1].ins;
            if snap.ins <= lp || snap.flags != 0 {
                continue;
            }
            let exits = (snap.ins.0..next_ins.0).map(IrRef).any(|r| {
                let ins = self.ins(r);
                let op = ins.op();
                ins.t.is_guard()
                    || (op != IrOp::NOP
                        && (!matches!(op.info().class, super::OpClass::Pure | super::OpClass::Addr | super::OpClass::Load)
                            || op == IrOp::CALLL))
            });
            if !exits {
                keep[i] = false;
                any = true;
            }
        }
        if !any {
            return;
        }
        let mut snaps = Vec::with_capacity(len);
        let mut map = Vec::with_capacity(self.snapmap.len());
        for (i, mut snap) in self.snaps.iter().copied().enumerate() {
            if !keep[i] {
                continue;
            }
            let start = snap.mapofs as usize;
            let end = start + usize::from(snap.nent);
            snap.mapofs = map.len() as u32;
            map.extend_from_slice(&self.snapmap[start..end]);
            snaps.push(snap);
        }
        self.snaps = snaps;
        self.snapmap = map;
    }

    /// The snapshots, in instruction order.
    pub fn snaps(&self) -> &[SnapShot] {
        &self.snaps
    }

    /// Snapshot `n`, mutably (exit counters, `mcofs`).
    pub fn snap_mut(&mut self, n: u32) -> Option<&mut SnapShot> {
        self.snaps.get_mut(n as usize)
    }

    /// Value and deferred-store entries of snapshot `n`, excluding frame records.
    pub(crate) fn snap_values(&self, n: u32) -> impl Iterator<Item = &SnapEntry> {
        crate::ir::snap::values(self.snap_entries(n))
    }

    /// Mutable value and deferred-store entries of snapshot `n`, excluding frame records.
    pub(crate) fn snap_values_mut(&mut self, n: u32) -> impl Iterator<Item = &mut SnapEntry> {
        crate::ir::snap::records_mut(self.snap_entries_mut(n)).filter(|entry| !entry.is_frame())
    }

    /// The map words of snapshot `n`.
    pub fn snap_entries(&self, n: u32) -> &[SnapEntry] {
        match self.snaps.get(n as usize) {
            Some(snap) => {
                let start = snap.mapofs as usize;
                let end = (start + snap.nent as usize).min(self.snapmap.len());
                self.snapmap.get(start..end).unwrap_or_default()
            }
            None => &[],
        }
    }

    /// Prepends `extra(n)` to the map of every snapshot `n` (the store-deferral pass adds its
    /// entries at the front, jit-ir.md §5.10); the map is rebuilt in snapshot order.
    pub fn prepend_snap_entries(
        &mut self,
        mut extra: impl FnMut(u32) -> Vec<SnapEntry>,
    ) -> Result<(), IrError> {
        self.prepend_snap_entries_with(|number, out| out.extend_from_slice(&extra(number)))
    }

    /// Like [`Self::prepend_snap_entries`], appending each snapshot's prepended entries
    /// directly into the rebuilt map buffer with no per-snapshot allocation.
    pub fn prepend_snap_entries_with(
        &mut self,
        mut extra: impl FnMut(u32, &mut Vec<SnapEntry>),
    ) -> Result<(), IrError> {
        let mut map = Vec::with_capacity(self.snapmap.len());
        let mut snaps = self.snaps.clone();
        for (n, snap) in snaps.iter_mut().enumerate() {
            let number = u32::try_from(n).map_err(|_| IrError::SnapshotTooLarge)?;
            let mapofs = u32::try_from(map.len()).map_err(|_| IrError::SnapshotTooLarge)?;
            extra(number, &mut map);
            map.extend_from_slice(self.snap_entries(number));
            snap.nent = u16::try_from(map.len() - mapofs as usize)
                .map_err(|_| IrError::SnapshotTooLarge)?;
            snap.mapofs = mapofs;
        }
        self.snapmap = map;
        self.snaps = snaps;
        Ok(())
    }

    /// The map words of snapshot `n`, mutably (the sink pass sets `SINK`).
    pub fn snap_entries_mut(&mut self, n: u32) -> &mut [SnapEntry] {
        match self.snaps.get(n as usize) {
            Some(snap) => {
                let start = snap.mapofs as usize;
                let end = (start + snap.nent as usize).min(self.snapmap.len());
                self.snapmap.get_mut(start..end).unwrap_or_default()
            }
            None => &mut [],
        }
    }

    /// The snapshot in effect at instruction `r`: the last one whose first covered
    /// instruction is at or before `r`.
    pub fn snapshot_at(&self, r: IrRef) -> Option<u32> {
        let count = self.snaps.partition_point(|snap| snap.ins <= r);
        count.checked_sub(1).map(|n| n as u32)
    }

    /// Register and spill slot of `r` at exit `snapno` after assembly: `RENAME`s of `r` whose
    /// snapshot is at or below `snapno` override the register; the one with the highest
    /// snapshot number wins (LuaJIT `snap_renameref`, lj_snap.c:398-406).
    pub fn regsp(&self, snapno: u32, r: IrRef) -> (u8, u16) {
        let ins = self.ins(r);
        let Some(first) = self.first_rename else {
            return (ins.r(), ins.s());
        };
        let mut best: Option<(u16, IrIns)> = None;
        for rename_ref in (first.0..self.nins().0).map(IrRef) {
            let rename = self.ins(rename_ref);
            if rename.op() == IrOp::RENAME
                && rename.op1 == r.0
                && u32::from(rename.op2) <= snapno
                && best.is_none_or(|(snap, _)| rename.op2 > snap)
            {
                best = Some((rename.op2, rename));
            }
        }
        match best {
            Some((_, rename)) => (rename.r(), rename.s()),
            None => (ins.r(), ins.s()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::RID_NONE;

    #[test]
    fn fixed_slots() {
        let buf = IrBuf::new(1, 4, 0, 0);
        assert_eq!(buf.op(IrRef::BASE), IrOp::BASE);
        assert_eq!(buf.op(IrRef::TH), IrOp::TH);
        assert_eq!(buf.nins(), IrRef::FIRST);
        assert_eq!(buf.ty(IrRef::NONE), IrType::NONE);
        assert_eq!(buf.ty(IrRef::TRUE), IrType::TRUE);
        assert_eq!(buf.nk(), IrRef::TRUE);
        assert_eq!(
            buf.const_bits(IrRef::NONE),
            Some(abi::Value::NONE.to_bits())
        );
        assert_eq!(
            buf.const_refs(),
            vec![IrRef::NONE, IrRef::FALSE, IrRef::TRUE]
        );
    }

    #[test]
    fn a_buffer_made_from_parked_vectors_starts_empty() {
        let fresh = IrBuf::new(2, 9, 1, 3);
        for _ in 0..4 {
            let mut used = IrBuf::new(1, 0, 0, 0);
            let k = used.kint(7).expect("room");
            used.emit(IrOp::ADD, IrType::INT, k.0, k.0).expect("room");
            used.snapshot(5, 3, 0, 0, &[SnapEntry::new(1, k, 0)]).expect("room");
            let copy = used.clone();
            assert_eq!(copy, used);
            drop(used);
            drop(copy);
        }
        assert_eq!(IrBuf::new(2, 9, 1, 3), fresh);
    }

    /// Constants interned past a mark go away with their chain links: the older constants
    /// of the same opcodes are found again, and a new one takes the freed slots.
    #[test]
    fn rolled_back_constants_leave_the_older_ones_interned() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let one = buf.kint(1).expect("room");
        let wide = buf.k32(IrType::U32, 9).expect("room");
        let mark = buf.nk();
        buf.kint(0).expect("room");
        buf.k32(IrType::U32, 10).expect("room");
        buf.kflt(2.5).expect("room");
        buf.rollback_consts(mark);
        assert_eq!(buf.nk(), mark);
        assert_eq!(buf.const_refs(), vec![IrRef::NONE, IrRef::FALSE, IrRef::TRUE, one, wide]);
        assert_eq!(buf.kint(1), Ok(one));
        assert_eq!(buf.k32(IrType::U32, 9), Ok(wide));
        let zero = buf.kint(0).expect("room");
        assert_eq!(zero, IrRef(mark.0 - 1));
        assert_eq!(buf.payload(zero), 0);
    }

    /// Interning goes through the hash index in chain and register mode alike: thousands of
    /// constants each come back as the slot first made, a clone finds them too, constants of
    /// another opcode or type with the same bits stay distinct, and a rollback followed by
    /// more constants interns the new ones afresh.
    #[test]
    fn constants_intern_through_the_index_in_both_modes() {
        for assembled in [false, true] {
            let mut buf = IrBuf::new(1, 0, 0, 0);
            buf.assembled = assembled;
            let wide: Vec<IrRef> = (0..2000).map(|i| buf.ki64(i).expect("room")).collect();
            let words: Vec<IrRef> = (0..1000).map(|i| buf.k32(IrType::U32, i).expect("room")).collect();
            let mut copy = buf.clone();
            for (i, &r) in wide.iter().enumerate() {
                assert_eq!(buf.ki64(i as i64), Ok(r));
            }
            for (i, &r) in words.iter().enumerate() {
                assert_eq!(buf.k32(IrType::U32, i as u32), Ok(r));
            }
            assert_eq!(copy.ki64(1999), Ok(wide[1999]));
            assert_eq!(copy.k32(IrType::U32, 999), Ok(words[999]));
            let int = buf.kint(5).expect("room");
            assert_ne!(int, wide[5]);
            let signed = buf.k32(IrType::I32, 5).expect("room");
            assert_ne!(signed, words[5]);
            assert_eq!(buf.k32(IrType::I32, 5), Ok(signed));
            let mark = buf.nk();
            let dropped = buf.ki64(-1).expect("room");
            buf.rollback_consts(mark);
            assert_eq!(buf.ki64(7), Ok(wide[7]));
            let again = buf.ki64(-2).expect("room");
            assert_eq!(again, dropped, "the freed slot");
            assert_eq!(buf.payload(again), (-2_i64) as u64);
            assert_eq!(buf.ki64(-2), Ok(again));
        }
    }

    #[test]
    fn constants_are_interned_and_two_slot() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let one = buf.kint(1).expect("room");
        assert_eq!(one, IrRef(REF_BIAS - 4));
        assert_eq!(buf.nk(), IrRef(REF_BIAS - 5));
        assert_eq!(buf.kint(1), Ok(one));
        let two = buf.kint(2).expect("room");
        assert_eq!(two, IrRef(REF_BIAS - 6));
        assert_eq!(buf.payload(two), 2);
        assert_eq!(buf.const_raw(two), Some(2 << 17));
        let k = buf.k32(IrType::U32, 0xdead_beef).expect("room");
        assert_eq!(buf.k32(IrType::U32, 0xdead_beef), Ok(k));
        assert_eq!(buf.const_raw(k), Some(0xdead_beef));
        let neg = buf.k32(IrType::I32, (-5_i32) as u32).expect("room");
        assert_eq!(buf.const_raw(neg), Some((-5_i64) as u64));
        let nan = buf.kflt(f64::NAN).expect("room");
        assert_eq!(buf.payload(nan), 0x7ff8_0000_0000_0000);
        assert_eq!(
            buf.const_refs(),
            vec![
                IrRef::NONE,
                IrRef::FALSE,
                IrRef::TRUE,
                one,
                two,
                k,
                neg,
                nan
            ]
        );
        assert!(buf.is_const_slot(two) && !buf.is_const_slot(IrRef(two.0 - 1)));
    }

    #[test]
    fn cse_finds_identical_instructions() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let one = buf.kint(1).expect("room");
        let s = buf
            .emit(IrOp::SLOAD, IrType::INT.guarded(), 1, 0x11)
            .expect("room");
        let a = buf
            .cse(IrOp::ADDOV, IrType::INT.guarded(), s.0, one.0)
            .expect("room");
        let b = buf
            .cse(IrOp::ADDOV, IrType::INT.guarded(), s.0, one.0)
            .expect("room");
        assert_eq!(a, b);
        let c = buf
            .cse(IrOp::ADDOV, IrType::INT.guarded(), a.0, one.0)
            .expect("room");
        assert_ne!(c, a);
        assert_eq!(buf.chain(IrOp::ADDOV), c);
        assert_eq!(buf.ins(c).prev, a.0);
        buf.rollback(c);
        assert_eq!(buf.chain(IrOp::ADDOV), a);
        assert_eq!(buf.nins(), c);
    }

    #[test]
    fn reorder_remaps_operands_snapshots_and_chains() {
        // a, b, [snap 0] x = a + b, [snap 1: x] guard x >= a, y = a * a, [snap 2: x, y].
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let flt = IrType::FLT;
        let a = buf.emit(IrOp::SLOAD, flt, 0, 0).expect("room");
        let b = buf.emit(IrOp::SLOAD, flt, 1, 0).expect("room");
        buf.snapshot(4, 2, 0, 0, &[]).expect("room");
        let x = buf.emit(IrOp::ADD, flt, a.0, b.0).expect("room");
        buf.snapshot(5, 2, 0, 0, &[SnapEntry::new(0, x, 0)])
            .expect("room");
        let guard = buf
            .emit(IrOp::GE, IrType::NIL.guarded(), x.0, a.0)
            .expect("room");
        assert_eq!(buf.snapshot_at(guard), Some(1));
        let y = buf.emit(IrOp::MUL, flt, a.0, a.0).expect("room");
        let store = SnapEntry::store(x, crate::ir::StoreTarget::Inline(1), y);
        buf.snapshot(
            6,
            2,
            0,
            0,
            &[store, SnapEntry::new(0, x, 0), SnapEntry::new(1, y, 0)],
        )
        .expect("room");
        // `y` moves in front of `x`.
        let (new_y, new_x, new_guard) = (x, IrRef(x.0 + 1), IrRef(x.0 + 2));
        let insts = vec![
            buf.ins(IrRef::BASE),
            buf.ins(IrRef::TH),
            buf.ins(a),
            buf.ins(b),
            buf.ins(y),
            buf.ins(x),
            IrIns::new(IrOp::GE, IrType::NIL.guarded(), new_x.0, a.0),
        ];
        let map = [IrRef::BASE, IrRef::TH, a, b, new_x, new_guard, new_y];
        buf.reorder(insts, &map).expect("fits");
        assert_eq!(buf.op(new_y), IrOp::MUL);
        assert_eq!(buf.op(new_x), IrOp::ADD);
        assert_eq!(buf.ins(new_guard).ref1(), new_x);
        // Each snapshot starts behind what came before it: the guard keeps snapshot 1.
        let starts: Vec<IrRef> = buf.snaps().iter().map(|snap| snap.ins).collect();
        assert_eq!(starts, [new_y, new_guard, buf.nins()]);
        assert_eq!(buf.snapshot_at(new_guard), Some(1));
        assert_eq!(buf.snap_entries(1), &[SnapEntry::new(0, new_x, 0)]);
        assert_eq!(
            buf.snap_entries(2),
            &[
                SnapEntry::store(new_x, crate::ir::StoreTarget::Inline(1), new_y),
                SnapEntry::new(0, new_x, 0),
                SnapEntry::new(1, new_y, 0)
            ]
        );
        assert_eq!(buf.chain(IrOp::ADD), new_x);
        assert_eq!(buf.chain(IrOp::MUL), new_y);
        assert_eq!(buf.ins(b).prev, a.0);
    }

    #[test]
    fn snapshots_merge_and_lookup() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let first = buf
            .snapshot(4, 3, 0, 0, &[SnapEntry::new(0, IrRef::NONE, 0)])
            .expect("room");
        let merged = buf.snapshot(5, 3, 0, 0, &[]).expect("room");
        assert_eq!(first, merged);
        assert_eq!(buf.snaps().len(), 1);
        assert_eq!(buf.snaps()[0].pc, 5);
        let s = buf.emit(IrOp::SLOAD, IrType::VAL, 0, 0).expect("room");
        let second = buf
            .snapshot(6, 3, 0, 0, &[SnapEntry::new(1, s, 0)])
            .expect("room");
        assert_eq!(second, 1);
        assert_eq!(buf.snapshot_at(s), Some(0));
        assert_eq!(buf.snapshot_at(buf.nins()), Some(1));
        assert_eq!(buf.snapshot_at(IrRef::BASE), None);
        assert_eq!(buf.snap_entries(1), &[SnapEntry::new(1, s, 0)]);
        assert_eq!(buf.snap_entries(7), &[]);
    }

    #[test]
    fn nop_unlinks_and_rebuild_relinks() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let a = buf.emit(IrOp::SLOAD, IrType::VAL, 0, 0).expect("room");
        let b = buf.emit(IrOp::SLOAD, IrType::VAL, 1, 0).expect("room");
        let c = buf.emit(IrOp::SLOAD, IrType::VAL, 2, 0).expect("room");
        buf.nop(b);
        assert_eq!(buf.op(b), IrOp::NOP);
        assert_eq!(buf.chain(IrOp::SLOAD), c);
        assert_eq!(buf.ins(c).prev, a.0);
        buf.nop(c);
        assert_eq!(buf.chain(IrOp::SLOAD), a);
        let d = buf.emit(IrOp::SLOAD, IrType::VAL, 3, 0).expect("room");
        *buf.ins_mut(a).expect("ins") = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
        buf.rebuild_chains();
        assert_eq!(buf.chain(IrOp::SLOAD), d);
        assert_eq!(buf.ins(d).prev, 0);
        assert_eq!(buf.chain(IrOp::NOP), c);
        assert_eq!(buf.chain(IrOp::KPRI), IrRef::TRUE);
    }

    #[test]
    fn regsp_follows_renames() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let v = buf.emit(IrOp::SLOAD, IrType::VAL, 0, 0).expect("room");
        let r1 = buf.emit(IrOp::RENAME, IrType::NIL, v.0, 5).expect("room");
        let r2 = buf.emit(IrOp::RENAME, IrType::NIL, v.0, 3).expect("room");
        buf.assembled = true;
        buf.ins_mut(v).expect("ins").set_regsp(7, 0);
        buf.ins_mut(r1).expect("ins").set_regsp(9, 0);
        buf.ins_mut(r2).expect("ins").set_regsp(11, 0);
        assert_eq!(buf.regsp(2, v), (7, 0));
        assert_eq!(buf.regsp(4, v), (11, 0));
        assert_eq!(buf.regsp(6, v), (9, 0));
        assert_ne!(buf.regsp(6, v).0, RID_NONE);
    }
}
