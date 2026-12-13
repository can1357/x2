//! Structural checks of a trace's IR: SSA order, operand modes, type rules, guards covered by
//! snapshots, well-formed constants and snapshots (jit-ir.md §1–§6).

use core::fmt;
use core::hint::cold_path;

use crate::ir::field::FieldKind;
use crate::ir::ops::{
    SLOAD_INHERIT, SLOAD_INTS, SLOAD_MASK, SLOAD_PARENT, SLOAD_TYPECHECK, UNBOX_INTS,
    XLOAD_ATOMIC, XLOAD_MASK, XLOAD_VALUE, XLOAD_VOLATILE, XLOAD_WIDTH,
    conv_dst, conv_guard, conv_src,
};
use crate::ir::{
    ArgKind, CallInfo, Effects, Field, IrBuf, IrIns, IrOp, IrRef, IrType, OpClass, Operand,
    REF_BIAS, SnapEntry,
};

/// Where a verification failure is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Location {
    /// The trace as a whole.
    Trace,
    /// A constant slot.
    Const(IrRef),
    /// An instruction.
    Ins(IrRef),
    /// A snapshot.
    Snap(u32),
}

/// A verification failure.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VerifyError {
    /// Where.
    pub location: Location,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.location {
            Location::Trace => write!(f, "trace: {}", self.message),
            Location::Const(r) => write!(f, "K{:03}: {}", r.const_number(), self.message),
            Location::Ins(r) => write!(f, "{:04}: {}", r.ins_number(), self.message),
            Location::Snap(n) => write!(f, "snap {n}: {}", self.message),
        }
    }
}

/// Shorthand for a failure message.
type Res = Result<(), String>;

/// Fails with `message` unless `ok`.
fn ensure(ok: bool, message: impl FnOnce() -> String) -> Res {
    if ok {
        Ok(())
    } else {
        cold_path();
        Err(message())
    }
}

/// Checks `buf`; with `calls`, call ids, argument counts, effects and result types are checked
/// against the call table too.
pub fn verify(buf: &IrBuf, calls: Option<&[CallInfo]>) -> Result<(), VerifyError> {
    // Only the first slot of a two-slot constant may be referenced. Build that index while
    // checking the constants; both operands and snapshot entries query it throughout the trace.
    let words = usize::from(REF_BIAS - buf.nk().0).div_ceil(64);
    let mut inline = [0_u64; 4];
    let mut large;
    let consts = if words <= inline.len() {
        &mut inline[..words]
    } else {
        large = vec![0_u64; words];
        large.as_mut_slice()
    };
    let fail = |location| move |message| VerifyError { location, message };
    for r in buf.iter_consts() {
        check_const(buf, r).map_err(fail(Location::Const(r)))?;
        let slot = constant_index(r);
        consts[slot / 64] |= 1_u64 << (slot % 64);
    }
    let checker = Checker { buf, consts, calls };
    let loop_ref = checker.find_loop().map_err(fail(Location::Trace))?;
    for r in buf.inst_refs() {
        checker
            .check_ins(r, loop_ref)
            .map_err(fail(Location::Ins(r)))?;
    }
    let mut deferred = false;
    for n in 0..buf.snaps().len() as u32 {
        deferred |= checker.check_snap(n).map_err(fail(Location::Snap(n)))?;
    }
    if deferred {
        checker.check_deferred_stores().map_err(fail(Location::Trace))?;
    }
    if cfg!(debug_assertions) {
        checker.check_frame_slots().map_err(fail(Location::Trace))?;
        checker
            .check_buffer_pointers()
            .map_err(fail(Location::Trace))?;
    }
    Ok(())
}

/// Checks that no `SLOAD` of an inherit slot follows a call or allocation.
///
/// Inherit slots are those at or above `inherit_top` (the parent exit's top, where an
/// inheriting side trace's head writes them, jit-ir.md §5.11): the head leaves them above the
/// high-water mark, and a collection clears them (gc.md "G1 and the high-water mark"). Debug
/// builds check every inheriting side trace before it is assembled.
///
/// # Errors
/// The first such `SLOAD`.
pub fn verify_inherit_loads(buf: &IrBuf, inherit_top: u32) -> Result<(), VerifyError> {
    let Some(first_gc) = buf.inst_refs().find(|r| buf.op(*r).is_call_point()) else {
        return Ok(());
    };
    let late = buf.inst_refs().find(|&r| {
        r > first_gc && buf.op(r) == IrOp::SLOAD && u32::from(buf.ins(r).op1) >= inherit_top
    });
    match late {
        None => Ok(()),
        Some(r) => Err(VerifyError {
            location: Location::Ins(r),
            message: format!(
                "SLOAD of inherit slot {} after the GC point {:04}",
                buf.ins(r).op1,
                first_gc.ins_number()
            ),
        }),
    }
}

/// Checks that every use of a `flt` has a NaN payload rule (jit-ir.md §2, "flt and NaN
/// payloads"; debug builds check every trace before it is assembled): numeric, canonical (the
/// backend canonicalizes a NaN that may carry a payload, which the assembler checks per
/// instruction in debug builds) or raw by contract ([`crate::ir::nan::uses`]), and that every
/// `CARG` cell holding a `flt` belongs to a chain such a use reads.
///
/// # Errors
/// The first use without a rule.
pub fn verify_flt_uses(buf: &IrBuf, calls: Option<&[CallInfo]>) -> Result<(), VerifyError> {
    let mut cells = Vec::new();
    for r in buf.inst_refs() {
        crate::ir::nan::uses(buf, r, calls, &mut |_, _| {}, &mut |cell| cells.push(cell))
            .map_err(|message| VerifyError { location: Location::Ins(r), message })?;
    }
    cells.sort_unstable();
    let flt = |v: IrRef| v.0 != 0 && buf.ty(v).base() == IrType::FLT;
    let stray = buf.inst_refs().find(|&r| {
        let ins = buf.ins(r);
        ins.op() == IrOp::CARG
            && (flt(ins.ref1()) || flt(ins.ref2()))
            && cells.binary_search(&r).is_err()
    });
    match stray {
        None => Ok(()),
        Some(r) => Err(VerifyError {
            location: Location::Ins(r),
            message: "CARG of a flt that no use with a NaN payload rule reads".to_owned(),
        }),
    }
}

/// Checks that no loop-frame `SLOAD` reads a slot the collector may have cleared (opt-in
/// debug check, `X2_JIT_VERIFY_SLOTS=1`; jit-ir.md §6.2).
///
/// A helper call or allocation that may collect publishes a pc
/// ([`crate::ir::snap::published_pc`]); the collector then clears the loop frame's slots not
/// kept there (at or above the code's live top, dead temporaries below it); `kept(pc, slot)`
/// answers for the loop frame's code. An `SLOAD` of slot `s` is a hazard when such a point
/// that does not keep `s` can run before it (earlier in the trace, or later in the loop body
/// for an `SLOAD` in the body, through the back edge) and no `CALLG` runs in between: a
/// `CALLG` (re)defines slots in memory, by writing back its snapshot and by the instruction it
/// steps, which may write any slot after the step's own collection. `CALLG` itself is
/// therefore no collection point here: the interpreter step keeps what it reads, and what it
/// writes is fresh.
pub fn verify_gc_slots(buf: &IrBuf, kept: &dyn Fn(u32, u32) -> bool) -> Result<(), VerifyError> {
    if !cfg!(debug_assertions) {
        return Ok(());
    }
    let mut slots: Vec<(u16, Option<(IrRef, u32)>)> = buf.inst_refs()
        .filter(|&r| buf.op(r) == IrOp::SLOAD)
        .map(|r| (buf.ins(r).op1, None))
        .collect();
    if slots.is_empty() {
        return Ok(());
    }
    slots.sort_unstable_by_key(|&(slot, _)| slot);
    slots.dedup_by_key(|slot| slot.0);
    walk_gc_paths(buf, |r| {
        let ins = buf.ins(r);
        if ins.op() == IrOp::SLOAD {
            let index = slots.partition_point(|&(slot, _)| slot < ins.op1);
            if let Some((at, pc)) = slots[index].1 {
                return Err(VerifyError {
                    location: Location::Ins(r),
                    message: format!(
                        "SLOAD of slot {}, which the collection point {:04} (pc {pc}) does not keep",
                        ins.op1, at.ins_number()
                    ),
                });
            }
        } else if ins.op() == IrOp::CALLG {
            for (_, hazard) in &mut slots { *hazard = None; }
        } else if ins.op().may_collect() {
            let pc = crate::ir::snap::published_pc(buf, r);
            for (slot, hazard) in &mut slots {
                if hazard.is_none() && !kept(pc, u32::from(*slot)) {
                    *hazard = Some((r, pc));
                }
            }
        }
        Ok(())
    }).map(|_| ())
}

/// Visit every native path on which a load can observe a frame word cleared by GC:
/// pre-roll -> body, then body -> body. After the next synchronizing CALLG the first
/// pass already checked the rest of the iteration. Returns whether the trace loops.
pub(crate) fn walk_gc_paths<E>(
    buf: &IrBuf,
    mut visit: impl FnMut(IrRef) -> Result<(), E>,
) -> Result<bool, E> {
    let mut body = None;
    for r in buf.inst_refs() {
        visit(r)?;
        if buf.op(r) == IrOp::LOOP { body = Some(r); }
    }
    if let Some(body) = body {
        for r in (body.0..buf.nins().0).map(IrRef) {
            visit(r)?;
            if buf.op(r) == IrOp::CALLG { break; }
        }
    }
    Ok(body.is_some())
}



/// The lowest base slot of a function frame marker of snapshot `entries`, and its value entries
/// that restore slots (not a generator marker's image entries; a running snapshot's function
/// frames after its generator markers restore slots again, ADR 0117).
fn frame_slots(entries: &[SnapEntry]) -> (Option<u32>, Vec<SnapEntry>) {
    let mut base: Option<u32> = None;
    let mut values = Vec::new();
    let mut image = false;
    for (_, entry) in crate::ir::snap::records(entries) {
        if entry.is_gen() {
            image = true;
        } else if entry.is_frame() {
            image = false;
            base = Some(base.map_or_else(|| entry.slot(), |b| b.min(entry.slot())));
        } else if !entry.is_store() && !image {
            values.push(*entry);
        }
    }
    (base, values)
}

/// One constant slot.
fn check_const(buf: &IrBuf, r: IrRef) -> Res {
    let ins = buf.ins(r);
    let op = ins.op();
    let t = ins.t;
    ensure(IrOp::from_u8(ins.o) == Some(op), || {
        "bad opcode byte".to_owned()
    })?;
    ensure(op.info().class == OpClass::Const, || {
        format!("{} in the constant area", op.name())
    })?;
    ensure(t.base() == t, || "flags on a constant".to_owned())?;
    let fixed = [
        (IrRef::NONE, IrType::NONE),
        (IrRef::FALSE, IrType::FALSE),
        (IrRef::TRUE, IrType::TRUE),
    ];
    let fixed_type = fixed.iter().find(|(at, _)| *at == r).map(|(_, t)| *t);
    match fixed_type {
        Some(expected) => {
            return ensure(op == IrOp::KPRI && t == expected, || {
                "fixed constant slot holds the wrong constant".to_owned()
            });
        }
        None => ensure(op != IrOp::KPRI, || {
            "KPRI outside the fixed slots".to_owned()
        })?,
    }
    let payload = buf.payload(r);
    match op {
        IrOp::K32 => {
            let bits = ins.op1 as u32 | ((ins.op2 as u32) << 16);
            let fits = match t {
                IrType::I32 | IrType::U32 => true,
                IrType::U16 => bits <= 0xffff,
                IrType::U8 => bits <= 0xff,
                _ => false,
            };
            ensure(fits, || format!("K32 of type {} holds {bits}", t.name()))
        }
        IrOp::KINT => ensure(
            t == IrType::INT && crate::ir::types::int_raw(payload as i64).is_some(),
            || "KINT out of the immediate range or mistyped".to_owned(),
        ),
        IrOp::KFLT => ensure(
            t == IrType::FLT && crate::ir::types::canonical_f64(payload) == payload,
            || "KFLT not canonical or mistyped".to_owned(),
        ),
        IrOp::KOBJ => ensure(
            t.is_heap() && payload != 0 && payload <= abi::Value::PAYLOAD_MASK,
            || "KOBJ with a bad address or type".to_owned(),
        ),
        IrOp::KPTR => ensure(t == IrType::PTR, || "KPTR must be ptr".to_owned()),
        IrOp::KVAL => ensure(t == IrType::VAL, || "KVAL must be val".to_owned()),
        IrOp::KI64 => ensure(t == IrType::I64, || "KI64 must be i64".to_owned()),
        _ => ensure(ins.op1 == 0 && ins.op2 == 0, || {
            "operands on a constant".to_owned()
        }),
    }
}

/// Raw integer types and ints, the operands of bit operations.
const fn is_bitwise(t: IrType) -> bool {
    t.base().0 == IrType::INT.0 || t.is_raw_int()
}

/// Types the ordering compares accept.
const fn is_ordered(t: IrType) -> bool {
    matches!(t.base().0, 5 | 6 | 15..=20)
}

/// The shared state of one verification.
struct Checker<'a> {
    /// The trace.
    buf: &'a IrBuf,
    /// One bit per valid constant instruction start, indexed downwards from the bias.
    consts: &'a [u64],
    /// The call table, when given.
    calls: Option<&'a [CallInfo]>,
}

/// Zero-based slot in the constant area. Called only for refs below the bias.
fn constant_index(r: IrRef) -> usize {
    usize::from(r.const_number() - 1)
}

impl Checker<'_> {
    /// Deferred stores (jit-ir.md §5.10) are pending in memory from their store on. After the
    /// earliest field or inline store nothing may read memory or collect
    /// (`CALLL`/`CALLA`/`CALLS`/`CALLG`, an allocation), since a collection would trace the
    /// object's stale fields (a list's `len`), and an exit carrying one allocates nothing (no
    /// `SINK` entry, no `i64` entry, no store of a sunk value). A generator image store
    /// (§11.4) and an inline value only stored floats may stay pending across collections
    /// (the slot keeps a valid older value), but no call may follow the earliest one (a
    /// helper or the interpreter could read the memory).
    fn check_deferred_stores(&self) -> Res {
        let buf = self.buf;
        // The sunk stores by location, indexed once: the earliest, and whether an inline value
        // is only stored floats.
        let mut locations: std::collections::HashMap<(IrRef, crate::ir::StoreTarget), (IrRef, bool)> =
            std::collections::HashMap::new();
        if buf.sink_tags {
            for r in buf.inst_refs() {
                let Some(key) = self.sunk_store(r) else {
                    continue;
                };
                let float = matches!(key.1, crate::ir::StoreTarget::Inline(_))
                    && buf.ty(buf.ins(r).ref2()).base() == IrType::FLT;
                locations
                    .entry(key)
                    .and_modify(|(_, floats)| *floats &= float)
                    .or_insert((r, float));
            }
        }
        let (mut earliest, mut earliest_image): (Option<IrRef>, Option<IrRef>) = (None, None);
        // Whether some deferred store writes a set's field (a set reader would see it).
        let mut set_field = false;
        for (n, snap) in buf.snaps().iter().enumerate() {
            let entries = buf.snap_entries(n as u32);
            let mut needs_no_alloc = false;
            for entry in crate::ir::snap::values(entries) {
                if !entry.is_store() {
                    continue;
                }
                let target = entry.store_target();
                if !set_field
                    && let crate::ir::StoreTarget::Field(id) = target
                    && Field::from_u16(id).is_some_and(|f| f.name().starts_with("set."))
                {
                    set_field = true;
                }
                let loc = locations.get(&(entry.store_object(), target)).copied();
                let is_image = matches!(target, crate::ir::StoreTarget::Image(_))
                    || (buf.ty(entry.value()).base() == IrType::FLT
                        && loc.is_some_and(|(_, floats)| floats));
                if !is_image {
                    needs_no_alloc = true;
                }
                if loc.is_none() && self.image_made_later(*entry, snap.ins) {
                    // Pending only until that store (an inheriting side trace's snapshot 0).
                    continue;
                }
                let store = loc.map_or(snap.ins, |(earliest, _)| earliest);
                let first = if is_image {
                    &mut earliest_image
                } else {
                    &mut earliest
                };
                *first = Some(first.map_or(store, |e| e.min(store)));
            }
            if needs_no_alloc {
                ensure(!crate::ir::sunk::exit_allocates(buf, entries), || {
                    format!("snap {n}: deferred stores with an exit that allocates")
                })?;
            }
        }
        // A helper reading only set and immutable memory sees no pending store but a set's.
        let set_reader = |r: IrRef| {
            buf.op(r) == IrOp::CALLL
                && !set_field
                && self
                    .calls
                    .and_then(|calls| calls.get(usize::from(buf.ins(r).op2)))
                    .is_some_and(|info| info.effects.reads_only_sets())
        };
        let after = |from: Option<IrRef>, allocations: bool| {
            let from = from?;
            buf.inst_refs().filter(|r| *r > from).find_map(|r| {
                let op = buf.op(r);
                let blocks = (allocations && op.is_sinkable())
                    || (matches!(op, IrOp::CALLL | IrOp::CALLA | IrOp::CALLS | IrOp::CALLG)
                        && !set_reader(r));
                blocks.then_some((r, from))
            })
        };
        match after(earliest, true).or_else(|| after(earliest_image, false)) {
            Some((r, from)) => Err(format!(
                "{:04} may collect or read memory while a store from {:04} is deferred",
                r.ins_number(),
                from.ins_number()
            )),
            None => Ok(()),
        }
    }

    /// Whether the generator image store that deferred-store `entry` of a snapshot covering
    /// instructions from `ins` stands for is made for real after `ins`, with no call before
    /// it (jit-ir.md §5.11): from there on memory holds what the entry would write.
    fn image_made_later(&self, entry: SnapEntry, ins: IrRef) -> bool {
        let buf = self.buf;
        let crate::ir::StoreTarget::Image(slot) = entry.store_target() else {
            return false;
        };
        for r in buf.inst_refs().filter(|r| *r >= ins) {
            let store = buf.ins(r);
            if matches!(
                store.op(),
                IrOp::CALLL | IrOp::CALLA | IrOp::CALLS | IrOp::CALLG
            ) {
                return false;
            }
            let real = !buf.sink_tags || store.r() != crate::ir::RID_SINK;
            let target = crate::ir::sunk::image_slot(buf, store);
            if real && target == Some((entry.store_object(), slot)) {
                return true;
            }
        }
        false
    }

    /// The location the sunk store (`RID_SINK`) at `r` writes, as a deferred-store entry names
    /// it; `None` for anything else.
    fn sunk_store(&self, r: IrRef) -> Option<(IrRef, crate::ir::StoreTarget)> {
        let buf = self.buf;
        let ins = buf.ins(r);
        if !buf.sink_tags || ins.r() != crate::ir::RID_SINK {
            return None;
        }
        let address = buf.ins(ins.ref1());
        match (ins.op(), address.op()) {
            (IrOp::FSTORE, IrOp::FREF) => {
                Some((address.ref1(), crate::ir::StoreTarget::Field(address.op2)))
            }
            (IrOp::ISTORE, IrOp::IREF) => {
                Some((address.ref1(), crate::ir::StoreTarget::Inline(address.op2)))
            }
            (IrOp::ASTORE, _) => crate::ir::sunk::image_slot(buf, ins)
                .map(|(object, slot)| (object, crate::ir::StoreTarget::Image(slot)))
                .or_else(|| crate::ir::sunk::dict_store(buf, ins)),
            _ => None,
        }
    }

    /// Debug check of pointers into a container's buffer (`FLOAD list.items`, `dict.entries`,
    /// `dict.indices` and `AREF`/`ADD` addresses derived from them): no use after a `CALLS` or
    /// `CALLG` that may resize that container kind and comes between it and its definition (or,
    /// for a use in the loop body of an unrenewed definition before `LOOP`, anywhere in the
    /// body), since such a call may grow and move the buffer (`list_append`, `list_extend`,
    /// `dict_set`, …). A pre-roll buffer pointer renewed at the back edge by a `PHI` is valid in
    /// the body until the first call that may resize it (the `PHI` arm checks both operands up
    /// to `LOOP` and the back edge). `opt::mem` kills those loads at resizing calls; this checks
    /// the recorder and the loop optimiser never reuse one.
    fn check_buffer_pointers(&self) -> Res {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum BufferKind {
            List,
            Dict,
        }
        const CONFINED: u16 = Effects::STORE_DICT.0
            | Effects::STORE_LIST.0
            | Effects::STORE_ITER.0
            | Effects::STORE_TABLE.0
            | Effects::STORE_BUFFER.0;
        let buf = self.buf;
        let refs: Vec<IrRef> = buf.inst_refs().collect();
        let loop_ref = refs.iter().copied().find(|r| buf.op(*r) == IrOp::LOOP);
        let resizes: Vec<(IrRef, bool, bool)> = refs
            .iter()
            .copied()
            .filter_map(|r| {
                let ins = buf.ins(r);
                match ins.op() {
                    IrOp::CALLG => Some((r, true, true)),
                    IrOp::CALLS => {
                        let Some(info) = self.calls.and_then(|c| c.get(usize::from(ins.op2)))
                        else {
                            return Some((r, true, true));
                        };
                        let e = info.effects;
                        if e.contains(Effects::PYTHON) {
                            return Some((r, true, true));
                        }
                        if !e.contains(Effects::STORE) {
                            return None;
                        }
                        if e.0 & CONFINED == 0 {
                            return Some((r, true, true));
                        }
                        let list = e.contains(Effects::STORE_LIST);
                        let dict = e.contains(Effects::STORE_DICT);
                        (list || dict).then_some((r, list, dict))
                    }
                    _ => None,
                }
            })
            .collect();
        let mut derived: Vec<Option<BufferKind>> = vec![None; refs.len()];
        let kind_of = |derived: &[Option<BufferKind>], r: IrRef| -> Option<BufferKind> {
            (!r.is_const() && r.0 >= REF_BIAS)
                .then(|| derived.get((r.0 - REF_BIAS) as usize).copied().flatten())
                .flatten()
        };
        for (i, &r) in refs.iter().enumerate() {
            let ins = buf.ins(r);
            derived[i] = match ins.op() {
                IrOp::FLOAD => match Field::from_u16(ins.op2) {
                    Some(Field::ListItems) => Some(BufferKind::List),
                    Some(Field::DictEntries | Field::DictIndices | Field::DictTable) => {
                        Some(BufferKind::Dict)
                    }
                    _ => None,
                },
                IrOp::AREF | IrOp::ADD if ins.t.base() == IrType::PTR => {
                    kind_of(&derived, ins.ref1())
                }
                _ => None,
            };
        }
        let resizes_kind = |(_, list, dict): &(IrRef, bool, bool), kind: BufferKind| match kind {
            BufferKind::List => *list,
            BufferKind::Dict => *dict,
        };
        let between = |from: IrRef, to: IrRef, kind: BufferKind| {
            resizes
                .iter()
                .any(|entry| entry.0 > from && entry.0 < to && resizes_kind(entry, kind))
        };
        let phi_renewed = |d: IrRef, l: IrRef, kind: BufferKind| {
            let mut found = false;
            for &r in &refs {
                let p = buf.ins(r);
                if p.op() == IrOp::PHI && p.ref1() == d {
                    found = true;
                    if p.ref2() <= l || kind_of(&derived, p.ref2()) != Some(kind) {
                        return false;
                    }
                }
            }
            found
        };
        for &u in &refs {
            let ins = buf.ins(u);
            let info = ins.op().info();
            for (mode, operand) in [(info.op1, ins.op1), (info.op2, ins.op2)] {
                let d = IrRef(operand);
                let Some(kind) = (mode == Operand::Ref)
                    .then(|| kind_of(&derived, d))
                    .flatten()
                else {
                    continue;
                };
                // A PHI's operands are used at the back edge, i.e. at the next iteration's start.
                let stale = match (ins.op(), loop_ref) {
                    (IrOp::PHI, Some(l)) => between(d, if d < l { l } else { buf.nins() }, kind),
                    (_, Some(l)) if d < l && u > l => {
                        if phi_renewed(d, l, kind) {
                            between(d, u, kind)
                        } else {
                            between(d, l, kind)
                                || resizes
                                    .iter()
                                    .any(|entry| entry.0 > l && resizes_kind(entry, kind))
                        }
                    }
                    _ => between(d, u, kind),
                };
                ensure(!stale, || {
                    format!(
                        "{:04}: buffer pointer {:04} used after a call that may resize its owner",
                        u.ins_number(),
                        d.ins_number()
                    )
                })?;
            }
        }
        Ok(())
    }

    /// Debug check of virtual frames' slots against collections (jit-ir.md §5.7): slots at or
    /// above the lowest frame marker's base live above the loop frame's top, where a
    /// collection writes `None`. After the first call or allocation, no `SLOAD` reads such a
    /// slot, and every later snapshot with frame markers lists each such slot the trace
    /// `SLOAD`s (it cannot rely on memory to restore it).
    fn check_frame_slots(&self) -> Res {
        let snaps = self.buf.snaps();
        let mut lowest: Option<u32> = None;
        for n in 0..snaps.len() as u32 {
            if let (Some(base), _) = frame_slots(self.buf.snap_entries(n)) {
                lowest = Some(lowest.map_or(base, |b| b.min(base)));
            }
        }
        let Some(lowest) = lowest else {
            return Ok(());
        };
        let Some(first_gc) = self.buf.inst_refs().find(|r| self.buf.op(*r).is_call_point()) else {
            return Ok(());
        };
        let loaded: Vec<(IrRef, u32)> = self
            .buf
            .inst_refs()
            .filter(|r| self.buf.op(*r) == IrOp::SLOAD)
            .map(|r| (r, u32::from(self.buf.ins(r).op1)))
            .collect();
        for &(r, slot) in &loaded {
            ensure(r < first_gc || slot < lowest, || {
                format!(
                    "{:04}: SLOAD of frame slot {slot} after the GC point {:04}",
                    r.ins_number(),
                    first_gc.ins_number()
                )
            })?;
        }
        for (n, snap) in snaps.iter().enumerate() {
            if snap.ins <= first_gc || snap.is_sync() {
                continue;
            }
            let (Some(base), values) = frame_slots(self.buf.snap_entries(n as u32)) else {
                continue;
            };
            let missing = loaded.iter().find(|&&(r, slot)| {
                r < snap.ins
                    && slot >= base
                    && slot < u32::from(snap.topslot)
                    // Inherit slots must be loaded before GC too, but the side head wrote
                    // them for object replay, not for a frame pushed later at this address.
                    && self.buf.ins(r).op2 & SLOAD_INHERIT == 0
                    && !values.iter().any(|entry| entry.slot() == slot)
            });
            if let Some(&(r, slot)) = missing {
                return Err(format!(
                    "snap {n}: frame slot {slot} (SLOAD {:04}) left to memory after the GC point {:04}",
                    r.ins_number(),
                    first_gc.ins_number()
                ));
            }
        }
        Ok(())
    }

    /// The single `LOOP` instruction, if any.
    fn find_loop(&self) -> Result<Option<IrRef>, String> {
        let mut found = None;
        for r in self.buf.inst_refs() {
            if self.buf.op(r) == IrOp::LOOP {
                ensure(found.is_none(), || "more than one LOOP".to_owned())?;
                found = Some(r);
            }
        }
        ensure(self.buf.op(IrRef::BASE) == IrOp::BASE, || {
            "slot 0000 is not BASE".to_owned()
        })?;
        ensure(self.buf.op(IrRef::TH) == IrOp::TH, || {
            "slot 0001 is not TH".to_owned()
        })?;
        Ok(found)
    }

    /// The base type of `r`.
    fn ty(&self, r: u16) -> IrType {
        self.buf.ty(IrRef(r)).base()
    }

    fn has_constant(&self, r: IrRef) -> bool {
        let slot = constant_index(r);
        self.consts
            .get(slot / 64)
            .is_some_and(|word| word & (1_u64 << (slot % 64)) != 0)
    }

    /// A valid reference operand of the instruction at `at`.
    fn check_ref(&self, value: u16, at: IrRef) -> Res {
        if value < REF_BIAS {
            ensure(self.has_constant(IrRef(value)), || {
                format!("operand {value:#06x} is not a constant")
            })
        } else {
            ensure(value < at.0, || {
                format!("operand {:04} is not defined before", value - REF_BIAS)
            })
        }
    }

    /// One operand by mode.
    fn check_operand(&self, mode: Operand, value: u16, at: IrRef, optional: bool) -> Res {
        match mode {
            Operand::Ref if optional && value == 0 => Ok(()),
            Operand::Ref => self.check_ref(value, at),
            Operand::Lit | Operand::Cst => {
                ensure(value < REF_BIAS, || format!("literal {value} too large"))
            }
            Operand::No => ensure(value == 0, || "unused operand is not zero".to_owned()),
        }
    }

    /// One instruction.
    fn check_ins(&self, r: IrRef, loop_ref: Option<IrRef>) -> Res {
        let ins = self.buf.ins(r);
        let op = IrOp::from_u8(ins.o).ok_or_else(|| format!("bad opcode byte {}", ins.o))?;
        let info = op.info();
        ensure(info.class != OpClass::Const, || {
            "constant in the instruction area".to_owned()
        })?;
        ensure(ins.t.is_valid(), || "bad type".to_owned())?;
        let fixed =
            (r == IrRef::BASE) == (op == IrOp::BASE) && (r == IrRef::TH) == (op == IrOp::TH);
        ensure(fixed, || "BASE and TH only at 0000 and 0001".to_owned())?;
        let optional_args = op.is_call();
        self.check_operand(info.op1, ins.op1, r, optional_args)?;
        self.check_operand(info.op2, ins.op2, r, false)?;
        // An `int` `NEG`/`ABS` needs its guard bit only when the operand can be `INT_MIN`,
        // whose negated magnitude is not representable. The recorder always sets the bit; the
        // optimizer clears it only after proving the operand's range excludes `INT_MIN`
        // (narrow.rs). Every other op still demands the bit through its `M` flag.
        let guard_required = info.guard_required();
        if ins.t.is_guard() {
            ensure(info.guard_allowed(), || {
                format!("{} cannot be a guard", op.name())
            })?;
            // (A sunk allocation runs no code: an inheriting side trace's first copy, §5.11.)
            // Snapshots are ordered (checked by check_snap). For coverage alone
            // the first one suffices; no need to search for the active snapshot.
            let covered = self.buf.snaps().first().is_some_and(|snap| snap.ins <= r)
                || crate::ir::sunk::is_sunk(self.buf, r);
            ensure(covered, || "guard without a snapshot".to_owned())?;
        } else {
            ensure(!guard_required, || {
                format!("{} needs the guard bit", op.name())
            })?;
        }
        self.check_types(r, op, ins, loop_ref)
    }

    /// Type rules per opcode.
    fn check_types(&self, r: IrRef, op: IrOp, ins: IrIns, loop_ref: Option<IrRef>) -> Res {
        let t = ins.t.base();
        let (a, b) = (self.ty(ins.op1), self.ty(ins.op2));
        let name = op.name();
        let same = |allowed: bool| {
            ensure(allowed && a == t && b == t, || {
                format!("{name} {} {} -> {}", a.name(), b.name(), t.name())
            })
        };
        let nil = || ensure(t == IrType::NIL, || format!("{name} has no result"));
        // A binary32 value feeds only single-precision arithmetic and its widening.
        let info = op.info();
        let f32_operand = (info.op1 == Operand::Ref && a == IrType::F32)
            || (info.op2 == Operand::Ref && b == IrType::F32);
        ensure(
            !f32_operand || matches!(op, IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::DIV | IrOp::FPMATH | IrOp::CONV),
            || format!("{name} of an f32 operand"),
        )?;
        match op {
            IrOp::LT
            | IrOp::GE
            | IrOp::LE
            | IrOp::GT
            | IrOp::ULT
            | IrOp::UGE
            | IrOp::ULE
            | IrOp::UGT => {
                nil()?;
                ensure(a == b && is_ordered(a), || {
                    format!("{name} on {} and {}", a.name(), b.name())
                })
            }
            IrOp::CMPEQ | IrOp::CMPNE | IrOp::CMPLT | IrOp::CMPLE => ensure(
                t == IrType::BOOL && a == b && matches!(a, IrType::INT | IrType::I64 | IrType::FLT),
                || format!("{name} needs two numbers of the same type and a bool result"),
            ),
            IrOp::EQ | IrOp::NE => {
                nil()?;
                ensure(a == b && a != IrType::NIL, || {
                    format!("{name} on {} and {}", a.name(), b.name())
                })
            }
            IrOp::ABC => {
                nil()?;
                ensure(a == IrType::I64 && b == IrType::I64, || {
                    "ABC needs i64 operands".to_owned()
                })
            }
            IrOp::ERRCHK => {
                nil()?;
                ensure(a == IrType::VAL, || "ERRCHK needs a val".to_owned())?;
                self.check_own_snapshot(r)
            }
            IrOp::POLL | IrOp::NOP | IrOp::USE | IrOp::LOOP => nil(),
            IrOp::PROF => {
                nil()?;
                ensure(usize::from(ins.op1) < self.buf.sample_sites.len(), || {
                    "PROF names no sample site".to_owned()
                })
            }
            IrOp::BASE | IrOp::TH => ensure(t == IrType::PTR, || format!("{name} is ptr")),
            IrOp::PHI => {
                let loop_ref = loop_ref.ok_or_else(|| "PHI without LOOP".to_owned())?;
                ensure(r > loop_ref, || "PHI before LOOP".to_owned())?;
                ensure(ins.op1 >= REF_BIAS && ins.op1 < loop_ref.0, || {
                    "PHI's first operand must be defined before LOOP".to_owned()
                })?;
                same(true)
            }
            IrOp::RENAME => {
                nil()?;
                ensure((ins.op2 as usize) < self.buf.snaps().len(), || {
                    "RENAME of a missing snapshot".to_owned()
                })
            }
            IrOp::ADD | IrOp::SUB if t == IrType::PTR => {
                ensure(a == IrType::PTR && b == IrType::I64, || {
                    format!("{name} on ptr needs ptr and i64")
                })
            }
            IrOp::ADD | IrOp::SUB => same(matches!(t.0, 5 | 6 | 16 | 17 | 21)),
            IrOp::MUL => same(matches!(t, IrType::FLT | IrType::F32 | IrType::I64 | IrType::INT)),
            IrOp::DIV => same(t == IrType::FLT || t == IrType::F32),
            IrOp::UMULH => same(t == IrType::I64),
            IrOp::CLZ | IrOp::CTZ => ensure(
                t == IrType::I64 && a == IrType::I64 && matches!(ins.op2, 32 | 64),
                || format!("{name} needs an i64 and width 32 or 64"),
            ),
            IrOp::POPCNT => ensure(
                t == IrType::I64 && a == IrType::I64 && ins.op2 == 64,
                || format!("{name} needs an i64"),
            ),
            IrOp::MULERR | IrOp::FSQRT2 => same(t == IrType::FLT),
            IrOp::FDIV2 => {
                let pair = |arg: IrRef| {
                    let pair = self.buf.ins(arg);
                    !arg.is_const()
                        && pair.op() == IrOp::CARG
                        && self.ty(pair.op1) == IrType::FLT
                        && self.ty(pair.op2) == IrType::FLT
                };
                ensure(
                    t == IrType::FLT && pair(ins.ref1()) && pair(ins.ref2()),
                    || "FDIV2 is flt of two CARG pairs of flt".to_owned(),
                )
            }
            IrOp::SELECT => {
                let pair = self.buf.ins(ins.ref2());
                ensure(
                    a == IrType::BOOL
                        && t != IrType::NIL
                        && !ins.ref2().is_const()
                        && pair.op() == IrOp::CARG
                        && self.ty(pair.op1) == t
                        && self.ty(pair.op2) == t,
                    || format!("SELECT is a bool and a CARG pair of two {}", t.name()),
                )
            }
            IrOp::FHI => ensure(
                t == IrType::FLT
                    && ins.op1 == r.0 - 1
                    && matches!(self.buf.op(ins.ref1()), IrOp::FSQRT2 | IrOp::FDIV2),
                || "FHI is flt of the paired operation right before it".to_owned(),
            ),
            IrOp::NEG | IrOp::ABS => ensure(matches!(t.0, 5 | 6 | 16) && a == t, || {
                format!("{name} on {}", a.name())
            }),
            IrOp::MIN | IrOp::MAX => same(matches!(t.0, 5 | 6 | 16)),
            IrOp::F32PACK => ensure(t == IrType::U32 && a == IrType::FLT, || "F32PACK needs flt -> u32".to_owned()),
            IrOp::F32UNPACK => ensure(t == IrType::FLT && a == IrType::U32, || "F32UNPACK needs u32 -> flt".to_owned()),
            IrOp::BSWAP => ensure(a == t && matches!(t, IrType::U16 | IrType::I32 | IrType::U32 | IrType::I64 | IrType::FLT), || {
                "BSWAP needs a raw 16-, 32- or 64-bit word".to_owned()
            }),
            IrOp::FTOI32 => ensure(t == IrType::U32 && a == IrType::FLT, || "FTOI32 needs flt -> u32".to_owned()),
            IrOp::FPMATH => ensure(
                (t == IrType::FLT && a == IrType::FLT && ins.op2 <= crate::ir::ops::FPM_F32)
                    || (t == IrType::F32 && a == IrType::F32 && ins.op2 == crate::ir::ops::FPM_SQRT),
                || "FPMATH needs flt and a known function, or f32 and sqrt".to_owned(),
            ),
            // `i64`: a wide Python int (jit-ir.md §2.1).
            IrOp::ADDOV | IrOp::SUBOV | IrOp::MULOV | IrOp::FLOORDIV | IrOp::MOD => {
                same(t == IrType::INT || t == IrType::I64)
            }
            IrOp::BAND | IrOp::BOR | IrOp::BXOR => same(is_bitwise(t)),
            IrOp::BNOT => ensure((t == IrType::INT || t == IrType::I64) && a == t, || {
                "BNOT on int or i64".to_owned()
            }),
            IrOp::BSHL | IrOp::BSHR | IrOp::BSAR => ensure(
                (t.is_raw_int() || t == IrType::PTR) && a == t && b == IrType::I64,
                || format!("{name} needs a raw value and an i64 count"),
            ),
            IrOp::PSHL | IrOp::PSAR => ensure(
                (t == IrType::INT || t == IrType::I64) && a == t && b == IrType::I64,
                || format!("{name} needs an int or i64 and an i64 count"),
            ),
            IrOp::CONV => self.check_conv(ins),
            IrOp::BOX => ensure(t == IrType::VAL && a.is_value() && a != IrType::VAL, || {
                format!("BOX of {}", a.name())
            }),
            IrOp::UNBOX => ensure(
                a == IrType::VAL
                    && t.is_value()
                    && t != IrType::VAL
                    && (ins.op2 == 0 || (ins.op2 == UNBOX_INTS && t == IrType::INT)),
                || format!("UNBOX of {} to {}", a.name(), t.name()),
            ),
            IrOp::FREF => {
                ensure(t == IrType::PTR, || "FREF is ptr".to_owned())?;
                self.check_field_object(ins).map(|_| ())
            }
            IrOp::AREF => ensure(
                t == IrType::PTR && a == IrType::PTR && b == IrType::I64,
                || "AREF needs ptr and i64".to_owned(),
            ),
            // FUNC also has a trailing Value word for its own-property dictionary.
            IrOp::IREF => ensure(
                t == IrType::PTR && matches!(a, IrType::OBJ | IrType::PTR | IrType::FUNC),
                || "IREF needs an obj".to_owned(),
            ),
            IrOp::SLOAD => self.check_sload(r, ins),
            IrOp::FLOAD => self.check_fload(ins),
            IrOp::LPRESENT => ensure(
                t == IrType::NIL && a == IrType::LIST && b == IrType::I64,
                || "LPRESENT needs an exact list and an i64 index".to_owned(),
            ),
            IrOp::DPROBE => ensure(
                t == IrType::I64
                    && a == IrType::PTR
                    && crate::ir::ops::DictProbeArgs::decode(self.buf, ins.ref2()).is_some(),
                || "DPROBE needs dict entries and a valid probe argument chain".to_owned(),
            ),
            IrOp::TPROBE => ensure(
                t == IrType::I64
                    && a == IrType::PTR
                    && crate::ir::ops::TableProbeArgs::decode(self.buf, ins.ref2()).is_some(),
                || "TPROBE needs JS collection entries and a valid probe argument chain".to_owned(),
            ),
            IrOp::ALOAD | IrOp::ILOAD => {
                let want = if op == IrOp::ALOAD {
                    IrOp::AREF
                } else {
                    IrOp::IREF
                };
                ensure(self.buf.op(ins.ref1()) == want, || {
                    format!("{name} needs a {}", want.name())
                })?;
                Self::check_value_load(ins.t)
            }
            IrOp::XLOAD => self.check_xload(ins),
            IrOp::ATLOAD | IrOp::ATSTORE | IrOp::ATADD | IrOp::ATSUB | IrOp::ATAND | IrOp::ATOR
            | IrOp::ATXOR | IrOp::ATXCHG | IrOp::ATCAS => {
                let raw = |ty| matches!(ty, IrType::U8 | IrType::U16 | IrType::U32 | IrType::I32);
                let valid = match op {
                    IrOp::ATLOAD => raw(t),
                    IrOp::ATSTORE => t == IrType::NIL && raw(b),
                    IrOp::ATCAS => {
                        let pair = self.buf.ins(ins.ref2());
                        raw(t) && pair.op() == IrOp::CARG && self.ty(pair.op1) == t && self.ty(pair.op2) == t
                    }
                    _ => raw(t) && t == b,
                };
                ensure(a == IrType::PTR && valid, || format!("{name} needs a pointer and matching raw integer widths"))
            }
            IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::XSTORE | IrOp::XASTORE => self.check_store(op, ins),
            IrOp::LREV => {
                nil()?;
                ensure(a == IrType::PTR && b == IrType::PTR, || {
                    "LREV needs two item addresses".to_owned()
                })
            }
            IrOp::OBAR => {
                nil()?;
                ensure(a.is_heap(), || "OBAR needs a heap object".to_owned())
            }
            IrOp::ABAR => {
                nil()?;
                ensure(matches!(a, IrType::LIST | IrType::DICT), || {
                    "ABAR needs an exact list or dict".to_owned()
                })?;
                let index = if self.buf.op(ins.ref2()) == IrOp::CARG {
                    let pair = self.buf.ins(ins.ref2());
                    ensure(self.ty(pair.op2) == IrType::VAL, || {
                        "conditional ABAR needs a boxed value".to_owned()
                    })?;
                    pair.op1
                } else {
                    ins.op2
                };
                ensure(self.ty(index) == IrType::I64, || {
                    "ABAR needs an i64 entry index".to_owned()
                })
            }
            IrOp::NEWTUPLE => {
                ensure(t == IrType::TUPLE, || "NEWTUPLE is tuple".to_owned())?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWDICT => {
                ensure(t == IrType::DICT && crate::ir::sunk::dict_fields(self.buf, ins).is_some(), || {
                    "NEWDICT needs an ordered recipe of exact str constants and values".to_owned()
                })?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWCOMPACTDICT => {
                ensure(
                    t == IrType::DICT && a == IrType::OBJ && self.buf.op(ins.ref1()) == IrOp::KOBJ,
                    || "NEWCOMPACTDICT needs a constant literal template".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWLIST => {
                ensure(t == IrType::LIST, || "NEWLIST is list".to_owned())?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWOBJ | IrOp::NEWCELL => {
                ensure(
                    t == IrType::OBJ && self.buf.op(ins.ref1()) == IrOp::KOBJ,
                    || format!("{op:?} needs an obj result and a KOBJ class"),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWTYPED => {
                ensure(
                    t == IrType::OBJ && self.buf.op(ins.ref1()) == IrOp::KOBJ
                        && vm::js_runtime::buffers::inline_typed_array_layout(ins.op2).is_some(),
                    || "NEWTYPED needs a constant class and a small storage recipe".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWSTRJOIN => {
                ensure(
                    t == IrType::STR && a == IrType::OBJ && self.buf.op(ins.ref1()) == IrOp::KOBJ
                        && objects::string::inline_join_layout(ins.op2).is_some(),
                    || "NEWSTRJOIN needs a constant class and a short string recipe".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWBIGINT => {
                ensure(
                    matches!(t, IrType::OBJ | IrType::BIGINT) && self.buf.op(ins.ref1()) == IrOp::KOBJ,
                    || "NEWBIGINT needs a heap integer type and a KOBJ class".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWSTR => {
                ensure(
                    t == IrType::STR && a == IrType::STR && self.buf.op(ins.ref1()) == IrOp::KOBJ,
                    || "NEWSTR needs an exact str constant".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWITER => {
                let kind = match a {
                    IrType::LIST => 0,
                    IrType::TUPLE => 1,
                    // A range iterator names its type (a constant), not a sequence.
                    _ if ins.op2 == crate::ir::ops::NEWITER_RANGE
                        && self.buf.op(ins.ref1()) == IrOp::KOBJ =>
                    {
                        crate::ir::ops::NEWITER_RANGE
                    }
                    _ => u16::MAX,
                };
                ensure(t == IrType::OBJ && ins.op2 == kind, || {
                    "NEWITER is obj over a list (#0), a tuple (#1) or the range iterator type (#2)"
                        .to_owned()
                })?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWMETHOD => {
                ensure(
                    t == IrType::OBJ && self.buf.op(ins.ref1()) == IrOp::KOBJ
                        && a == IrType::FUNC && b.is_heap(),
                    || "NEWMETHOD needs a constant function and a heap receiver".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWFUNC => {
                let args = crate::ir::sunk::format_args(self.buf, ins.ref1());
                ensure(
                    t == IrType::FUNC
                        && args.is_some_and(|[_, spec, parent, ..]| {
                            self.ty(spec.0) == IrType::I64
                                && matches!(self.ty(parent.0), IrType::FUNC | IrType::VAL)
                        }),
                    || {
                        "NEWFUNC is func of (code KOBJ, spec i64, parent func or val, w0, w1)"
                            .to_owned()
                    },
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::NEWMATCH => {
                let args = crate::ir::sunk::match_args(self.buf, ins.ref1());
                ensure(
                    t == IrType::LIST
                        && args.is_some_and(|[_, subject, start]| {
                            matches!(self.ty(subject.0), IrType::STR | IrType::VAL)
                                && matches!(self.ty(start.0), IrType::INT | IrType::VAL)
                        }),
                    || "NEWMATCH is list of (payload KOBJ, subject str, lastIndex int)".to_owned(),
                )?;
                self.check_alloc_snapshot(r)
            }
            IrOp::VSTR => ensure(
                t == IrType::STR && crate::ir::sunk::format_args(self.buf, ins.ref1()).is_some(),
                || "VSTR requires a compact format plan and its four arguments".to_owned(),
            ),
            IrOp::CARG => ensure(t == IrType::NIL && b != IrType::NIL, || {
                "CARG is nil with a typed argument".to_owned()
            }),
            IrOp::CALLN | IrOp::CALLL | IrOp::CALLA | IrOp::CALLS => self.check_call(r, op, ins),
            IrOp::CALLG => {
                nil()?;
                ensure(self.buf.op(ins.ref1()) == IrOp::K32, || {
                    "CALLG needs a K32 pc".to_owned()
                })?;
                let n = self
                    .buf
                    .snapshot_at(r)
                    .ok_or_else(|| "CALLG without a snapshot".to_owned())?;
                // The step writes the frame back as `Value`s: a wide int is boxed by a helper
                // first (jit-ir.md §2.1).
                let wide = self
                    .buf
                    .snap_values(n)
                    .any(|entry| self.ty(entry.value().0) == IrType::I64);
                ensure(!wide, || "CALLG snapshot holds an i64".to_owned())?;
                // Inside inlined frames the step carries the distance to its recorded end.
                let framed = self.buf.snap_entries(n).iter().any(|entry| entry.is_frame());
                ensure(framed == (ins.op2 != 0), || {
                    "CALLG distance does not match its snapshot's frames".to_owned()
                })?;
                // The step reads interpreter memory: no store may still be deferred.
                let deferred = self.buf.snap_values(n).any(|entry| entry.is_store());
                ensure(!deferred, || {
                    "CALLG snapshot holds a deferred store".to_owned()
                })
            }
            IrOp::KPRI
            | IrOp::K32
            | IrOp::KINT
            | IrOp::KFLT
            | IrOp::KOBJ
            | IrOp::KPTR
            | IrOp::KVAL
            | IrOp::KI64 => Err("constant in the instruction area".to_owned()),
        }
    }

    /// An `ERRCHK` at `r` is the only guard of its snapshot, which starts at `r` (the exit kind
    /// is per snapshot).
    fn check_own_snapshot(&self, r: IrRef) -> Res {
        let n = self
            .buf
            .snapshot_at(r)
            .ok_or_else(|| "ERRCHK without a snapshot".to_owned())?;
        ensure(self.buf.snaps()[n as usize].ins == r, || {
            "ERRCHK must start its own snapshot".to_owned()
        })?;
        let end = self
            .buf
            .snaps()
            .get(n as usize + 1)
            .map_or_else(|| self.buf.nins(), |next| next.ins);
        let shared = (r.0 + 1..end.0).any(|other| self.buf.ty(IrRef(other)).is_guard());
        ensure(!shared, || {
            "ERRCHK shares its snapshot with another guard".to_owned()
        })
    }

    /// The exit of the allocation at `r` re-executes its bytecode, so nothing between its
    /// snapshot's first instruction and `r` changes state the interpreter sees: no store
    /// (except into an allocation of that stretch) and no `CALLS`/`CALLG`.
    fn check_alloc_snapshot(&self, r: IrRef) -> Res {
        let Some(n) = self.buf.snapshot_at(r) else {
            // A sunk allocation runs no code: an inheriting side trace replays its parent's
            // objects before snapshot 0 (jit-ir.md §5.11).
            return if crate::ir::sunk::is_sunk(self.buf, r) {
                Ok(())
            } else {
                Err("allocation without a snapshot".to_owned())
            };
        };
        let start = self.buf.snaps()[n as usize].ins;
        for other in start.0..r.0 {
            let ins = self.buf.ins(IrRef(other));
            let fresh = crate::ir::sunk::store_target(self.buf, ins)
                .is_some_and(|(owner, _)| owner >= start);
            let changes = match ins.op() {
                op if op.is_memory_store() => !fresh,
                op if op.is_atomic() => true,
                IrOp::LREV | IrOp::CALLS | IrOp::CALLG => true,
                _ => false,
            };
            ensure(!changes, || {
                format!(
                    "{:04} changes state inside the snapshot of allocation {:04}",
                    other - REF_BIAS,
                    r.0 - REF_BIAS
                )
            })?;
        }
        Ok(())
    }

    /// `CONV` mode, operand and guard.
    fn check_conv(&self, ins: IrIns) -> Res {
        let guard = conv_guard(ins.op2).ok_or_else(|| format!("bad CONV mode {:#x}", ins.op2))?;
        ensure(self.ty(ins.op1) == conv_src(ins.op2), || {
            "CONV operand type".to_owned()
        })?;
        ensure(ins.t.base() == conv_dst(ins.op2), || {
            "CONV result type".to_owned()
        })?;
        let optional_guard =
            conv_src(ins.op2) == IrType::I64 && conv_dst(ins.op2) == IrType::INT;
        ensure(optional_guard || ins.t.is_guard() == guard, || {
            (if guard {
                "CONV needs the guard bit"
            } else {
                "CONV cannot be a guard"
            })
            .to_owned()
        })
    }

    /// The object operand of `FREF`/`FLOAD` for its field.
    fn check_field_object(&self, ins: IrIns) -> Result<Field, String> {
        let field = Field::from_u16(ins.op2).ok_or_else(|| format!("bad field {}", ins.op2))?;
        if let Some(word) = field.str_join_word() {
            let owner = self.buf.ins(ins.ref1());
            ensure(
                owner.op() == IrOp::NEWSTRJOIN
                    && objects::string::inline_join_layout(owner.op2).is_some_and(|(_, _, n)| word < n),
                || format!("{} requires an in-range NEWSTRJOIN word", field.name()),
            )?;
        }
        if field.is_thread() {
            ensure(ins.op1 == IrRef::TH.0, || {
                "thread fields take TH".to_owned()
            })?;
        } else {
            let a = self.ty(ins.op1);
            ensure(a.is_heap() || a == IrType::PTR, || {
                format!("{} of a {}", field.name(), a.name())
            })?;
        }
        Ok(field)
    }

    /// A typed load of a `Value`: guarded unless `val`.
    fn check_value_load(t: IrType) -> Res {
        let base = t.base();
        ensure(base.is_value(), || {
            format!("load of a {} from a Value", base.name())
        })?;
        ensure(!(base == IrType::VAL && t.is_guard()), || {
            "a val load needs no guard".to_owned()
        })
    }

    /// `SLOAD` flags against the type.
    fn check_sload(&self, r: IrRef, ins: IrIns) -> Res {
        let t = ins.t;
        ensure(ins.op2 & !SLOAD_MASK == 0, || "bad SLOAD flags".to_owned())?;
        if ins.op2 & SLOAD_INHERIT != 0 {
            ensure(
                ins.op2 == SLOAD_PARENT | SLOAD_INHERIT
                    && self.buf.snaps().first().is_some_and(|snap| r < snap.ins),
                || "inherit scratch load must be an unchecked parent load before snapshot 0".to_owned(),
            )?;
        }
        Self::check_value_load(t)?;
        let typecheck = ins.op2 & SLOAD_TYPECHECK != 0;
        ensure(typecheck == t.is_guard(), || {
            "SLOAD typecheck flag and guard bit differ".to_owned()
        })?;
        ensure(ins.op2 & SLOAD_INTS == 0 || t.base() == IrType::INT, || {
            "SLOAD ints flag on a non-int".to_owned()
        })
    }

    /// `FLOAD` field kind against the type.
    fn check_fload(&self, ins: IrIns) -> Res {
        let field = self.check_field_object(ins)?;
        ensure(field != Field::DictInlineValues, || {
            "dict.inline_values is an array base; use FREF and ALOAD".to_owned()
        })?;
        if field.kind() == FieldKind::Val {
            Self::check_value_load(ins.t)
        } else {
            // (The `PHI` flag marks a loop-carried operand, whatever the load.)
            let t = IrType(ins.t.0 & !IrType::PHI);
            ensure(t == field.kind().ir_type(), || {
                format!(
                    "{} loads as {}",
                    field.name(),
                    field.kind().ir_type().name()
                )
            })
        }
    }

    /// `XLOAD` flags against the type.
    fn check_xload(&self, ins: IrIns) -> Res {
        ensure(self.ty(ins.op1) == IrType::PTR, || {
            "XLOAD needs a ptr".to_owned()
        })?;
        ensure(ins.op2 & !XLOAD_MASK == 0, || "bad XLOAD flags".to_owned())?;
        if ins.op2 & XLOAD_ATOMIC != 0 {
            return ensure(ins.op2 == (XLOAD_ATOMIC | XLOAD_VOLATILE | 3) && ins.t == IrType::I64, || {
                "XLOAD atomic needs volatile i64".to_owned()
            });
        }
        let width = 1_u32 << (ins.op2 & XLOAD_WIDTH);
        if ins.op2 & XLOAD_VALUE != 0 {
            ensure(width == 8, || "a Value is 8 bytes".to_owned())?;
            Self::check_value_load(ins.t)
        } else {
            ensure(
                (ins.t.is_raw() || ins.t.base() == IrType::FLT) && !ins.t.is_guard() && ins.t.width() == width,
                || "XLOAD type and width differ".to_owned(),
            )
        }
    }

    /// Stores: reference kind and stored value.
    fn check_store(&self, op: IrOp, ins: IrIns) -> Res {
        ensure(ins.t.base() == IrType::NIL, || {
            "stores have no result".to_owned()
        })?;
        let value = self.ty(ins.op2);
        match op {
            IrOp::FSTORE => {
                ensure(self.buf.op(ins.ref1()) == IrOp::FREF, || {
                    "FSTORE needs an FREF".to_owned()
                })?;
                let addr = self.buf.ins(ins.ref1());
                let field = Field::from_u16(addr.op2).ok_or_else(|| "FSTORE through a bad field".to_owned())?;
                ensure(!field.typed_view_init() || self.buf.op(addr.ref1()) == IrOp::NEWTYPED, || {
                    format!("{} requires a NEWTYPED allocation", field.name())
                })?;

                let owner = self.buf.ins(addr.ref1());
                let join_metadata = matches!(field, Field::StrLength | Field::StrState)
                    && owner.op() == IrOp::NEWSTRJOIN && objects::string::inline_join_variable(owner.op2);
                ensure(!field.readonly() || join_metadata, || {
                    format!("{} is read-only", field.name())
                })?;
                if field.kind() == FieldKind::Val {
                    ensure(value.is_value(), || "Value field needs a value".to_owned())
                } else {
                    ensure(value == field.kind().ir_type(), || {
                        "raw field type".to_owned()
                    })
                }
            }
            IrOp::ASTORE | IrOp::ISTORE => {
                let want = if op == IrOp::ASTORE {
                    IrOp::AREF
                } else {
                    IrOp::IREF
                };
                ensure(self.buf.op(ins.ref1()) == want, || {
                    format!("needs a {}", want.name())
                })?;
                if op == IrOp::ISTORE {
                    let base = self.buf.ins(ins.ref1()).op1;
                    ensure(matches!(self.ty(base), IrType::OBJ | IrType::PTR), || {
                        "ISTORE needs an obj or ptr base".to_owned()
                    })?;
                }
                ensure(value.is_value(), || "items hold values".to_owned())
            }
            IrOp::XASTORE => ensure(self.ty(ins.op1) == IrType::PTR && value == IrType::I64, || {
                "XASTORE needs ptr and i64".to_owned()
            }),
            _ => {
                ensure(self.ty(ins.op1) == IrType::PTR, || {
                    "XSTORE needs a ptr".to_owned()
                })?;
                ensure(value != IrType::NIL, || "XSTORE of nothing".to_owned())
            }
        }
    }

    /// Helper calls against the call table.
    fn check_call(&self, r: IrRef, op: IrOp, ins: IrIns) -> Res {
        let Some(calls) = self.calls else {
            return Ok(());
        };
        let info = calls
            .get(ins.op2 as usize)
            .ok_or_else(|| format!("call id {} not in the table", ins.op2))?;
        ensure(info.effects.call_op() == op, || {
            format!(
                "{} must be called with {}",
                info.name,
                info.effects.call_op().name()
            )
        })?;
        ensure(info.ret == ins.t.base(), || {
            format!("{} returns {}", info.name, info.ret.name())
        })?;
        let mut args = usize::from(ins.op1 != 0);
        let mut cursor = ins.ref1();
        while cursor.0 != 0 && !cursor.is_const() && self.buf.op(cursor) == IrOp::CARG {
            args += 1;
            cursor = self.buf.ins(cursor).ref1();
        }
        ensure(args == info.ir_args(), || {
            format!(
                "{} takes {} arguments, got {args}",
                info.name,
                info.ir_args()
            )
        })?;
        ensure(
            info.result
                .ir_type()
                .is_none_or(|ty| ty == info.ret),
            || format!("{} reads its C result as another type", info.name),
        )?;
        // CARG links run from the last argument to the first. Walk the
        // signature backwards rather than allocating and reversing its refs.
        let mut cursor = ins.ref1();
        for kind in info.args.iter().rev().filter(|kind| **kind != ArgKind::Thread) {
            let arg = if !cursor.is_const() && self.buf.op(cursor) == IrOp::CARG {
                let cell = self.buf.ins(cursor);
                cursor = cell.ref1();
                cell.ref2()
            } else {
                cursor
            };
            ensure(!kind.is_fp() || self.buf.ty(arg).base() == IrType::FLT, || {
                format!("{} takes a flt argument, got {}", info.name, self.buf.ty(arg).name())
            })?;
        }
        if info.effects.contains(Effects::RAISE) {
            let next = self.buf.ins(IrRef(r.0 + 1));
            ensure(next.op() == IrOp::ERRCHK && next.op1 == r.0, || {
                format!("{} may raise: ERRCHK must follow", info.name)
            })?;
        }
        Ok(())
    }

    /// Checks one snapshot and reports whether it has any deferred stores.
    fn check_snap(&self, n: u32) -> Result<bool, String> {
        let snaps = self.buf.snaps();
        let snap = snaps[n as usize];
        ensure(
            snap.ins >= IrRef::FIRST && snap.ins <= self.buf.nins(),
            || "snapshot outside the instructions".to_owned(),
        )?;
        if let Some(previous) = n.checked_sub(1) {
            ensure(snaps[previous as usize].ins <= snap.ins, || {
                "snapshots out of order".to_owned()
            })?;
        }
        let entries = self.buf.snap_entries(n);
        ensure(entries.len() == snap.nent as usize, || {
            "snapshot map truncated".to_owned()
        })?;
        let mut frames = 0_u32;
        let mut generators = 0_u32;
        let mut in_gen = false;
        // In a running snapshot (ADR 0117): past the first function frame marker after the
        // generator markers, where entries are value-stack slots again.
        let mut above = false;
        let running = snap.flags & crate::ir::snap::SNAP_GEN_RUNNING != 0;
        let mut stores: Vec<(IrRef, u32)> = Vec::new();
        for (index, entry) in crate::ir::snap::records(entries) {
            let value = entry.value();
            if entry.is_store() {
                // Deferred stores come first (jit-ir.md §5.10), once per location.
                ensure(stores.len() == index, || {
                    "a deferred store after other entries".to_owned()
                })?;
                ensure(!snap.is_sync(), || {
                    "a deferred store in a sync snapshot".to_owned()
                })?;
                let place = (entry.store_object(), entry.slot());
                ensure(!stores.contains(&place), || {
                    "two deferred stores to one location".to_owned()
                })?;
                stores.push(place);
                self.check_deferred_store(*entry, snap.ins)?;
                continue;
            }
            if entry.is_frame() {
                ensure(index + 1 < entries.len(), || {
                    "frame marker without data".to_owned()
                })?;
                // Function frames come first; generator markers (one per inlined generator
                // frame, each consumed by the body before it) are innermost. A running
                // snapshot has the generator markers first and the function frames inlined
                // above the innermost generator body after them.
                ensure(!in_gen || entry.is_gen() || running, || {
                    "a generator marker must be the innermost".to_owned()
                })?;
                if entry.is_gen() {
                    ensure(!running || (frames == 0 && !above), || {
                        "a running snapshot has its generator markers first".to_owned()
                    })?;
                    in_gen = true;
                    generators += 1;
                    self.check_gen_marker(value, snap.ins)?;
                } else {
                    above |= in_gen;
                    frames += 1;
                    // The marker for a dynamic closure is its guarded code. Its value
                    // entry must restore a function into FUNC_SLOT; for an unescaped
                    // NEWFUNC we can also verify the code directly from the recipe.
                    let dynamic = self.ty(value.0) == IrType::OBJ
                        && entries.get(index + 2).is_some_and(|function| {
                            !function.is_frame() && !function.is_store() && !function.is_norestore()
                                && entry.slot().checked_add_signed(abi::FUNC_SLOT as i32) == Some(function.slot())
                                && self.ty(function.value().0) == IrType::FUNC
                                && (self.buf.op(function.value()) != IrOp::NEWFUNC
                                    || crate::ir::sunk::format_args(self.buf, self.buf.ins(function.value()).ref1())
                                        .is_some_and(|args| args[0] == value))
                        });
                    ensure(self.buf.op(value) == IrOp::KOBJ && (self.ty(value.0) == IrType::FUNC || dynamic),
                        || "frame marker needs a function or a fresh function's code and header slot".to_owned())?;
                }
                continue;
            }
            // Entries after a generator marker are image slots, which `topslot` does not bound
            // (up to a running snapshot's first function frame marker).
            let topslot = (!in_gen || above).then_some(snap.topslot);
            self.check_snap_value(*entry, snap.ins, topslot)?;
        }
        if running {
            // Function frames above the innermost body are optional: without them the exit
            // is a raise in that body (ADR 0117).
            ensure(generators > 0, || {
                "a running snapshot needs generator markers".to_owned()
            })?;
            // Its generators are pushed as frames: the depth counts them.
            frames += generators;
        }
        ensure(frames == u32::from(snap.depth), || {
            format!("depth {} but {frames} frame markers", snap.depth)
        })?;
        Ok(!stores.is_empty())
    }

    /// A deferred store of a snapshot covering instructions from `ins`: its object and value
    /// defined before it, the object a heap object, the value of the target's type.
    fn check_deferred_store(&self, entry: SnapEntry, ins: IrRef) -> Res {
        let (object, value) = (entry.store_object(), entry.value());
        for r in [object, value] {
            if r.is_const() {
                ensure(self.has_constant(r), || {
                    "deferred store of no constant".to_owned()
                })?;
            } else {
                ensure(r < ins, || {
                    format!(
                        "deferred store of {:04} defined after the snapshot",
                        r.ins_number()
                    )
                })?;
            }
        }
        ensure(self.ty(object.0).is_heap(), || {
            "deferred store into a non-object".to_owned()
        })?;
        ensure(!crate::ir::sunk::is_sunk(self.buf, object), || {
            "deferred store into a sunk allocation".to_owned()
        })?;
        // The sink pass ran first: a field or inline store's value escapes; a generator image
        // store carries a sunk allocation, which the exit materialises (§11.4).
        let image = matches!(entry.store_target(), crate::ir::StoreTarget::Image(_));
        let sunk = crate::ir::sunk::is_sunk(self.buf, value);
        ensure(sunk == image && entry.is_sink() == image, || {
            if image {
                "a generator image store of a value that is not sunk".to_owned()
            } else {
                "deferred store of a sunk allocation".to_owned()
            }
        })?;
        let t = self.ty(value.0);
        match entry.store_target() {
            crate::ir::StoreTarget::Field(id) => {
                let field = Field::from_u16(id)
                    .ok_or_else(|| format!("deferred store to bad field {id}"))?;
                ensure(!field.readonly() && !field.is_thread(), || {
                    format!("deferred store to {}", field.name())
                })?;
                let fits = if field.kind() == FieldKind::Val {
                    t.is_value()
                } else {
                    t == field.kind().ir_type()
                };
                ensure(fits, || {
                    format!("deferred store of {} to {}", t.name(), field.name())
                })
            }
            crate::ir::StoreTarget::Inline(_)
            | crate::ir::StoreTarget::Image(_)
            | crate::ir::StoreTarget::DictInline(_)
            | crate::ir::StoreTarget::DictWord(_) => {
                ensure(t.is_value(), || {
                    "deferred inline store of a raw value".to_owned()
                })
            }
        }
    }

    /// The object of a generator marker in a snapshot covering instructions from `ins`: a
    /// heap-typed constant or an instruction before the snapshot (jit-ir.md §5.8).
    fn check_gen_marker(&self, value: IrRef, ins: IrRef) -> Res {
        if value.is_const() {
            ensure(self.has_constant(value), || {
                "generator marker is not a constant".to_owned()
            })?;
        } else {
            ensure(value < ins, || {
                format!(
                    "generator {:04} defined after the snapshot",
                    value.ins_number()
                )
            })?;
        }
        ensure(self.ty(value.0).is_heap(), || {
            "generator marker needs a heap object".to_owned()
        })
    }

    /// One value entry of a snapshot covering instructions from `ins` (slots below `topslot`
    /// when given).
    fn check_snap_value(&self, entry: SnapEntry, ins: IrRef, topslot: Option<u16>) -> Res {
        let value = entry.value();
        if value.is_const() {
            ensure(self.has_constant(value), || {
                "entry is not a constant".to_owned()
            })?;
        } else {
            ensure(value < ins, || {
                format!("entry {:04} defined after the snapshot", value.ins_number())
            })?;
        }
        // An `i64` entry is a wide Python int (jit-ir.md §2.1).
        let t = self.ty(value.0);
        ensure(t.is_value() || t == IrType::I64, || {
            format!("entry of type {} cannot be restored", t.name())
        })?;
        if let Some(topslot) = topslot {
            ensure(entry.slot() < u32::from(topslot), || {
                format!("slot {} at or above topslot {topslot}", entry.slot())
            })?;
        }
        if entry.is_sink() {
            ensure(self.buf.op(value).is_sinkable() || crate::opt::bigfuse::output_load(self.buf, value).is_some(), || {
                "SINK entry is not an allocation".to_owned()
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{ArgKind, parse::parse};

    /// Parses `body` after a fixed header and the three fixed constants.
    fn ir(body: &str) -> IrBuf {
        let text = format!(
            "trace 1 start 0\nk K001 none KPRI\nk K002 false KPRI\nk K003 true KPRI\n{body}"
        );
        parse(&text).expect("parses")
    }

    /// The verifier's message for `body`, or `ok`.
    fn check(body: &str) -> String {
        match verify(&ir(body), None) {
            Ok(()) => "ok".to_owned(),
            Err(error) => error.to_string(),
        }
    }

    const PROLOGUE: &str = "k K004 int KINT 1\n0000 ptr BASE #0 #0\n0001 ptr TH\n";

    #[test]
    fn accepts_a_loop() {
        let body = format!(
            "{PROLOGUE}snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > int SLOAD #1 #0x1\n\
0003 > + int ADDOV 0002 K004\n\
0004 > nil LOOP\n\
0005 > int ADDOV 0003 K004\n\
0006 int PHI 0003 0005\n"
        );
        assert_eq!(check(&body), "ok");
    }

    #[test]
    fn function_iref_can_load_but_not_store() {
        let body = format!(
            "{PROLOGUE}snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > func SLOAD #1 #0x1\n\
0003 ptr IREF 0002 #17\n\
0004 val ILOAD 0003\n"
        );
        assert_eq!(check(&body), "ok");
        assert_eq!(
            check(&format!("{body}0005 nil ISTORE 0003 K004\n")),
            "0005: ISTORE needs an obj or ptr base"
        );
        assert_eq!(
            check(&format!("{PROLOGUE}0002 ptr IREF K004 #17\n")),
            "0002: IREF needs an obj"
        );
    }

    #[test]
    fn rejects_bad_ir() {
        let snap = "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n";
        let cases = [
            (
                format!("{PROLOGUE}0002 > int SLOAD #1 #0x1\n"),
                "0002: guard without a snapshot",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int SLOAD #1 #0x1\n"),
                "0002: SLOAD typecheck flag and guard bit differ",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int ADDOV K004 K004\n"),
                "0002: ADDOV needs the guard bit",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int ADD 0003 K004\n0003 nil NOP\n"),
                "0002: operand 0003 is not defined before",
            ),
            (
                format!("{PROLOGUE}{snap}0002 flt ADD K004 K004\n"),
                "0002: ADD int int -> flt",
            ),
            (
                format!("{PROLOGUE}{snap}0002 int PHI K004 K004\n"),
                "0002: PHI without LOOP",
            ),
            (
                format!("{PROLOGUE}{snap}0002 tuple NEWTUPLE #1\n"),
                "0002: NEWTUPLE needs the guard bit",
            ),
            (
                format!(
                    "k K004 i64 KI64 1\n0000 ptr BASE #0 #0\n0001 ptr TH\n{snap}\
0002 > list SLOAD #0 #0x1\n0003 ptr FREF 0002 list.len\n0004 nil FSTORE 0003 K004\n\
0005 > tuple NEWTUPLE #1\n"
                ),
                "0005: 0004 changes state inside the snapshot of allocation 0005",
            ),
            (
                format!("{PROLOGUE}0002 i64 FLOAD 0000 th.pc\n"),
                "0002: thread fields take TH",
            ),
            (
                format!("{PROLOGUE}{snap}0002 > ptr FLOAD 0001 th.pc\n"),
                "0002: th.pc loads as ptr",
            ),
            (
                format!(
                    "{PROLOGUE}snap 0 ins 0002 pc 4 top 1 depth 0 flags 0 count 0 mcofs 0 [ 2:K004 ]\n"
                ),
                "snap 0: slot 2 at or above topslot 1",
            ),
            (
                format!(
                    "{PROLOGUE}snap 0 ins 0002 pc 4 top 9 depth 1 flags 0 count 0 mcofs 0 [ ]\n"
                ),
                "snap 0: depth 1 but 0 frame markers",
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(check(&body), expected, "{body}");
        }
    }

    #[test]
    fn generator_markers() {
        let head = format!(
            "{PROLOGUE}snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > obj SLOAD #1 #0x1\n\
0003 > int SLOAD #2 #0x1\n"
        );
        let snap = |entries: &str| {
            format!(
                "{head}snap 1 ins 0004 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ {entries} ]\n"
            )
        };
        // Image slots after the marker are not bounded by `topslot`; depth does not count it.
        assert_eq!(check(&snap("1:0002 G:0002/9/40 30:0003")), "ok");
        // A generator consumed by another generator's body: nested markers.
        assert_eq!(check(&snap("G:0002/9/40 30:0003 G:0002/12/5 4:0003")), "ok");
        assert_eq!(
            check(&snap("G:0003/9/40")),
            "snap 1: generator marker needs a heap object"
        );
        assert_eq!(
            check(&snap("G:0002/9/40 F2:K004/0/9/0/0")),
            "snap 1: a generator marker must be the innermost"
        );
        assert_eq!(
            check(&snap("30:0003")),
            "snap 1: slot 30 at or above topslot 3"
        );
    }

    #[test]
    fn running_generator_markers() {
        let head = format!(
            "{PROLOGUE}k K006 func KOBJ 0x1000\n\
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > obj SLOAD #1 #0x1\n\
0003 > int SLOAD #2 #0x1\n"
        );
        let snap = |flags: u8, depth: u8, top: u16, entries: &str| {
            format!(
                "{head}snap 1 ins 0004 pc 7 top {top} depth {depth} flags {flags} count 0 \
mcofs 0 [ {entries} ]\n"
            )
        };
        // Generator markers, then a function frame above the innermost body: its entries are
        // value-stack slots below `topslot`; the depth counts both kinds.
        assert_eq!(
            check(&snap(
                4,
                2,
                40,
                "1:0002 G:0002/9/20/3/0 3:0003 F30:K006/0/9/0/1 31:0003"
            )),
            "ok"
        );
        assert_eq!(
            check(&snap(
                4,
                3,
                40,
                "G:0002/9/20/3/2 G:0002/12/5 F30:K006/0/9/0/1 31:0003"
            )),
            "ok"
        );
        assert_eq!(
            check(&snap(0, 1, 40, "G:0002/9/20 F30:K006/0/9/0/1")),
            "snap 1: a generator marker must be the innermost"
        );
        assert_eq!(
            check(&snap(4, 2, 32, "G:0002/9/20 F30:K006/0/9/0/1 35:0003")),
            "snap 1: slot 35 at or above topslot 32"
        );
        assert_eq!(
            check(&snap(4, 2, 40, "F30:K006/0/9/0/1 G:0002/9/20")),
            "snap 1: a running snapshot has its generator markers first"
        );
        // Generator markers alone: a raise in the innermost body; the depth counts them.
        assert_eq!(check(&snap(4, 1, 40, "G:0002/9/20 3:0003")), "ok");
        assert_eq!(
            check(&snap(4, 1, 40, "1:0002 31:0003")),
            "snap 1: a running snapshot needs generator markers"
        );
        assert_eq!(
            check(&snap(4, 0, 40, "G:0002/9/20")),
            "snap 1: depth 0 but 1 frame markers"
        );
        assert_eq!(
            check(&snap(4, 1, 40, "G:0002/9/20 F30:K006/0/9/0/1")),
            "snap 1: depth 1 but 2 frame markers"
        );
    }

    #[test]
    fn frame_slots_are_not_read_from_memory_after_a_gc_point() {
        if !cfg!(debug_assertions) {
            return;
        }
        let head = format!("{PROLOGUE}k K006 func KOBJ 0x1000\n");
        let marker = "F4:K006/0/9/0/0";
        // A virtual frame's slot loaded after an allocation.
        let late = format!(
            "{head}snap 0 ins 0002 pc 4 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > tuple NEWTUPLE #1\n\
0003 > int SLOAD #5 #0x1\n\
snap 1 ins 0004 pc 5 top 9 depth 1 flags 0 count 0 mcofs 0 [ {marker} 5:0003 ]\n"
        );
        assert_eq!(
            check(&late),
            "trace: 0003: SLOAD of frame slot 5 after the GC point 0002"
        );
        // Loaded before it, then left out of a later snapshot.
        let early = |entries: &str| {
            format!(
                "{head}snap 0 ins 0002 pc 4 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > int SLOAD #5 #0x1\n\
snap 1 ins 0003 pc 4 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0003 > tuple NEWTUPLE #1\n\
snap 2 ins 0004 pc 5 top 9 depth 1 flags 0 count 0 mcofs 0 [ {marker} {entries} ]\n"
            )
        };
        assert_eq!(
            check(&early("6:0002")),
            "trace: snap 2: frame slot 5 (SLOAD 0002) left to memory after the GC point 0003"
        );
        assert_eq!(check(&early("5:0002")), "ok");
        // The side head can reuse a future frame's slot to pass a sunk object's input.
        // A genuine seeded argument at that index still needs a snapshot entry.
        let inherited = |flags: u16| {
            format!(
                "{head}0002 int SLOAD #5 #{flags:#x}\n\
snap 0 ins 0003 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0003 > tuple NEWTUPLE #1\n\
snap 1 ins 0004 pc 5 top 9 depth 1 flags 0 count 0 mcofs 0 [ {marker} 6:0002 ]\n"
            )
        };
        assert_eq!(check(&inherited(SLOAD_PARENT | SLOAD_INHERIT)), "ok");
        assert!(check(&inherited(SLOAD_PARENT)).contains("frame slot 5"));
        // Loop-frame slots below every frame's base are not concerned.
        let below = late
            .replace("SLOAD #5", "SLOAD #2")
            .replace("5:0003", "2:0003");
        assert_eq!(check(&below), "ok");
    }

    #[test]
    fn loop_frame_slots_the_collector_clears_are_not_reloaded() {
        if !cfg!(debug_assertions) {
            return;
        }
        // The loop frame's code keeps slots below 3 at pc 4 and below 2 at pc 7.
        let kept = |pc: u32, slot: u32| slot < if pc == 7 { 2 } else { 3 };
        let trace = |late: &str| {
            ir(&format!(
                "{PROLOGUE}snap 0 ins 0002 pc 4 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > int SLOAD #2 #0x1\n\
snap 1 ins 0003 pc 7 top 9 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]\n\
0003 > tuple NEWTUPLE #1\n\
{late}"
            ))
        };
        // Slot 2 before the allocation at pc 7 is fine; after it, the collector may have cleared it.
        assert!(verify_gc_slots(&trace(""), &kept).is_ok());
        let error =
            verify_gc_slots(&trace("0004 > int SLOAD #2 #0x1\n"), &kept).expect_err("cleared");
        assert_eq!(
            error.to_string(),
            "0004: SLOAD of slot 2, which the collection point 0003 (pc 7) does not keep"
        );
        assert!(verify_gc_slots(&trace("0004 > int SLOAD #1 #0x1\n"), &kept).is_ok());
        // A `CALLG` in between redefines slots in memory (its write-back, the instruction it
        // steps): the reload after it reads the fresh value (the false positive of the first
        // version of this rule, every one of the sampled corpus panics).
        let stepped = trace(
            "k K006 u32 K32 9\nsnap 2 ins 0004 pc 9 top 9 depth 0 flags 0 count 0 mcofs 0 [ 2:0002 ]\n\
0004 nil CALLG K006 #0\n\
snap 3 ins 0005 pc 10 top 9 depth 0 flags 1 count 0 mcofs 0 [ ]\n\
0005 > int SLOAD #2 #0x1\n",
        );
        assert!(verify_gc_slots(&stepped, &kept).is_ok());
    }

    #[test]
    fn buffer_pointers_are_not_reused_after_a_resizing_call() {
        if !cfg!(debug_assertions) {
            return;
        }
        let body = |calls: &str| {
            format!(
                "k K004 i64 KI64 0\n0000 ptr BASE #0 #0\n0001 ptr TH\n\
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > list SLOAD #0 #0x1\n\
0003 ptr FLOAD 0002 list.items\n\
0004 ptr AREF 0003 K004\n\
{calls}\
0006 val ALOAD 0004\n"
            )
        };
        assert_eq!(check(&body("0005 nil NOP\n")), "ok");
        assert_eq!(
            check(&body("0005 val CALLS 0002 call:7\n")),
            "trace: 0006: buffer pointer 0004 used after a call that may resize its owner"
        );
    }

    #[test]
    fn buffer_pointers_allow_phi_renewed_but_reject_unrenewed_and_late_uses() {
        if !cfg!(debug_assertions) {
            return;
        }
        let header = "k K004 i64 KI64 0\n0000 ptr BASE #0 #0\n0001 ptr TH\n\
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > dict SLOAD #0 #0x1\n";
        // Pre-roll buffer pointer renewed by a PHI after the body's resizing call, used before it.
        let renewed = format!(
            "{header}\
0003 + ptr FLOAD 0002 dict.entries\n\
0004 > nil LOOP\n\
0005 ptr AREF 0003 K004\n\
0006 val ALOAD 0005\n\
0007 nil CALLS - call:0\n\
0008 ptr FLOAD 0002 dict.entries\n\
0009 ptr PHI 0003 0008\n"
        );
        assert_eq!(check(&renewed), "ok");
        // Unrenewed pre-roll buffer pointer is stale on the next iteration even if used before CALLS.
        let unrenewed = format!(
            "{header}\
0003 ptr FLOAD 0002 dict.entries\n\
0004 > nil LOOP\n\
0005 ptr AREF 0003 K004\n\
0006 val ALOAD 0005\n\
0007 nil CALLS - call:0\n"
        );
        assert_eq!(
            check(&unrenewed),
            "trace: 0005: buffer pointer 0003 used after a call that may resize its owner"
        );
        // Renewed PHI pointer still cannot be used after the body's resizing call.
        let late_use = format!(
            "{header}\
0003 + ptr FLOAD 0002 dict.entries\n\
0004 > nil LOOP\n\
0005 nil CALLS - call:0\n\
0006 ptr AREF 0003 K004\n\
0007 val ALOAD 0006\n\
0008 ptr FLOAD 0002 dict.entries\n\
0009 ptr PHI 0003 0008\n"
        );
        assert_eq!(
            check(&late_use),
            "trace: 0006: buffer pointer 0003 used after a call that may resize its owner"
        );
        // Renewed PHI's back-edge value cannot be followed by a resizing call before the back edge.
        let stale_back = format!(
            "{header}\
0003 + ptr FLOAD 0002 dict.entries\n\
0004 > nil LOOP\n\
0005 ptr AREF 0003 K004\n\
0006 val ALOAD 0005\n\
0007 ptr FLOAD 0002 dict.entries\n\
0008 nil CALLS - call:0\n\
0009 ptr PHI 0003 0007\n"
        );
        assert_eq!(
            check(&stale_back),
            "trace: 0009: buffer pointer 0007 used after a call that may resize its owner"
        );
        // An unrenewed derived AREF stays stale across iterations even if its base has a PHI.
        let unrenewed_derived = format!(
            "{header}\
0003 + ptr FLOAD 0002 dict.entries\n\
0004 ptr AREF 0003 K004\n\
0005 > nil LOOP\n\
0006 val ALOAD 0004\n\
0007 nil CALLS - call:0\n\
0008 ptr FLOAD 0002 dict.entries\n\
0009 ptr PHI 0003 0008\n"
        );
        assert_eq!(
            check(&unrenewed_derived),
            "trace: 0006: buffer pointer 0004 used after a call that may resize its owner"
        );
    }

    #[test]
    fn buffer_pointers_honour_confined_store_effects() {
        if !cfg!(debug_assertions) {
            return;
        }
        let call = |name, effects| CallInfo {
            name,
            addr: 0,
            args: &[ArgKind::Thread],
            ret: IrType::NIL,
            effects,
            result: crate::ir::RetAbi::Exact,
        };
        let calls = [
            call("store_list", Effects::STORE.with(Effects::STORE_LIST)),
            call("store_dict", Effects::STORE.with(Effects::STORE_DICT)),
            call("store_iter", Effects::STORE.with(Effects::STORE_ITER)),
            call("store_any", Effects::STORE),
            call("store_py", Effects::STORE.with(Effects::STORE_LIST).with(Effects::PYTHON)),
        ];
        let trace = |ty: &str, field: &str, id: usize| {
            ir(&format!(
                "k K004 i64 KI64 0\n0000 ptr BASE #0 #0\n0001 ptr TH\n\
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
0002 > {ty} SLOAD #0 #0x1\n\
0003 ptr FLOAD 0002 {field}\n\
0004 nil CALLS - call:{id}\n\
0005 ptr AREF 0003 K004\n\
0006 val ALOAD 0005\n"
            ))
        };
        assert_eq!(verify(&trace("dict", "dict.entries", 0), Some(&calls)), Ok(()));
        assert_eq!(verify(&trace("dict", "dict.entries", 2), Some(&calls)), Ok(()));
        assert!(verify(&trace("dict", "dict.entries", 1), Some(&calls)).is_err());
        assert!(verify(&trace("dict", "dict.entries", 3), Some(&calls)).is_err());
        assert!(verify(&trace("dict", "dict.entries", 4), Some(&calls)).is_err());
        assert_eq!(verify(&trace("dict", "dict.table", 0), Some(&calls)), Ok(()));
        assert!(verify(&trace("dict", "dict.table", 1), Some(&calls)).is_err());
        assert!(verify(&trace("dict", "dict.table", 3), Some(&calls)).is_err());
        assert_eq!(verify(&trace("list", "list.items", 1), Some(&calls)), Ok(()));
        assert_eq!(verify(&trace("list", "list.items", 2), Some(&calls)), Ok(()));
        assert!(verify(&trace("list", "list.items", 0), Some(&calls)).is_err());
        assert!(verify(&trace("list", "list.items", 3), Some(&calls)).is_err());
        assert!(verify(&trace("list", "list.items", 4), Some(&calls)).is_err());
    }

    #[test]
    fn checks_constants() {
        let mut buf = IrBuf::new(1, 0, 0, 0);
        buf.kint(abi::Value::INT_MAX + 1).expect("room");
        let error = verify(&buf, None).expect_err("out of range");
        assert!(error.to_string().contains("KINT"));
    }

    #[test]
    fn constant_references_must_name_headers_not_payloads() {
        for count in [1, 130] {
            let mut buf = IrBuf::new(1, 0, 0, 0);
            let mut k = IrRef::NONE;
            for value in 0..count {
                k = buf.kint(value).unwrap();
            }
            let use_ = buf.emit(IrOp::USE, IrType::NIL, k.0, 0).unwrap();
            assert_eq!(verify(&buf, None), Ok(()));
            buf.ins_mut(use_).unwrap().op1 = k.0 - 1;
            assert!(verify(&buf, None).unwrap_err().message.contains("not a constant"));
        }
    }

    #[test]
    fn checks_calls_against_the_table() {
        let calls = [CallInfo {
            name: "raise_one",
            addr: 0,
            args: &[ArgKind::Thread, ArgKind::Val],
            ret: IrType::VAL,
            effects: Effects::RAISE,
            result: crate::ir::RetAbi::Exact,
        }];
        let snap = "snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n";
        let good = ir(&format!(
            "{PROLOGUE}{snap}0002 val SLOAD #0 #0x0\n0003 val CALLN 0002 call:0\n\
snap 1 ins 0004 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n0004 > nil ERRCHK 0003\n"
        ));
        assert_eq!(verify(&good, Some(&calls)), Ok(()));
        let missing = ir(&format!(
            "{PROLOGUE}{snap}0002 val SLOAD #0 #0x0\n0003 val CALLN 0002 call:0\n"
        ));
        let error = verify(&missing, Some(&calls)).expect_err("no ERRCHK");
        assert!(error.to_string().contains("ERRCHK must follow"));
        let wrong_op = ir(&format!("{PROLOGUE}{snap}0002 val CALLS - call:0\n"));
        assert!(verify(&wrong_op, Some(&calls)).is_err());
    }
}
