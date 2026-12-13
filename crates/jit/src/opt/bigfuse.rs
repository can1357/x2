//! Fused big-int regions (jit-ir.md §2.1 "Fused big-int regions").
//!
//! [`fuse`] runs on a complete recording: it finds runs of exact-int `&`, `|`, `^`, `+`, `-`
//! and constant `<<` helper calls (`bigint::INT_*`) separated only by instructions without
//! effects, and replaces each run of two or more by one `INT_FUSEDn` call that walks the
//! limbs once ([`objects::int::fused`]). Only the values used after the run (by code or by a
//! later snapshot) come back, through volatile `XLOAD`s of the call's result block; the
//! others are never materialised. The run's snapshots replay from its first operation, so
//! a failing call (an operand that is not an exact int, an allocation observer, an
//! allocation error) or guard inside the run resumes the interpreter before it, with nothing
//! done.
//!
//! [`donate`] runs after the loop optimisation: when the loop body's copy of a region hands
//! back a value whose previous iteration's value is dead from the copy on, the copy may
//! write the new value into the old one's storage.

use std::rc::Rc;

use objects::int::fused::{self, MAX_INPUTS, MAX_NODES, MAX_OUTPUTS, MAX_VALUES, Op, Shape, Src};

use crate::helpers::bigint::{self, FusedSite};
use crate::ir::ops::{XLOAD_VALUE, XLOAD_VOLATILE};
use crate::ir::{IrBuf, IrIns, IrOp, IrRef, IrType, OpClass, Operand, REF_BIAS};

/// Outside loops, the width (bits) one of a run's operations must have seen.
const MIN_BITS: u64 = 1024;

/// One recorded operation: the call and its `ERRCHK` (and, for a Python int, its `UNBOUND`
/// guard) at consecutive refs, and its argument pairs: `CARG a b` (right before it, or
/// shared with an earlier call), for a JavaScript `BigInt` operator wrapped in `CARG _ op`.
#[derive(Clone, Copy)]
struct Recorded {
    args: IrRef,
    /// The inner pair of a JavaScript operator's `CARG (CARG a b) op`.
    inner: Option<IrRef>,
    call: IrRef,
    /// Its last instruction: the guard (Python) or the check (JavaScript).
    last: IrRef,
    js: bool,
    op: Op,
    a: IrRef,
    b: IrRef,
    shift: u8,
}

impl Recorded {
    const fn call(&self) -> IrRef {
        self.call
    }
    const fn guard(&self) -> IrRef {
        self.last
    }
    /// The call, its check and its guard.
    fn parts(&self) -> core::ops::RangeInclusive<u16> {
        self.call.0..=self.last.0
    }
}

fn is_unbound_guard(buf: &IrBuf, guard: IrRef, call: IrRef) -> bool {
    let ins = buf.ins(guard);
    ins.op() == IrOp::NE
        && ins.t.is_guard()
        && [(ins.ref1(), ins.ref2()), (ins.ref2(), ins.ref1())]
            .into_iter()
            .any(|(a, b)| a == call && buf.const_bits(b) == Some(abi::Value::UNBOUND.to_bits()))
}

/// The immediate int a constant ref holds.
fn small_int(buf: &IrBuf, r: IrRef) -> Option<i64> {
    if !r.is_const() {
        return None;
    }
    let value = abi::Value::from_bits(buf.const_bits(r)?);
    value.is_int().then(|| value.as_int())
}

/// The value of a constant JavaScript `BigInt` within `i64`.
fn small_js(buf: &IrBuf, r: IrRef) -> Option<i64> {
    if !r.is_const() {
        return None;
    }
    let object = objects::int::js_object(abi::Value::from_bits(buf.const_bits(r)?))?;
    i64::try_from(object.inline()?).ok()
}

/// `CARG a b` with two plain operands.
fn pair(buf: &IrBuf, args: IrRef) -> Option<(IrRef, IrRef)> {
    if args.is_const() || buf.op(args) != IrOp::CARG {
        return None;
    }
    let ins = buf.ins(args);
    let (a, b) = (ins.ref1(), ins.ref2());
    (a.is_const() || buf.op(a) != IrOp::CARG).then_some((a, b))
}

/// The operation recorded with its call at `call`.
fn recorded(buf: &IrBuf, call: IrRef) -> Option<Recorded> {
    if call.0 + 1 >= buf.nins().0 {
        return None;
    }
    let ins = buf.ins(call);
    if ins.op() != IrOp::CALLA {
        return None;
    }
    let id = ins.op2;
    let python = [
        (bigint::INT_AND, Op::And),
        (bigint::INT_OR, Op::Or),
        (bigint::INT_XOR, Op::Xor),
        (bigint::INT_ADD, Op::Add),
        (bigint::INT_SUB, Op::Sub),
        (bigint::INT_LSHIFT, Op::Shl),
    ];
    let (js, op, args, inner) = if let Some(&(_, op)) = python.iter().find(|(c, _)| c.0 == id) {
        (false, op, ins.ref1(), None)
    } else if id == bigint::ADD.0 || id == bigint::SUB.0 {
        (true, if id == bigint::ADD.0 { Op::Add } else { Op::Sub }, ins.ref1(), None)
    } else if id == crate::helpers::JS_BIGINT_BINARY.0 {
        // `CARG (CARG a b) op`, `op` indexing `BinOp::ALL`.
        let outer = ins.ref1();
        if outer.is_const() || buf.op(outer) != IrOp::CARG {
            return None;
        }
        let index = buf.const_raw(buf.ins(outer).ref2())?;
        let op = match objects::BinOp::ALL.get(usize::try_from(index).ok()?)? {
            objects::BinOp::And => Op::And,
            objects::BinOp::Or => Op::Or,
            objects::BinOp::Xor => Op::Xor,
            objects::BinOp::LShift => Op::Shl,
            _ => return None,
        };
        (true, op, outer, Some(buf.ins(outer).ref1()))
    } else {
        return None;
    };
    let (a, b) = pair(buf, inner.unwrap_or(args))?;
    let err = buf.ins(IrRef(call.0 + 1));
    if err.op() != IrOp::ERRCHK || err.ref1() != call {
        return None;
    }
    let last = if js {
        IrRef(call.0 + 1)
    } else {
        let guard = IrRef(call.0 + 2);
        if guard.0 >= buf.nins().0 || !is_unbound_guard(buf, guard, call) {
            return None;
        }
        guard
    };
    let shift = if op == Op::Shl {
        // A count beyond one limb (or none at all) is left to the operator.
        let count = if js { small_js(buf, b)? } else { small_int(buf, b)? };
        u8::try_from(count).ok().filter(|k| (1..64).contains(k))?
    } else {
        0
    };
    Some(Recorded { args, inner, call, last, js, op, a, b, shift })
}

/// Whether an instruction may sit inside a region: no effect, so the interpreter may run
/// everything from the region's first snapshot again.
fn pure(ins: IrIns) -> bool {
    let op = ins.op();
    match op.info().class {
        OpClass::Guard => !matches!(op, IrOp::ERRCHK | IrOp::POLL),
        OpClass::Pure | OpClass::Addr | OpClass::Load => true,
        OpClass::Struct => op == IrOp::NOP,
        _ => false,
    }
}

fn operands(ins: IrIns) -> impl Iterator<Item = IrRef> {
    let info = ins.op().info();
    [(info.op1, ins.op1), (info.op2, ins.op2)]
        .into_iter()
        .filter(|&(mode, r)| mode == Operand::Ref && r >= REF_BIAS)
        .map(|(_, r)| IrRef(r))
}

/// A run being collected.
#[derive(Default)]
struct Region {
    ops: Vec<Recorded>,
    /// Runtime operands, in order of first use.
    values: Vec<IrRef>,
    consts: Vec<i64>,
}

impl Region {
    fn node_of(&self, r: IrRef) -> Option<u8> {
        self.ops.iter().position(|op| op.call() == r).map(|n| n as u8)
    }

    /// The source for operand `r`, adding it to the inputs (`None` when over the limits).
    fn source(&mut self, buf: &IrBuf, r: IrRef) -> Option<Src> {
        if let Some(n) = self.node_of(r) {
            return Some(Src::Node(n));
        }
        if let Some(k) = small_int(buf, r) {
            let at = match self.consts.iter().position(|&c| c == k) {
                Some(at) => at,
                None => {
                    self.consts.push(k);
                    self.consts.len() - 1
                }
            };
            // Constants follow the operands; renumbered when the region is closed.
            return Some(Src::Input((MAX_INPUTS + at) as u8));
        }
        let at = match self.values.iter().position(|&v| v == r) {
            Some(at) => at,
            None => {
                self.values.push(r);
                self.values.len() - 1
            }
        };
        Some(Src::Input(at as u8))
    }

    /// Adds `op` unless that breaks a limit (then the region is unchanged).
    fn add(&mut self, buf: &IrBuf, op: Recorded) -> bool {
        if self.ops.len() >= MAX_NODES || self.ops.first().is_some_and(|first| first.js != op.js) {
            return false;
        }
        let (values, consts) = (self.values.len(), self.consts.len());
        let ok = self.source(buf, op.a).is_some()
            && (op.op == Op::Shl || self.source(buf, op.b).is_some())
            && self.values.len() <= MAX_VALUES
            && self.values.len() + self.consts.len() <= MAX_INPUTS;
        if !ok {
            self.values.truncate(values);
            self.consts.truncate(consts);
            return false;
        }
        self.ops.push(op);
        true
    }
}

/// A region ready to rewrite.
struct Plan {
    ops: Vec<Recorded>,
    /// Every instruction the call replaces.
    drop: Vec<IrRef>,
    values: Vec<IrRef>,
    /// Taken by the rewrite.
    compiled: Option<fused::Compiled>,
    /// The call ref of each output, in output order.
    outputs: Vec<IrRef>,
    snapshots: (u32, u32),
}

struct Uses {
    /// Code users of each instruction.
    users: Vec<Vec<IrRef>>,
    /// The last snapshot naming each instruction.
    last_snapshot: Vec<Option<u32>>,
}

impl Uses {
    fn of(buf: &IrBuf) -> Self {
        let n = usize::from(buf.nins().0 - REF_BIAS);
        let mut users = vec![Vec::new(); n];
        let mut last_snapshot = vec![None; n];
        for at in buf.inst_refs() {
            for r in operands(buf.ins(at)) {
                if let Some(list) = users.get_mut(usize::from(r.0 - REF_BIAS)) {
                    list.push(at);
                }
            }
        }
        for s in 0..buf.snaps().len() as u32 {
            for (_, e) in crate::ir::snap::records(buf.snap_entries(s)) {
                if let Some(i) = e.value().0.checked_sub(REF_BIAS)
                    && let Some(slot) = last_snapshot.get_mut(usize::from(i))
                {
                    *slot = Some(s);
                }
            }
        }
        Self { users, last_snapshot }
    }
}

fn plan(buf: &IrBuf, uses: &Uses, region: Region, wide: &dyn Fn(IrRef) -> bool) -> Option<Plan> {
    let Region { ops, values, consts } = region;
    if ops.len() < 2 || bigint::int_fused(values.len()).is_none() || !ops.iter().any(|op| wide(op.call())) {
        return None;
    }
    let first = ops[0];
    let last = *ops.last()?;
    let start = buf.snapshot_at(first.call())?;
    let end = buf.snapshot_at(last.guard())?;
    let snaps = buf.snaps();
    if snaps[start as usize..=end as usize].iter().any(|s| s.flags != 0) {
        return None;
    }
    // Nothing from the first snapshot's start to the region may have an effect: an exit
    // runs it again.
    let mut at = snaps[start as usize].ins;
    while at < first.call() {
        if !pure(buf.ins(at)) {
            return None;
        }
        at = IrRef(at.0 + 1);
    }
    let region_end = last.guard();
    let is_call = |r: IrRef| ops.iter().any(|op| op.call() == r);
    // An argument pair goes with the calls when only they read it.
    let mut drop: Vec<IrRef> = ops.iter().flat_map(|op| op.parts().map(IrRef)).collect();
    for op in &ops {
        if !drop.contains(&op.args)
            && uses.users[usize::from(op.args.0 - REF_BIAS)].iter().all(|&u| is_call(u))
        {
            drop.push(op.args);
            // A JavaScript operator's inner pair, when only the dropped outer one reads it.
            if let Some(inner) = op.inner
                && !drop.contains(&inner)
                && uses.users[usize::from(inner.0 - REF_BIAS)].iter().all(|&u| drop.contains(&u))
            {
                drop.push(inner);
            }
        }
    }
    let inside = |r: IrRef| drop.contains(&r);
    let mut outputs = Vec::new();
    for op in &ops {
        let call = op.call();
        let index = usize::from(call.0 - REF_BIAS);
        let external = uses.users[index].iter().any(|&user| !inside(user));
        let later_snapshot = uses.last_snapshot[index].is_some_and(|s| s > end);
        if external || later_snapshot {
            // Only code after the region can read it.
            if uses.users[index].iter().any(|&user| !inside(user) && user <= region_end) {
                return None;
            }
            outputs.push(call);
        }
    }
    if outputs.is_empty() || outputs.len() > MAX_OUTPUTS {
        return None;
    }
    let named = |r: IrRef| ops.iter().any(|op| op.call() == r);
    if buf.range_bounds().iter().any(|b| {
        named(b.iterator) || named(b.len) || named(b.current) || b.members.iter().any(|&m| named(m))
    }) || buf.counter_bounds().iter().any(|b| named(b.carried) || named(b.guard))
    {
        return None;
    }
    let nvalues = values.len();
    let renumber = |src: Src| match src {
        Src::Input(k) if usize::from(k) >= MAX_INPUTS => Src::Input((usize::from(k) - MAX_INPUTS + nvalues) as u8),
        other => other,
    };
    let mut probe = Region::default();
    let mut nodes = Vec::with_capacity(ops.len());
    for op in &ops {
        let a = renumber(probe.source(buf, op.a)?);
        let b = if op.op == Op::Shl { a } else { renumber(probe.source(buf, op.b)?) };
        probe.ops.push(*op);
        nodes.push(fused::Node { op: op.op, a, b, shift: op.shift });
    }
    debug_assert!(probe.values == values && probe.consts == consts);
    let shape = Shape {
        values: nvalues as u8,
        consts,
        nodes,
        outputs: outputs.iter().map(|&o| probe.node_of(o).unwrap_or(0)).collect(),
    };
    // Checked here, before anything changes.
    let compiled = Some(fused::Compiled::new(shape, ops[0].js)?);
    Some(Plan { ops, drop, values, compiled, outputs, snapshots: (start, end) })
}

/// Replaces the fusable runs of big-int operations (see the module comment). Called on a
/// complete recording, before the existing pairwise big-int fusions, DCE and the loop
/// optimisation.
///
/// `widths` holds the widest value (bits) each operator call saw while recording. A trace
/// that closes as a loop (`looping`) fuses any run: the loop body's copy reuses its outputs'
/// storage. Elsewhere a run runs once per entry with fresh outputs and pays off only on wide
/// values: one of its operations must have seen [`MIN_BITS`].
///
/// Returns the old-to-new ref map when the buffer was renumbered; a dropped instruction maps
/// to `IrRef(REF_BIAS)`, a region's output to the load of its value.
pub(crate) fn fuse(buf: &mut IrBuf, widths: &[(IrRef, u64)], looping: bool) -> Option<Vec<IrRef>> {
    let wide = |call: IrRef| looping || widths.iter().any(|&(r, bits)| r == call && bits >= MIN_BITS);
    let mut any = false;
    let mut at = IrRef::FIRST;
    while at < buf.nins() {
        if recorded(buf, at).is_some() {
            any = true;
            break;
        }
        at = IrRef(at.0 + 1);
    }
    if !any {
        return None;
    }
    let uses = Uses::of(buf);
    let mut plans: Vec<Plan> = Vec::new();
    let mut region = Region::default();
    let close = |region: &mut Region, plans: &mut Vec<Plan>| {
        if let Some(p) = plan(buf, &uses, core::mem::take(region), &wide)
            && plans.last().is_none_or(|q| p.snapshots.0 > q.snapshots.1)
        {
            plans.push(p);
        }
    };
    let mut at = IrRef::FIRST;
    while at < buf.nins() {
        if let Some(op) = recorded(buf, at) {
            if !region.add(buf, op) {
                close(&mut region, &mut plans);
                if !region.add(buf, op) {
                    close(&mut region, &mut plans);
                }
            }
            at = IrRef(op.last.0 + 1);
            continue;
        }
        // A snapshot with flags (a branch, a pure run) cannot be replayed from earlier.
        if buf.snapshot_at(at).is_some_and(|n| buf.snaps()[n as usize].ins == at && buf.snaps()[n as usize].flags != 0) {
            close(&mut region, &mut plans);
        }
        let ins = buf.ins(at);
        // The argument pairs of the next operation belong to it.
        if ins.op() == IrOp::CARG
            && (recorded(buf, IrRef(at.0 + 1)).is_some_and(|op| op.args == at)
                || recorded(buf, IrRef(at.0 + 2)).is_some_and(|op| op.inner == Some(at)))
        {
            at = IrRef(at.0 + 1);
            continue;
        }
        if !pure(ins) || operands(ins).any(|r| region.node_of(r).is_some()) {
            close(&mut region, &mut plans);
        }
        at = IrRef(at.0 + 1);
    }
    close(&mut region, &mut plans);
    if plans.is_empty() {
        return None;
    }
    rewrite(buf, plans)
}

fn rewrite(buf: &mut IrBuf, plans: Vec<Plan>) -> Option<Vec<IrRef>> {
    let null = buf.kptr(0).ok()?;
    let mut sites = Vec::with_capacity(plans.len());
    let mut offsets = Vec::new();
    let mut plans = plans;
    for plan in &mut plans {
        let site = Rc::new(FusedSite::new(plan.compiled.take()?));
        let address = buf.kptr(Rc::as_ptr(&site) as u64).ok()?;
        for o in 1..plan.outputs.len() {
            offsets.push((o, buf.ki64(8 * o as i64).ok()?));
        }
        sites.push((site, address));
    }
    let offset = |o: usize| offsets.iter().find(|&&(at, _)| at == o).map(|&(_, k)| k);
    let ranges: Vec<(u32, u32)> = plans.iter().map(|p| p.snapshots).collect();
    buf.replay_snapshot_ranges(&ranges).ok()?;

    let old = usize::from(buf.nins().0 - REF_BIAS);
    let mut insts = Vec::with_capacity(old + 16 * plans.len());
    let mut map = vec![IrRef(REF_BIAS); old];
    // `start_of[i]`: where old instruction `i`'s replacement starts (the next one's, when
    // it was dropped): the new start of a snapshot that started there.
    let mut start_of = vec![0_u16; old + 1];
    // The region each dropped instruction belongs to, and each region's last guard.
    let mut owner = vec![usize::MAX; old];
    for (index, plan) in plans.iter().enumerate() {
        for &r in &plan.drop {
            owner[usize::from(r.0 - REF_BIAS)] = index;
        }
    }
    let next_ref = |insts: &Vec<IrIns>| IrRef(REF_BIAS + insts.len() as u16);
    for i in 0..old {
        start_of[i] = next_ref(&insts).0;
        let r = IrRef(REF_BIAS + i as u16);
        let index = owner[i];
        if index != usize::MAX {
            let plan = &plans[index];
            if r != plan.ops.last()?.guard() {
                continue;
            }
            // The region's call, at its last guard.
            // The site goes last: the pair naming it feeds only this call, never one the loop
            // copy shares with the pre-roll (the donation pass retags it).
            let address = sites[index].1;
            let mut chain = remap(&map, plan.values[0]).0;
            for &value in plan.values[1..].iter().chain([&address]) {
                let link = next_ref(&insts);
                let value = if value == address { value } else { remap(&map, value) };
                insts.push(IrIns::new(IrOp::CARG, IrType::NIL, chain, value.0));
                chain = link.0;
            }
            let id = bigint::int_fused(plan.values.len())?;
            let call = next_ref(&insts);
            insts.push(IrIns::new(IrOp::CALLA, IrType::PTR, chain, id.0));
            insts.push(IrIns::new(IrOp::NE, IrType::NIL.guarded(), call.0, null.0));
            for (o, &output) in plan.outputs.iter().enumerate() {
                let addr = if o == 0 {
                    call
                } else {
                    let a = next_ref(&insts);
                    insts.push(IrIns::new(IrOp::ADD, IrType::PTR, call.0, offset(o)?.0));
                    a
                };
                let value = next_ref(&insts);
                insts.push(IrIns::new(IrOp::XLOAD, IrType::VAL, addr.0, XLOAD_VALUE | XLOAD_VOLATILE | 3));
                map[usize::from(output.0 - REF_BIAS)] = value;
            }
            continue;
        }
        let mut ins = buf.ins(r);
        let info = ins.op().info();
        if info.op1 == Operand::Ref && ins.op1 >= REF_BIAS {
            ins.op1 = remap(&map, IrRef(ins.op1)).0;
        }
        if info.op2 == Operand::Ref && ins.op2 >= REF_BIAS {
            ins.op2 = remap(&map, IrRef(ins.op2)).0;
        }
        map[i] = next_ref(&insts);
        insts.push(ins);
    }
    start_of[old] = next_ref(&insts).0;
    let starts: Vec<IrRef> = buf
        .snaps()
        .iter()
        .map(|s| IrRef(start_of[usize::from(s.ins.0.saturating_sub(REF_BIAS)).min(old)]))
        .collect();
    buf.reorder(insts, &map).ok()?;
    for (n, start) in starts.into_iter().enumerate() {
        buf.snap_mut(n as u32)?.ins = start;
    }
    buf.fused_sites.extend(sites.into_iter().map(|(site, _)| crate::ir::FusedSiteRef(site)));
    Some(map)
}

/// A fused call: its site constant's ref and address, its value arguments, its guard and
/// the `XLOAD` of each output (`None` when DCE dropped it).
struct Call {
    call: IrRef,
    root: IrRef,
    site: u64,
    /// The `CARG` pairs of the argument chain, `root` first.
    cargs: Vec<IrRef>,
    guard: IrRef,
    outputs: [Option<IrRef>; MAX_OUTPUTS],
}

fn fused_call(buf: &IrBuf, call: IrRef) -> Option<Call> {
    let ins = buf.ins(call);
    if ins.op() != IrOp::CALLA || !bigint::is_int_fused(ins.op2) {
        return None;
    }
    // `CARG(...CARG(v0, v1)..., site)`.
    let root = ins.ref1();
    if root.is_const() || buf.op(root) != IrOp::CARG {
        return None;
    }
    let site = buf.const_raw(buf.ins(root).ref2())?;
    let mut cargs = vec![root];
    let mut link = buf.ins(root).ref1();
    while !link.is_const() && buf.op(link) == IrOp::CARG {
        cargs.push(link);
        link = buf.ins(link).ref1();
    }
    let guard = IrRef(call.0 + 1);
    let g = buf.ins(guard);
    if g.op() != IrOp::NE || g.ref1() != call {
        return None;
    }
    let mut outputs = [None; MAX_OUTPUTS];
    let mut at = IrRef(guard.0 + 1);
    while at < buf.nins() {
        let x = buf.ins(at);
        let (base, offset) = match x.op() {
            IrOp::XLOAD => (x.ref1(), 0),
            IrOp::ADD if x.ref1() == call && x.t.base() == IrType::PTR => {
                let load = IrRef(at.0 + 1);
                if load >= buf.nins() || buf.op(load) != IrOp::XLOAD || buf.ins(load).ref1() != at {
                    break;
                }
                let Some(k) = buf.const_raw(x.ref2()) else { break };
                at = load;
                (call, k as usize)
            }
            IrOp::NOP => {
                at = IrRef(at.0 + 1);
                continue;
            }
            _ => break,
        };
        if base != call || offset % 8 != 0 || offset / 8 >= MAX_OUTPUTS {
            break;
        }
        outputs[offset / 8] = Some(at);
        at = IrRef(at.0 + 1);
    }
    Some(Call { call, root, site, cargs, guard, outputs })
}

/// Whether `u`, reading a value, keeps nothing of it from `before` on: one of `readers`, or
/// a guard, load, address or pure operation (no call, no call argument) before `before`
/// whose users (`depth` levels deep) do the same.
fn inspects(buf: &IrBuf, uses: &Uses, readers: &[IrRef], before: IrRef, u: IrRef, depth: u8) -> bool {
    if readers.contains(&u) {
        return true;
    }
    let op = buf.op(u);
    let plain = matches!(op.info().class, OpClass::Guard | OpClass::Load | OpClass::Addr | OpClass::Pure)
        && !op.is_call()
        && op != IrOp::CARG;
    plain
        && u < before
        && depth > 0
        && uses.users[usize::from(u.0 - REF_BIAS)]
            .iter()
            .all(|&v| inspects(buf, uses, readers, before, v, depth - 1))
}

/// Lets the loop body's copy of each fused region write an output into the storage of the
/// same output's previous value when that value is dead from the copy on (see
/// [`FusedSite`]). Runs after the loop optimisation and pairing, before sinking.
///
/// For output `o` of a region whose pre-roll copy `F` hands back `p` and whose body copy
/// `F'` hands back `b`, joined by `PHI p b`: `b` is read by nothing but that `PHI`; `p` by
/// nothing but that `PHI`, `F'`'s own argument chain, for JavaScript the chains of the
/// body's regions before `F'`, and inspections before `F'` that keep nothing
/// ([`inspects`]); every other use (a store helper's argument, another `PHI`) is an escape.
/// No exit after `F'`'s guard restores `p`. The site reports `p` to the collector, so it
/// stays allocated though the trace may hold it no longer. Then each body iteration's
/// `p` is the value the region's previous run handed back, which nothing can reach any
/// more once `F'` starts. That needs the region to run once per iteration and nothing but
/// the trace to run it between iterations: one copy on each side of `LOOP`, and no
/// instruction that runs guest code (another thread or a re-entry could run the trace).
pub(crate) fn donate(buf: &mut IrBuf) {
    if buf.fused_sites.is_empty() {
        return;
    }
    let lp = buf.chain(IrOp::LOOP);
    if lp < IrRef::FIRST {
        return;
    }
    let mut pre = Vec::new();
    let mut body = Vec::new();
    for at in buf.inst_refs() {
        let ins = buf.ins(at);
        let guest = match ins.op() {
            IrOp::CALLG => true,
            IrOp::CALLN | IrOp::CALLL | IrOp::CALLA | IrOp::CALLS => crate::helpers::info(crate::ir::CallId(ins.op2))
                .effects
                .contains(crate::ir::Effects::PYTHON),
            _ => false,
        };
        if guest {
            return;
        }
        if let Some(call) = fused_call(buf, at) {
            if at < lp { pre.push(call) } else { body.push(call) }
        }
    }
    let uses = Uses::of(buf);
    let users = |r: IrRef| &uses.users[usize::from(r.0 - REF_BIAS)];
    // Each pair of a call's argument chain feeds only the next one (the root the call).
    let private_chain = |c: &Call| {
        c.cargs.iter().enumerate().all(|(i, &carg)| {
            let next = if i == 0 { c.call } else { c.cargs[i - 1] };
            users(carg).iter().all(|&u| u == next)
        })
    };
    let js = |site: u64| {
        buf.fused_sites
            .iter()
            .any(|s| std::rc::Rc::as_ptr(&s.0) as u64 == site && s.0.compiled.js)
    };
    let mut changes = Vec::new();
    for f2 in &body {
        let same: Vec<&Call> = pre.iter().filter(|c| c.site == f2.site).collect();
        if same.len() != 1 || body.iter().filter(|c| c.site == f2.site).count() != 1 || f2.root <= lp {
            continue;
        }
        let f1 = same[0];
        if !private_chain(f2) {
            continue;
        }
        // The pairs that may read `p`: the copy's own chain and, for JavaScript, the chains
        // of the body's other regions that run before it. A JavaScript run never hands an
        // operand back (no per-operation fallback; the i128 path never sees a slot-sized
        // value), so nothing they produce can be `p`; a Python run's kernels may (`x & x`).
        let mut readers: Vec<IrRef> = f2.cargs.clone();
        if js(f2.site) {
            for c in &body {
                if c.call < f2.call && js(c.site) && private_chain(c) {
                    readers.extend_from_slice(&c.cargs);
                }
            }
        }
        // ... or an inspection that runs before the copy and keeps nothing: a guard, load,
        // address or pure operation (a JavaScript loop re-checks its carried BigInts'
        // types) whose results only such readers use.
        let reads = |u: IrRef| inspects(buf, &uses, &readers, f2.call, u, 4);
        let snaps = buf.snaps();
        let mut mask = 0_u8;
        for o in 0..MAX_OUTPUTS {
            let (Some(p), Some(b)) = (f1.outputs[o], f2.outputs[o]) else { continue };
            // Whitelist: `PHI(p, b)` and the copy's own argument chain read `p` and `b`;
            // anything else (a store helper's argument, another PHI, any instruction) is an
            // escape.
            let own_phi = |u: IrRef| buf.op(u) == IrOp::PHI && buf.ins(u).ref1() == p && buf.ins(u).ref2() == b;
            if !users(b).iter().any(|&u| own_phi(u))
                || !users(b).iter().all(|&u| own_phi(u))
                || !users(p).iter().all(|&u| own_phi(u) || reads(u))
            {
                continue;
            }
            // No exit after the guard restores `p`.
            let restores = |n: usize| buf.snap_values(n as u32).any(|e| e.value() == p);
            let exits_after = (0..snaps.len()).filter(|&n| restores(n)).any(|n| {
                let from = snaps[n].ins.max(IrRef(f2.guard.0 + 1));
                let to = snaps.get(n + 1).map_or(buf.nins(), |s| s.ins);
                (from.0..to.0).any(|r| buf.ins(IrRef(r)).t.is_guard())
            });
            // (`p` stays allocated without the trace holding it: the site reports it to the
            // collector, `FusedSite::report`.)
            if exits_after {
                continue;
            }
            mask |= 1 << o;
        }
        if mask != 0 {
            changes.push((f2.root, f2.site, mask));
        }
    }
    for (root, site, mask) in changes {
        let Some(entry) = buf.fused_sites.iter().find(|s| std::rc::Rc::as_ptr(&s.0) as u64 == site) else {
            continue;
        };
        entry.0.donate.set(mask);
        let Ok(tagged) = buf.kptr(site | 1) else { continue };
        if let Some(carg) = buf.ins_mut(root) {
            carg.op2 = tagged.0;
        }
    }
}

fn remap(map: &[IrRef], r: IrRef) -> IrRef {
    match r.0.checked_sub(REF_BIAS) {
        Some(i) if usize::from(i) < map.len() => map[usize::from(i)],
        _ => r,
    }
}
