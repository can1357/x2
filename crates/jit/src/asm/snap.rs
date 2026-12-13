//! Snapshots in the assembler (LuaJIT `lj_asm.c` 923-1103) and the runtime snapshots built
//! from the final allocation (docs/contracts/jit-ir.md §5.3, §7.5).
//!
//! Every guard exits through the snapshot in effect at it. Before the first guard of a
//! snapshot (in the backward pass) every value the snapshot restores gets a location: a free
//! register, held *weakly* (an eviction needs no reload, the exit reads the spill slot), or a
//! spill slot. All guards of one snapshot share its exit, so a value renamed between two of
//! them must be spilled ([`Asm::snap_prep`]).

use abi::{CALLER_BASE_SLOT, FUNC_SLOT, FrameRet, INFO_SLOT, RET_SLOT, Value};
use std::sync::Arc;

use crate::asm::{Asm, AsmError, Backend, UseInfo, has_reg};
use crate::ir::sunk::SunkTarget;
use crate::ir::types::box_bits;
use crate::ir::{FrameData, IrBuf, IrOp, IrRef, IrType, RID_SINK, RID_SUNK, SnapEntry};
use crate::trace::{
    BoxType, ExitKind, ExitSnapshot, FrameRecord, GenRecord, Loc, RestoreEntry, StoreRecord,
    SunkKind, SunkRecord, SunkValue, SunkWrite,
};

/// Value entries of a snapshot as `(slot, ref)`.
pub type SlotValues = Vec<(u32, IrRef)>;

impl<B: Backend> Asm<'_, B> {
    /// Moves to the previous snapshot when the walk crosses the current one's first
    /// instruction (LuaJIT `asm_snap_prev`), recording where each snapshot's code starts.
    pub(crate) fn snap_prev(&mut self) {
        if self.curins >= self.snapref {
            return;
        }
        let pos = self.be.pos();
        loop {
            if let Some(slot) = self.snappos.get_mut(self.snapno as usize) {
                *slot = pos;
            }
            if self.snapno == 0 {
                return;
            }
            self.snapno -= 1;
            self.snapref = self.ir.snaps()[self.snapno as usize].ins;
            if self.curins >= self.snapref {
                break;
            }
        }
        self.snapalloc = true;
    }

    /// Records the start of the snapshots still open at the trace head.
    pub(crate) fn snap_finish(&mut self) {
        let pos = self.be.pos();
        let end = (self.snapno as usize + 1).min(self.snappos.len());
        for slot in &mut self.snappos[..end] {
            *slot = pos;
        }
    }

    /// Prepares the current snapshot for a guard (LuaJIT `asm_snap_prep`): allocates its
    /// values on the first guard; on later ones spills values renamed since.
    pub fn snap_prep(&mut self) -> Result<(), AsmError> {
        if self.snapalloc {
            self.snapalloc = false;
            self.snap_alloc(self.snapno)?;
            self.snaprename = self.ir.nins();
            return Ok(());
        }
        while self.snaprename < self.ir.nins() {
            let rename = self.snaprename;
            let target = self.ir.ins(rename).ref1();
            if self.ir.op(rename) == IrOp::RENAME && self.snaprefs.contains(&target) {
                self.spill_slot(target)?;
                if let Some(ins) = self.ir.ins_mut(rename) {
                    // A snapshot number no exit has: the rename never applies.
                    ins.op2 = crate::ir::REF_BIAS - 1;
                }
            }
            self.snaprename = IrRef(rename.0 + 1);
        }
        Ok(())
    }

    /// Gives every value snapshot `snapno` restores a register or spill slot (LuaJIT
    /// `asm_snap_alloc`).
    pub(crate) fn snap_alloc(&mut self, snapno: u32) -> Result<(), AsmError> {
        self.snaprefs.clear();
        let Some(snap) = self.ir.snaps().get(snapno as usize).copied() else {
            return Ok(());
        };
        if snap.is_sync() {
            return Ok(());
        }
        // Entries are read one at a time (each a copy): allocating values borrows `self`.
        let mut cursor = crate::ir::snap::Cursor::default();
        while let Some((_, &entry)) = cursor.next(self.ir.snap_entries(snapno)) {
            if entry.is_frame() {
                // A generator marker's object is restored too (jit-ir.md §5.8).
                if entry.is_gen() && !entry.value().is_const() {
                    self.snap_alloc1(entry.value())?;
                }
                continue;
            }
            if entry.is_store() {
                // A deferred store (jit-ir.md §5.10): the exit writes the value into the object.
                self.snap_alloc1(entry.store_object())?;
                self.snap_alloc1(entry.value())?;
                continue;
            }
            if !entry.is_norestore() && !entry.value().is_const() {
                self.snap_alloc1(entry.value())?;
            }
        }
        Ok(())
    }

    /// The value entries of snapshot `snapno` an exit would write, as `(slot, ref)`: what
    /// `CALLG` writes back before stepping (jit-ir.md §5.5), the slots of inlined frames
    /// included (their headers are [`Self::step_frames`]).
    pub fn snapshot_stores(&self, snapno: u32) -> Result<Vec<(u32, IrRef)>, AsmError> {
        let mut out = Vec::new();
        for entry in self.ir.snap_values(snapno) {
            if entry.is_sink() {
                return Err(AsmError::BadIr(
                    "CALLG with a sunk allocation in its snapshot",
                ));
            }
            if entry.is_store() {
                return Err(AsmError::BadIr("CALLG or link with a deferred store"));
            }
            if !entry.is_norestore() {
                out.push((entry.slot(), entry.value()));
            }
        }
        Ok(out)
    }

    /// The inlined frames of snapshot `snapno` as the `CALLG` it belongs to makes them real
    /// before stepping in the innermost one (jit-ir.md §5.5): the header words
    /// [`crate::exit::restore`] writes for the same markers. `None` in the loop frame.
    pub fn step_frames(&self, snapno: u32) -> Result<Option<StepFrames>, AsmError> {
        let entries = self.ir.snap_entries(snapno);
        let mut out: Option<StepFrames> = None;
        let mut kinds = Vec::new();
        let mut caller = (0_u32, self.input.code_addr);
        for (index, entry) in crate::ir::snap::records(entries) {
            if !entry.is_frame() {
                continue;
            }
            if entry.is_gen() {
                return Err(AsmError::BadIr("CALLG in an inlined generator body"));
            }
            let frame = frame_record(self.ir, *entry, entries.get(index + 1).copied())?;
            let code = frame
                .function
                .code()
                .filter(|_| !frame.eager_lazy())
                .ok_or(AsmError::BadIr("CALLG in a frame an exit completes"))?;
            let header = |slot: isize| {
                frame
                    .base_slot
                    .checked_add_signed(slot as i32)
                    .ok_or(AsmError::BadIr("malformed call window"))
            };
            let (kind, info) = frame.header();
            let resume = caller.1.wrapping_add(4 * u64::from(frame.ret_pc)) as usize;
            let ret = FrameRet::new(core::ptr::with_exposed_provenance(resume), kind);
            let frames = out.get_or_insert_default();
            frames.links.push((header(CALLER_BASE_SLOT)?, caller.0));
            frames.words.push((header(RET_SLOT)?, ret.to_value().to_bits()));
            if let Some(function) = frame.function.constant() {
                frames.words.push((header(FUNC_SLOT)?, function.to_bits()));
            }
            frames.words.push((header(INFO_SLOT)?, info.to_value().to_bits()));
            kinds.push(kind);
            frames.top = frames.top.max(frame.top());
            caller = (frame.base_slot, code.at(0).addr() as u64);
        }
        if let Some(frames) = &mut out {
            (frames.base_slot, frames.code_addr) = caller;
            if kinds.len() > crate::exit::STEP_FRAMES_MAX {
                return Err(AsmError::BadIr("CALLG in too many inlined frames"));
            }
            frames.frames = kinds.len() as u64;
            // (The helper counts the frames from the innermost.)
            for (n, kind) in kinds.iter().rev().enumerate() {
                match kind {
                    abi::FrameKind::Gen => frames.frames |= 1 << (crate::exit::STEP_GEN_SHIFT + n as u32),
                    abi::FrameKind::Cont => frames.frames |= crate::exit::STEP_CONT,
                    _ => {}
                }
            }
            frames.top = frames.top.max(u32::from(self.ir.snaps()[snapno as usize].topslot));
        }
        Ok(out)
    }

    /// The pc a helper call at `r` publishes as `th.pc` (jit-ir.md §6, §5.7): the pc of the
    /// snapshot in effect; inside inlined frames, the last word of the loop frame's call
    /// instruction (the outermost frame marker's resume pc minus one word).
    pub fn publish_pc(&self, r: IrRef) -> u32 {
        // One rule shared with the debug GC-slot check (`ir::snap::published_pc`).
        crate::ir::snap::published_pc(self.ir, r)
    }

    /// The value entries of snapshot `snapno` as `(slot, ref)` (slots relative to the trace's
    /// BASE, `NORESTORE` entries left out) and its frames, outermost first: what an
    /// up-recursion link writes into memory (jit-ir.md §7.7).
    pub fn snapshot_frames(&self, snapno: u32) -> Result<(SlotValues, Vec<FrameRecord>), AsmError> {
        let entries = self.ir.snap_entries(snapno);
        let (mut values, mut frames) = (Vec::new(), Vec::new());
        for (index, entry) in crate::ir::snap::records(entries) {
            if entry.is_gen() {
                return Err(AsmError::BadIr("link inside an inlined generator frame"));
            }
            if entry.is_frame() {
                frames.push(frame_record(
                    self.ir,
                    *entry,
                    entries.get(index + 1).copied(),
                )?);
                continue;
            }
            if entry.is_sink() {
                return Err(AsmError::BadIr(
                    "link with a sunk allocation in its snapshot",
                ));
            }
            if entry.is_store() {
                return Err(AsmError::BadIr("link with a deferred store"));
            }
            if !entry.is_norestore() {
                values.push((entry.slot(), entry.value()));
            }
        }
        Ok((values, frames))
    }

    /// Linked tails can emit without `snap_alloc`, but their final exit still needs
    /// locations for its values. Mark SLOADs before tail emission can evict them.
    pub(crate) fn mark_tail_snapshot(&mut self, snapno: u32) {
        let mut cursor = crate::ir::snap::Cursor::default();
        while let Some((_, &entry)) = cursor.next(self.ir.snap_entries(snapno)) {
            let frame = entry.is_frame();
            let r = entry.value();
            if (!entry.is_norestore() || frame) && self.ir.op(r) == IrOp::SLOAD {
                self.use_info_mut(r).flags |= UseInfo::SNAPSHOT;
            }
            if entry.is_store() {
                let object = entry.store_object();
                if self.ir.op(object) == IrOp::SLOAD {
                    self.use_info_mut(object).flags |= UseInfo::SNAPSHOT;
                }
            }
        }
    }

    /// Allocates one value a snapshot restores (LuaJIT `asm_snap_alloc1`): a sunk allocation
    /// allocates the values of its sunk stores instead.
    fn snap_alloc1(&mut self, r: IrRef) -> Result<(), AsmError> {
        if r.is_const() || r == IrRef::BASE || r == IrRef::TH {
            return Ok(());
        }
        let reg = self.reg(r);
        let sunk = reg == RID_SINK || reg == RID_SUNK;
        // Sunk objects may refer to each other (nested and cyclic sinking): each once.
        if sunk && self.snaprefs.contains(&r) {
            return Ok(());
        }
        // An already processed exit may read this register later in program order.
        // Restoring it without a spill would lose the exit's final location.
        self.use_info_mut(r).flags |= UseInfo::SNAPSHOT;
        self.snaprefs.push(r);
        if self.used(r) {
            return Ok(());
        }
        if sunk {
            // The allocation keeps `RID_SINK`: `ir::sunk::sunk_object` builds the exit's
            // object from it after assembly. A `NEWITER`'s sequence is restored too.
            if self.ir.op(r) == IrOp::NEWITER {
                self.snap_alloc1(self.ir.ins(r).ref1())?;
            }
            if self.ir.op(r) == IrOp::NEWMETHOD {
                self.snap_alloc1(self.ir.ins(r).ref2())?;
            }
            if self.ir.op(r) == IrOp::NEWDICT {
                let pairs = crate::ir::sunk::dict_fields(self.ir, self.ir.ins(r))
                    .ok_or(AsmError::BadIr("invalid sunk dictionary"))?;
                for (_, value) in pairs {
                    self.snap_alloc1(value)?;
                }
            }
            if matches!(self.ir.op(r), IrOp::VSTR | IrOp::NEWFUNC) {
                // A recipe's arguments (a string plan's inputs, a function's parent and
                // window) are what the exit calls its constructor with.
                let args = crate::ir::sunk::format_args(self.ir, self.ir.ins(r).ref1())
                    .ok_or(AsmError::BadIr("invalid sunk recipe"))?;
                for arg in args {
                    self.snap_alloc1(arg)?;
                }
            }
            if self.ir.op(r) == IrOp::XLOAD
                && let Some(load) = crate::opt::bigfuse::output_load(self.ir, r)
            {
                // A fused region's output is computed again from the region's inputs.
                let args = crate::opt::bigfuse::chain_values(self.ir, load.call)
                    .ok_or(AsmError::BadIr("invalid fused region call"))?;
                for arg in args {
                    self.snap_alloc1(arg)?;
                }
            }
            if self.ir.op(r) == IrOp::NEWMATCH {
                // A match array is made again from its subject and starting `lastIndex`.
                let [_, subject, last_index] = crate::ir::sunk::match_args(self.ir, self.ir.ins(r).ref1())
                    .ok_or(AsmError::BadIr("bad NEWMATCH arguments"))?;
                self.snap_alloc1(subject)?;
                self.snap_alloc1(last_index)?;
            }
            let mut store = self.snapref;
            while store.0 > r.0 + 1 {
                store = IrRef(store.0 - 1);
                let ins = self.ir.ins(store);
                if ins.r() == RID_SINK && sunk_store_owner(self.ir, store) == Some(r) {
                    self.snap_alloc1(ins.ref2())?;
                }
            }
            return Ok(());
        }
        let allow = self.class(r);
        if self.free.intersect(allow).is_empty() {
            self.spill_slot(r)?;
        } else {
            let reg = self.alloc_ref(r, allow)?;
            if !self.ir.ty(r).is_phi() {
                self.weak = self.weak.with(reg);
            }
        }
        Ok(())
    }
}

/// The `RENAME`s of an assembled trace by renamed instruction: [`IrBuf::regsp`] without its
/// scan of every instruction, for the lookup per snapshot entry of [`exit_snapshots`].
#[derive(Default)]
struct Renames {
    /// `(renamed instruction, snapshot, register, spill slot)` by instruction then snapshot,
    /// equal pairs in instruction order.
    sorted: Vec<(u16, u16, u8, u16)>,
}

impl Renames {
    /// [`IrBuf::regsp`]: the register and spill slot of `r` at exit `snapno`.
    fn regsp(&self, ir: &IrBuf, snapno: u32, r: IrRef) -> (u8, u16) {
        let start = self.sorted.partition_point(|rename| rename.0 < r.0);
        let mut best: Option<(u16, u8, u16)> = None;
        for &(renamed, snap, reg, slot) in &self.sorted[start..] {
            if renamed != r.0 || u32::from(snap) > snapno {
                break;
            }
            if best.is_none_or(|(found, ..)| snap > found) {
                best = Some((snap, reg, slot));
            }
        }
        best.map_or_else(
            || {
                let ins = ir.ins(r);
                (ins.r(), ins.s())
            },
            |(_, reg, slot)| (reg, slot),
        )
    }
}

/// The allocation a sunk store writes into (`ir::sunk::store_target`, LuaJIT
/// `sink_checkalloc`).
fn sunk_store_owner(ir: &IrBuf, store: IrRef) -> Option<IrRef> {
    crate::ir::sunk::store_target(ir, ir.ins(store)).map(|(owner, _)| owner)
}

/// How the exit boxes a value of type `t`.
fn box_type(t: IrType) -> Option<BoxType> {
    let t = t.base();
    Some(match t {
        IrType::INT => BoxType::Int,
        IrType::FLT => BoxType::Float,
        // A wide int (jit-ir.md §2.1): an immediate, or a big int the exit allocates.
        IrType::I64 => BoxType::Wide,
        IrType::BOOL => BoxType::Bool,
        IrType::VAL | IrType::NONE | IrType::FALSE | IrType::TRUE => BoxType::Value,
        _ if t.is_heap() => BoxType::Ptr(t.kind()?),
        _ => return None,
    })
}

/// What exit `snapno` materialises for the sunk object `object` (jit-ir.md §5.6): its kind and
/// stores, a value that is another sunk object of the exit (`sunk`, in record order) as
/// [`Loc::Sunk`].
fn sunk_record(
    ir: &IrBuf,
    renames: &Renames,
    snapno: u32,
    object: &crate::ir::sunk::SunkObject,
    sunk: &[IrRef],
) -> Result<SunkRecord, AsmError> {
    let value_of = |r: IrRef| -> Result<SunkValue, AsmError> {
        if let Some(index) = sunk.iter().position(|object| *object == r) {
            let index =
                u16::try_from(index).map_err(|_| AsmError::BadIr("too many sunk objects"))?;
            return Ok(SunkValue {
                ty: BoxType::Value,
                loc: Loc::Sunk(index),
            });
        }
        let (loc, ty) = location(ir, renames, snapno, r)?;
        Ok(SunkValue { ty, loc })
    };
    let kind = match object.op {
        IrOp::XLOAD => {
            let load = crate::opt::bigfuse::output_load(ir, object.alloc)
                .ok_or(AsmError::BadIr("sunk XLOAD is not a fused output"))?;
            let (site, output, node) = crate::opt::bigfuse::output_node(ir, &load)
                .ok_or(AsmError::BadIr("fused output without a site"))?;
            let values = crate::opt::bigfuse::chain_values(ir, load.call)
                .ok_or(AsmError::BadIr("invalid fused region call"))?;
            // The operands, in input order, as the record's "stores" (`Item(k)`).
            let mut stores = Vec::with_capacity(values.len());
            for (k, &value) in values.iter().enumerate() {
                let value = value_of(value)?;
                // The sink pass keeps code operands real: the exit reads them as values.
                if matches!(value.loc, Loc::Sunk(_)) {
                    return Err(AsmError::BadIr("a sunk fused region input"));
                }
                stores.push(SunkWrite {
                    target: crate::ir::sunk::SunkTarget::Item(k as i64),
                    ty: Some(value.ty),
                    loc: value.loc,
                });
            }
            return Ok(SunkRecord { kind: SunkKind::FusedInt { site: site as usize, output, node }, stores });
        }
        IrOp::VSTR => {
            let [plan, a, b, c, d] = crate::ir::sunk::format_args(ir, ir.ins(object.alloc).ref1())
                .ok_or(AsmError::BadIr("invalid virtual string"))?;
            SunkKind::Format {
                plan: Value::from_bits(ir.const_bits(plan).ok_or(AsmError::BadIr("format plan"))?),
                args: [value_of(a)?, value_of(b)?, value_of(c)?, value_of(d)?],
            }
        }
        IrOp::NEWMATCH => {
            let [payload, subject, last_index] = crate::ir::sunk::match_args(ir, ir.ins(object.alloc).ref1())
                .ok_or(AsmError::BadIr("bad NEWMATCH arguments"))?;
            let (subject, last_index) = (value_of(subject)?, value_of(last_index)?);
            // The sink pass keeps its arguments real: the exit reads them as values.
            if matches!(subject.loc, Loc::Sunk(_)) || matches!(last_index.loc, Loc::Sunk(_)) {
                return Err(AsmError::BadIr("a sunk NEWMATCH argument"));
            }
            SunkKind::Match {
                payload: Value::from_bits(
                    ir.const_bits(payload).ok_or(AsmError::BadIr("NEWMATCH without a payload constant"))?,
                ),
                subject,
                last_index,
            }
        }
        IrOp::NEWMETHOD => SunkKind::Method(Value::from_bits(
            ir.const_bits(object.class)
                .ok_or(AsmError::BadIr("bound method without a function"))?,
        )),
        IrOp::NEWFUNC => {
            let [code, spec, parent, w0, w1] =
                crate::ir::sunk::format_args(ir, ir.ins(object.alloc).ref1())
                    .ok_or(AsmError::BadIr("bad NEWFUNC arguments"))?;
            let spec = ir
                .const_raw(spec)
                .ok_or(AsmError::BadIr("NEWFUNC without a spec constant"))?;
            SunkKind::Function {
                code: Value::from_bits(
                    ir.const_bits(code)
                        .ok_or(AsmError::BadIr("NEWFUNC without a code constant"))?,
                ),
                spec: spec.cast_signed(),
                args: {
                    let args = [value_of(parent)?, value_of(w0)?, value_of(w1)?];
                    // The sink pass keeps call arguments real: the exit reads them as values.
                    if args.iter().any(|arg| matches!(arg.loc, Loc::Sunk(_))) {
                        return Err(AsmError::BadIr("a sunk NEWFUNC argument"));
                    }
                    args
                },
            }
        }
        IrOp::NEWBIGINT => SunkKind::BigInt(Value::from_bits(
            ir.const_bits(object.class)
                .ok_or(AsmError::BadIr("NEWBIGINT without a type constant"))?,
        )),
        IrOp::NEWTYPED => SunkKind::TypedArray {
            class: Value::from_bits(ir.const_bits(object.class)
                .ok_or(AsmError::BadIr("NEWTYPED without a type constant"))?),
            spec: object.count,
        },
        IrOp::NEWDICT => SunkKind::Dict,
        IrOp::NEWCELL => SunkKind::Cell,
        IrOp::NEWCOMPACTDICT => SunkKind::CompactDict(Value::from_bits(
            ir.const_bits(object.class).ok_or(AsmError::BadIr("missing JS literal template"))?,
        )),
        IrOp::NEWTUPLE => SunkKind::Tuple(object.count),
        IrOp::NEWLIST => SunkKind::List(object.count),
        IrOp::NEWSTRJOIN => SunkKind::JoinedString(object.count),

        IrOp::NEWSTR => SunkKind::String(Value::from_bits(
            ir.const_bits(object.class)
                .ok_or(AsmError::BadIr("NEWSTR without a constant template"))?,
        )),
        IrOp::NEWITER if object.count == crate::ir::ops::NEWITER_RANGE => SunkKind::RangeIter,
        IrOp::NEWITER => SunkKind::Iter {
            tuple: object.count != 0,
            sequence: value_of(object.class)?,
        },
        _ => {
            let class = ir
                .const_bits(object.class)
                .ok_or(AsmError::BadIr("NEWOBJ without a class constant"))?;
            SunkKind::Object {
                class: Value::from_bits(class),
                slots: object.count,
            }
        }
    };
    let mut stores = Vec::with_capacity(object.stores.len());
    if object.op == IrOp::NEWDICT {
        for (key, value) in crate::ir::sunk::dict_fields(ir, ir.ins(object.alloc))
            .ok_or(AsmError::BadIr("invalid sunk dictionary"))?
        {
            let value = value_of(value)?;
            stores.push(SunkWrite {
                target: crate::ir::sunk::SunkTarget::DictKey(
                    ir.const_bits(key).ok_or(AsmError::BadIr("nonconstant dictionary key"))?,
                ),
                ty: Some(value.ty),
                loc: value.loc,
            });
        }
    }
    for store in &object.stores {
        let (loc, ty) = if ir.ty(store.value).is_raw() {
            (place(ir, renames, snapno, store.value)?, None)
        } else {
            let value = value_of(store.value)?;
            (value.loc, Some(value.ty))
        };
        stores.push(SunkWrite {
            target: store.target,
            ty,
            loc,
        });
    }
    // Replay order (`exit::materialise`): inline values by index (appended in order), then
    // the other stores in program order (the `hdr.aux` counts the appends raise).
    stores.sort_by_key(|write| match write.target {
        crate::ir::sunk::SunkTarget::Inline(slot) => u32::from(slot),
        _ => u32::MAX,
    });
    Ok(SunkRecord { kind, stores })
}

/// The location of `r` at exit `snapno` (jit-ir.md §5.3) with its boxing.
fn location(
    ir: &IrBuf,
    renames: &Renames,
    snapno: u32,
    r: IrRef,
) -> Result<(Loc, BoxType), AsmError> {
    let ty = ir.ty(r);
    let boxing = if r.is_const() && ty.is_prim() {
        Some(BoxType::Value)
    } else {
        box_type(ty)
    };
    let boxing = boxing.ok_or(AsmError::BadIr("unboxable snapshot value"))?;
    Ok((place(ir, renames, snapno, r)?, boxing))
}

/// Where the raw word of `r` is at exit `snapno`: the constant, else the register a `RENAME`
/// gives, else the spill slot, else the register.
fn place(ir: &IrBuf, renames: &Renames, snapno: u32, r: IrRef) -> Result<Loc, AsmError> {
    if r.is_const() {
        let raw = ir
            .const_raw(r)
            .ok_or(AsmError::BadIr("bad constant in a snapshot"))?;
        return Ok(Loc::Const(raw));
    }
    let (reg, slot) = renames.regsp(ir, snapno, r);
    let loc = if slot != 0 {
        Loc::Spill(u16::from(slot))
    } else if has_reg(reg) && reg >= 32 {
        Loc::Fpr(reg - 32)
    } else if has_reg(reg) {
        Loc::Gpr(reg)
    } else {
        return Err(AsmError::BadAllocation);
    };
    Ok(loc)
}

/// The generator records of the snapshot entries `entries` that start at the first generator
/// marker (jit-ir.md §5.8): per marker, the object's location, its consumer's resume pc, A and
/// `GEN` frame flags, its image top and the image slots after it; each generator is suspended
/// at the next one's resume pc, the innermost at the exit pc `pc`. In a `running` snapshot (ADR
/// 0117) the records end at the first function frame marker; returns the records and the
/// entries they took.
fn generator_records(
    ir: &IrBuf,
    renames: &Renames,
    snapno: u32,
    entries: &[SnapEntry],
    pc: u32,
    running: bool,
) -> Result<(Vec<GenRecord>, usize), AsmError> {
    let mut out: Vec<GenRecord> = Vec::new();
    let mut used = entries.len();
    for (index, entry) in crate::ir::snap::records(entries) {
        if entry.is_gen() {
            let data = FrameData(entries.get(index + 1).map_or(0, |word| word.0));
            let (loc, ty) = location(ir, renames, snapno, entry.value())?;
            out.push(GenRecord {
                object: RestoreEntry { slot: 0, ty, loc },
                resume: data.resume(),
                suspend: 0,
                image_top: data.nargs().into(),
                slots: Vec::new(),
                ret_dst: entry.aux(),
                flags: data.flags(),
                running,
            });
            continue;
        }
        if running && entry.is_frame() {
            used = index;
            break;
        }
        if entry.is_frame() || entry.is_sink() {
            return Err(AsmError::BadIr("generator image entry is no value"));
        }
        if entry.is_norestore() {
            continue;
        }
        let (loc, mut ty) = location(ir, renames, snapno, entry.value())?;
        if entry.is_i32() {
            ty = BoxType::I32;
        }
        let record = out
            .last_mut()
            .ok_or(AsmError::BadIr("generator image entry before its marker"))?;
        record.slots.push(RestoreEntry {
            slot: entry.slot(),
            ty,
            loc,
        });
    }
    let resumes: Vec<u32> = out.iter().skip(1).map(|record| record.resume).collect();
    for (record, suspend) in out.iter_mut().zip(resumes.into_iter().chain([pc])) {
        record.suspend = suspend;
    }
    Ok((out, used))
}

/// The inlined frames a `CALLG` makes real before its step ([`Asm::step_frames`]).
#[derive(Default)]
pub struct StepFrames {
    /// Header words that are constants: `(slot, bits)`.
    pub words: Vec<(u32, u64)>,
    /// `CallerBase` words: the header slot and the caller's base slot.
    pub links: Vec<(u32, u32)>,
    /// The innermost frame's base slot.
    pub base_slot: u32,
    /// The address of word 0 of the innermost frame's code.
    pub code_addr: u64,
    /// The `frames` word of `exit::x2_jit_step_frames`: how many frames, which are `GEN`
    /// frames and whether one is a `CONT` frame.
    pub frames: u64,
    /// One past the frames' highest slot (what an exit raises the high-water mark to).
    pub top: u32,
}

struct ExitUse {
    kind: ExitKind,
    taken: bool,
}

struct ExitIndex {
    uses: Vec<ExitUse>,
    renames: Renames,
    /// Type-checked and parent-typed slot loads, in ref order. A `CALLG` can overwrite
    /// any frame slot, so a trace containing one cannot carry these types to its exits.
    loads: Vec<(IrRef, u32, IrType)>,
    /// Pre-indexed sunk stores grouped by allocation for `sunk_objects_indexed`.
    sunk: crate::ir::sunk::SunkIndex,
}

impl ExitIndex {
    fn new(ir: &IrBuf) -> Self {
        use crate::ir::ops::{SLOAD_I32, SLOAD_INTS, SLOAD_PARENT, SLOAD_TYPECHECK};

        let snaps = ir.snaps();
        let mut uses: Vec<_> = snaps
            .iter()
            .map(|snap| ExitUse {
                kind: if snap.is_sync() { ExitKind::Sync } else { ExitKind::Guard },
                taken: false,
            })
            .collect();
        let mut renames = Renames::default();
        let mut loads = Some(Vec::new());
        let mut sunk = crate::ir::sunk::SunkIndex::default();
        let mut looped = false;
        let mut next_snap = 0;
        for r in ir.inst_refs() {
            let ins = ir.ins(r);
            let op = ins.op();
            match op {
                IrOp::LOOP => looped = true,
                IrOp::RENAME => renames.sorted.push((ins.op1, ins.op2, ins.r(), ins.s())),
                IrOp::CALLG => loads = None,
                IrOp::SLOAD => {
                    let ty = ins.t.base();
                    if let Some(loads) = &mut loads
                        && ins.op2 & (SLOAD_TYPECHECK | SLOAD_PARENT) != 0
                        && ins.op2 & SLOAD_INTS == 0
                        && (matches!(ty, IrType::INT | IrType::FLT) || ty.is_heap())
                    {
                        let typed_ty = if ty == IrType::INT && ins.op2 & SLOAD_I32 != 0 {
                            IrType::I32
                        } else {
                            ty
                        };
                        loads.push((r, u32::from(ins.op1), typed_ty));
                    }
                }
                IrOp::FSTORE | IrOp::ISTORE | IrOp::ASTORE
                    if ir.sink_tags && ins.r() == RID_SINK =>
                {
                    if let Some((owner, target)) = crate::ir::sunk::store_target(ir, ins) {
                        sunk.push(
                            owner,
                            crate::ir::sunk::SunkStore {
                                store: r,
                                target,
                                value: ins.ref2(),
                            },
                        );
                    }
                }
                _ => {}
            }
            let guard =
                ins.t.is_guard() && !(ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK));
            if guard || op == IrOp::ERRCHK {
                // Both streams are in ref order. When snapshots share an instruction,
                // the last one covers its guard (as in `IrBuf::snapshot_at`).
                while snaps.get(next_snap).is_some_and(|snap| snap.ins <= r) {
                    next_snap += 1;
                }
                if next_snap != 0 {
                    let usage = &mut uses[next_snap - 1];
                    usage.taken |= guard;
                    if op == IrOp::ERRCHK && usage.kind == ExitKind::Guard {
                        usage.kind = ExitKind::Raise;
                    }
                }
            }
        }
        // The last snapshot of a trace without a loop is its tail exit or link.
        if !looped && let Some(last) = uses.last_mut() {
            last.taken = true;
        }
        renames.sorted.sort_by_key(|rename| (rename.0, rename.1));
        sunk.finish();
        Self {
            uses,
            renames,
            loads: loads.unwrap_or_default(),
            sunk,
        }
    }
}

/// The runtime snapshots of an assembled trace, by exit number (docs/contracts/jit-ir.md
/// §7.5): every value entry without `NORESTORE` with its location and boxing, every frame
/// marker as a [`FrameRecord`].
pub fn exit_snapshots(ir: &IrBuf) -> Result<Vec<ExitSnapshot>, AsmError> {
    let ExitIndex {
        uses,
        renames,
        loads,
        sunk,
    } = ExitIndex::new(ir);
    let renames = &renames;
    let mut out = Vec::with_capacity(ir.snaps().len());
    // Scratch buffers reused across exits: each exit's records are copied out at their exact
    // length (they live as long as the trace), so building them costs no growth or shrink.
    let mut restore: Vec<RestoreEntry> = Vec::new();
    let mut stores: Vec<StoreRecord> = Vec::new();
    let mut typed: Vec<(u32, IrType)> = Vec::new();
    // Consecutive exits often leave the same typed slots: they share one list.
    let none: Arc<[(u32, IrType)]> = Arc::from([]);
    let mut shared = Arc::clone(&none);
    let loop_at = Some(ir.chain(IrOp::LOOP)).filter(|at| at.0 != 0);
    for (n, (snap, ExitUse { kind, taken })) in ir.snaps().iter().zip(uses).enumerate() {
        let snapno = n as u32;
        // A snapshot no exit leaves through has no locations (nothing allocated it).
        let mut exit = ExitSnapshot {
            pc: snap.pc,
            kind,
            dict_get_miss: snap.flags & crate::ir::snap::SNAP_DICT_GET_MISS != 0,
            speculated: snap.flags & crate::ir::snap::SNAP_SPECULATED != 0,
            declined: snap.flags & crate::ir::snap::SNAP_DECLINED != 0,
            branch: snap.flags & crate::ir::snap::SNAP_BRANCH != 0,
            preroll: loop_at.is_some_and(|at| snap.ins < at),
            top: u32::from(snap.topslot),
            frames: Vec::new(),
            entries: Vec::new(),
            sunk: Vec::new(),
            generators: Vec::new(),
            stores: Vec::new(),
            spill_top: 0,
            typed: Arc::clone(&none),
        };
        // Every object the exit materialises (its SINK entries' and the sunk objects they
        // refer to), in record order.
        let objects = if taken && ir.sink_tags {
            crate::ir::sunk::sunk_objects_indexed(ir, snapno, &sunk)
        } else {
            Vec::new()
        };
        let sunk_refs: Vec<IrRef> = objects.iter().map(|object| object.alloc).collect();
        for object in &objects {
            exit.sunk
                .push(sunk_record(ir, renames, snapno, object, &sunk_refs)?);
        }
        let mut entries = ir.snap_entries(snapno);
        let mut cursor = crate::ir::snap::Cursor::default();
        while let Some((index, entry)) = cursor.next(entries) {
            if entry.is_gen() && !taken {
                break;
            }
            if entry.is_gen() {
                // Generator markers come last, outermost first; the value entries after each
                // are its image slots, up to the next marker. A running snapshot's function
                // frames above them follow (ADR 0117).
                let running = snap.flags & crate::ir::snap::SNAP_GEN_RUNNING != 0;
                let (records, used) =
                    generator_records(ir, renames, snapno, &entries[index..], snap.pc, running)?;
                exit.generators = records;
                if !running {
                    break;
                }
                entries = &entries[index + used..];
                cursor = crate::ir::snap::Cursor::default();
                continue;
            }
            if entry.is_frame() {
                exit.frames
                    .push(frame_record(ir, *entry, entries.get(index + 1).copied())?);
                continue;
            }
            if entry.is_norestore() || snap.is_sync() || !taken {
                continue;
            }
            if entry.is_store() {
                stores.push(store_record(ir, renames, snapno, *entry, &sunk_refs)?);
                continue;
            }
            if entry.is_sink() {
                let alloc = entry.value();
                let object = sunk_refs
                    .iter()
                    .position(|r| *r == alloc)
                    .ok_or(AsmError::BadIr("SINK entry without a sunk allocation"))?;
                let object =
                    u16::try_from(object).map_err(|_| AsmError::BadIr("too many sunk objects"))?;
                restore.push(RestoreEntry {
                    slot: entry.slot(),
                    ty: BoxType::Value,
                    loc: Loc::Sunk(object),
                });
                continue;
            }
            let (loc, mut ty) = location(ir, renames, snapno, entry.value())?;
            if entry.is_i32() {
                ty = BoxType::I32;
            }
            restore.push(RestoreEntry {
                slot: entry.slot(),
                ty,
                loc,
            });
        }
        exit.entries = restore.as_slice().to_vec();
        restore.clear();
        if !stores.is_empty() {
            exit.stores = stores.as_slice().to_vec();
            stores.clear();
        }
        // The exit writes the inlined frames as real frames: the high-water mark it raises
        // covers each one's whole frame, as a frame push does, not only the live slots at the
        // exit pc (the interpreter then writes any of the innermost frame's registers).
        exit.top = exit.top.max(crate::trace::frames_top(&exit.frames));
        if exit.running()
            && let (Some(innermost), Some(callee)) =
                (exit.generators.last_mut(), exit.frames.first())
        {
            // A running exit's innermost generator runs its call: it resumes after it.
            innermost.suspend = callee.ret_pc;
        }
        if taken && exit.kind == ExitKind::Guard && exit.generators.is_empty() {
            typed_slots(snap.ins, &exit, &loads, &mut typed);
            if shared[..] != typed[..] {
                shared = Arc::from(typed.as_slice());
            }
            exit.typed = Arc::clone(&shared);
        }
        // The records live as long as the trace: they keep no growth slack.
        exit.frames.shrink_to_fit();
        exit.sunk.shrink_to_fit();
        out.push(exit);
    }
    Ok(out)
}

/// [`ExitSnapshot::typed`] of the exit `exit` whose snapshot covers refs from `ins`: its
/// loop-frame entries of an int, float or heap type, and the `loads` before it of slots it
/// does not restore (the frame still holds what was loaded), written to `out`.
fn typed_slots(
    ins: IrRef,
    exit: &ExitSnapshot,
    loads: &[(IrRef, u32, IrType)],
    out: &mut Vec<(u32, IrType)>,
) {
    let floor = exit.frames.first().map_or(u32::MAX, |frame| frame.base_slot);
    out.clear();
    out.extend(
        exit.entries
            .iter()
            .filter(|entry| entry.slot < floor && !matches!(entry.loc, Loc::Sunk(_) | Loc::Const(_)))
            .filter_map(|entry| {
                let t = match entry.ty {
                    BoxType::Int => IrType::INT,
                    BoxType::I32 => IrType::I32,
                    BoxType::Float => IrType::FLT,
                    BoxType::Ptr(kind) => IrType::of_heap_kind(kind)?,
                    _ => return None,
                };
                Some((entry.slot, t))
            }),
    );
    // The loads are in ref order. A slot an entry restores is skipped, so only the loads
    // taken so far can repeat one.
    let restored = out.len();
    for &(_, slot, t) in loads.iter().take_while(|&&(r, _, _)| r < ins) {
        if slot < floor
            && !exit.entries.iter().any(|entry| entry.slot == slot)
            && !out[restored..].iter().any(|&(s, _)| s == slot)
        {
            out.push((slot, t));
        }
    }
}

/// The [`StoreRecord`] of the deferred-store entry `entry` of exit `snapno` (jit-ir.md §5.10):
/// a `Value` field or an inline value is boxed by the value's IR type, a raw field takes the
/// raw word. The object is never a sunk allocation; the value of a generator image store
/// (jit-ir.md §11.4, target [`SunkTarget::Item`] `k`: image slot `k`) is one of the exit's
/// objects `sunk_refs` ([`Loc::Sunk`]), any other value is not (verifier).
fn store_record(
    ir: &IrBuf,
    renames: &Renames,
    snapno: u32,
    entry: SnapEntry,
    sunk_refs: &[IrRef],
) -> Result<StoreRecord, AsmError> {
    let (object, value) = (entry.store_object(), entry.value());
    let target = match entry.store_target() {
        crate::ir::StoreTarget::Field(id) => SunkTarget::Field(
            crate::ir::Field::from_u16(id).ok_or(AsmError::BadIr("unknown deferred field"))?,
        ),
        crate::ir::StoreTarget::Inline(index) => SunkTarget::Inline(index),
        crate::ir::StoreTarget::Image(slot) => SunkTarget::Item(i64::from(slot)),
        crate::ir::StoreTarget::DictWord(word) => SunkTarget::DictWord(word),
        crate::ir::StoreTarget::DictInline(slot) => SunkTarget::DictInline(slot),
    };
    if entry.is_sink() {
        let index = sunk_refs
            .iter()
            .position(|r| *r == value)
            .ok_or(AsmError::BadIr(
                "deferred store of an unmaterialised object",
            ))?;
        let index = u16::try_from(index).map_err(|_| AsmError::BadIr("too many sunk objects"))?;
        return Ok(StoreRecord {
            object: place(ir, renames, snapno, object)?,
            target,
            value: Loc::Sunk(index),
            ty: Some(BoxType::Value),
        });
    }
    let boxed = match target {
        SunkTarget::Field(field) => field.kind() == crate::ir::FieldKind::Val,
        _ => true,
    };
    let (value, ty) = if boxed {
        let (loc, ty) = location(ir, renames, snapno, value)?;
        (loc, Some(ty))
    } else {
        (place(ir, renames, snapno, value)?, None)
    };
    Ok(StoreRecord {
        object: place(ir, renames, snapno, object)?,
        target,
        value,
        ty,
    })
}

/// The [`FrameRecord`] of the frame marker `entry` and its `FrameData` word `data`.
fn frame_record(
    ir: &IrBuf,
    entry: SnapEntry,
    data: Option<SnapEntry>,
) -> Result<FrameRecord, AsmError> {
    let data = FrameData(data.map_or(0, |word| word.0));
    let function = ir
        .const_bits(entry.value())
        .map(Value::from_bits)
        .ok_or(AsmError::BadIr("frame marker without a constant"))?;
    let function = if ir.ty(entry.value()).base() == IrType::FUNC {
        crate::trace::FrameCallee::Constant(function)
    } else {
        crate::trace::FrameCallee::Fresh(objects::Gc::<vm::code::Code>::downcast(function)
            .ok_or(AsmError::BadIr("fresh frame without code"))?)
    };
    Ok(FrameRecord {
        base_slot: entry.slot(),
        function,
        ret_pc: data.resume(),
        ret_dst: entry.aux(),
        flags: data.flags(),
        nargs: data.nargs(),
    })
}

/// Every heap object a constant of `ir` holds: `KOBJ` objects and heap `KVAL`s.
pub fn roots(ir: &IrBuf) -> Vec<Value> {
    let mut out = Vec::new();
    for k in ir.const_refs() {
        let ins = ir.ins(k);
        let bits = match ins.op() {
            IrOp::KOBJ => box_bits(ins.t, ir.payload(k)),
            IrOp::KVAL => Some(ir.payload(k)),
            _ => None,
        };
        if let Some(bits) = bits {
            let value = Value::from_bits(bits);
            if value.is_heap() {
                out.push(value);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exits_use_the_last_snapshot_at_a_guard_and_keep_the_tail() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let entries = [SnapEntry::new(0, IrRef::NONE, 0)];
        let shadowed = buf.snapshot(4, 1, 0, 0, &entries).expect("room");
        buf.duplicate_snapshot(shadowed).expect("room");
        buf.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0).expect("room");
        buf.snapshot(6, 1, 0, 0, &entries).expect("room");
        buf.assembled = true;

        let exits = exit_snapshots(&buf).expect("valid snapshots");
        assert!(exits[0].entries.is_empty());
        assert_eq!(exits[1].entries[0].slot, 0);
        assert_eq!(exits[2].entries[0].slot, 0);
    }

    #[test]
    fn an_interpreter_step_invalidates_parent_types_even_for_earlier_exits() {
        use crate::ir::ops::SLOAD_PARENT;

        let mut buf = IrBuf::new(2, 0, 1, 0);
        buf.emit(IrOp::SLOAD, IrType::INT, 0, SLOAD_PARENT).expect("room");
        buf.snapshot(4, 1, 0, 0, &[]).expect("room");
        buf.emit(IrOp::POLL, IrType::NIL.guarded(), 0, 0).expect("room");
        buf.snapshot(6, 1, 0, 0, &[]).expect("room");
        buf.assembled = true;

        let exits = exit_snapshots(&buf).expect("valid snapshots");
        assert_eq!(&*exits[0].typed, &[(0, IrType::INT)]);

        let pc = buf.ki64(6).expect("room");
        buf.emit(IrOp::CALLG, IrType::NIL, pc.0, 0).expect("room");
        let exits = exit_snapshots(&buf).expect("valid snapshots");
        assert!(exits[0].typed.is_empty());
    }

    #[test]
    fn the_rename_index_agrees_with_the_scan() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        let values: Vec<IrRef> = (0..6)
            .map(|slot| buf.emit(IrOp::SLOAD, IrType::VAL, slot, 0).expect("room"))
            .collect();
        for (index, value) in values.iter().enumerate() {
            buf.ins_mut(*value).expect("ins").set_regsp(
                index as u8 + 1,
                if index % 2 == 0 { 0 } else { 40 + index as u16 },
            );
        }
        // Renames out of snapshot order, one value renamed twice at the same snapshot (the
        // first in instruction order wins), one never renamed.
        let renames = [
            (0, 5, 9),
            (0, 3, 11),
            (2, 4, 13),
            (1, 0, 14),
            (0, 3, 15),
            (4, 7, 16),
            (2, 2, 17),
            (4, 1, 18),
        ];
        for (value, snap, reg) in renames {
            let rename = buf
                .emit(IrOp::RENAME, IrType::NIL, values[value].0, snap)
                .expect("room");
            buf.ins_mut(rename).expect("ins").set_regsp(reg, 0);
        }
        buf.assembled = true;
        let index = ExitIndex::new(&buf).renames;
        for value in &values {
            for snapno in 0..10 {
                assert_eq!(
                    index.regsp(&buf, snapno, *value),
                    buf.regsp(snapno, *value),
                    "{value:?} at exit {snapno}"
                );
            }
        }
        assert_eq!(index.regsp(&buf, 3, values[0]), (11, 0));
        assert_eq!(index.regsp(&buf, 9, values[0]), (9, 0));
        assert_eq!(index.regsp(&buf, 2, values[0]), (1, 0));
        assert_eq!(index.regsp(&buf, 9, values[5]), (6, 45));
    }
}
