//! A product consumed only by `% m` whose only use is `r < 0 ? m+r : r`.
//! Inlining a JS function can put its callee, closure and property guards between
//! these operators. Keep the guards, but replay them from the product, so neither
//! the product nor the signed remainder needs a heap box (including in snapshots).

use crate::helpers::bigint;
use crate::ir::{CallId, IrBuf, IrIns, IrOp, IrRef, IrType, Operand, REF_BIAS};

#[derive(Clone, Copy, Default)]
struct Uses {
    code: u8,
    last_snapshot: u32,
}

struct Group {
    product: IrRef,
    factors: [IrRef; 2],
    remainder: IrRef,
    adjust: IrRef,
    // Inclusive snapshot numbers, including the source of the replay state.
    snapshots: (u32, u32),
}

fn call(buf: &IrBuf, r: IrRef, id: CallId) -> bool {
    let ins = buf.ins(r);
    ins.op() == IrOp::CALLA && ins.op2 == id.0
}

fn pair(buf: &IrBuf, r: IrRef) -> Option<[IrRef; 2]> {
    let args = buf.ins(r);
    (args.op() == IrOp::CARG).then(|| [args.ref1(), args.ref2()])
}

fn next(r: IrRef) -> IrRef { IrRef(r.0 + 1) }

fn check(buf: &IrBuf, call: IrRef) -> bool {
    let ins = buf.ins(next(call));
    ins.op() == IrOp::ERRCHK && ins.ref1() == call
}

fn plan(buf: &IrBuf, adjust: IrRef, uses: &[Uses]) -> Option<Group> {
    let use_of = |r: IrRef| uses.get(usize::from(r.0.checked_sub(REF_BIAS)?)).copied();
    let final_args = buf.ins(adjust).ref1();
    let [remainder, modulus] = pair(buf, final_args)?;
    if !call(buf, remainder, bigint::MOD) || !check(buf, remainder) { return None; }
    let mod_args = buf.ins(remainder).ref1();
    let [product, divisor] = pair(buf, mod_args)?;
    if divisor != modulus || !check(buf, product) { return None; }
    let args = buf.ins(product).ref1();
    let factors = if call(buf, product, bigint::MUL) {
        pair(buf, args)?
    } else if call(buf, product, bigint::SQUARE) {
        [args, args]
    } else {
        return None;
    };
    // Each intermediate has exactly its ERRCHK and one arithmetic consumer.
    // The argument chains that will be replaced must be private too.
    let (p, r) = (use_of(product)?, use_of(remainder)?);
    if p.code != 2 || r.code != 2 || use_of(mod_args)?.code != 1 || use_of(final_args)?.code != 1 {
        return None;
    }
    let guard = next(adjust);
    let ins = buf.ins(guard);
    if ins.op() != IrOp::NE || ![(ins.ref1(), ins.ref2()), (ins.ref2(), ins.ref1())]
        .into_iter().any(|(a, b)| a == adjust && buf.const_bits(b) == Some(abi::Value::MISSING.to_bits())) {
        return None;
    }
    // An ERRCHK has a snapshot at its throwing bytecode, before any result was
    // assigned. It is also the replay point if the speculative helper declines.
    let first = buf.snapshot_at(next(product))?;
    if buf.snaps()[first as usize].ins != next(product)
        || buf.snap_entries(first).iter().any(|e| e.value() == product)
    {
        return None;
    }
    let last = buf.snapshot_at(guard)?.max(p.last_snapshot).max(r.last_snapshot);
    let stop = buf.snaps().get(last as usize + 1)?.ins;
    if buf.snaps()[first as usize..=last as usize].iter().any(|s| s.flags != 0) {
        return None;
    }
    // Keep this a simple bounded peephole. Never replay stores, polls, arbitrary
    // calls (a getter may run guest code), other allocations or loop boundaries.
    if stop.0 - product.0 > 128 { return None; }
    for n in next(product).0..stop.0 {
        let at = IrRef(n);
        if [next(product), remainder, next(remainder), adjust].contains(&at) { continue; }
        if !matches!(buf.op(at), IrOp::NOP | IrOp::CARG | IrOp::EQ | IrOp::NE |
            IrOp::FLOAD | IrOp::SLOAD | IrOp::ILOAD | IrOp::ALOAD | IrOp::XLOAD |
            IrOp::FREF | IrOp::IREF | IrOp::AREF | IrOp::BOX | IrOp::UNBOX |
            IrOp::BAND | IrOp::CONV)
        {
            return None;
        }
    }
    Some(Group { product, factors, remainder, adjust, snapshots: (first, last) })
}

enum PyFusionKind {
    Orn { other: IrRef, inverted: IrRef },
    Andn { other: IrRef, inverted: IrRef },
    LShiftOr { shift_args: IrRef, other: IrRef },
}

struct PyGroup {
    prod: IrRef,
    prod_args: IrRef,
    consumer: IrRef,
    kind: PyFusionKind,
    snapshots: (u32, u32),
}

fn is_unbound_guard(buf: &IrBuf, guard: IrRef, call_ref: IrRef) -> bool {
    let ins = buf.ins(guard);
    ins.op() == IrOp::NE
        && [(ins.ref1(), ins.ref2()), (ins.ref2(), ins.ref1())]
            .into_iter()
            .any(|(a, b)| a == call_ref && buf.const_bits(b) == Some(abi::Value::UNBOUND.to_bits()))
}

fn plan_python(buf: &IrBuf, consumer: IrRef, uses: &[Uses]) -> Option<PyGroup> {
    let use_of = |r: IrRef| uses.get(usize::from(r.0.checked_sub(REF_BIAS)?)).copied();
    let is_or = call(buf, consumer, bigint::INT_OR);
    let is_and = !is_or && call(buf, consumer, bigint::INT_AND);
    if !is_or && !is_and {
        return None;
    }
    if !check(buf, consumer) {
        return None;
    }
    let guard_op = next(next(consumer));
    if !is_unbound_guard(buf, guard_op, consumer) {
        return None;
    }
    let op_args = buf.ins(consumer).ref1();
    if use_of(op_args)?.code != 1 {
        return None;
    }
    let [lhs, rhs] = pair(buf, op_args)?;
    let neg_one = abi::Value::int(-1)?.to_bits();

    let mut matched = None;
    for (cand, other) in [(rhs, lhs), (lhs, rhs)] {
        if cand < IrRef::FIRST || cand == other {
            continue;
        }
        let Some(cand_uses) = use_of(cand) else { continue };
        // Producer is used only by its ERRCHK, its UNBOUND guard, and consumer's CARG.
        if cand_uses.code != 3 || !check(buf, cand) {
            continue;
        }
        let prod_guard = next(next(cand));
        if !is_unbound_guard(buf, prod_guard, cand) {
            continue;
        }
        let prod_args = buf.ins(cand).ref1();
        if use_of(prod_args)?.code != 1 {
            continue;
        }
        if call(buf, cand, bigint::INT_XOR)
            && let Some([x, y]) = pair(buf, prod_args)
        {
            let inverted = if buf.const_bits(y) == Some(neg_one) {
                Some(x)
            } else if buf.const_bits(x) == Some(neg_one) {
                Some(y)
            } else {
                None
            };
            if let Some(inverted) = inverted {
                matched = Some((
                    cand,
                    prod_args,
                    if is_or {
                        PyFusionKind::Orn { other, inverted }
                    } else {
                        PyFusionKind::Andn { other, inverted }
                    },
                ));
                break;
            }
        } else if is_or && call(buf, cand, bigint::INT_LSHIFT) && pair(buf, prod_args).is_some() {
            matched = Some((
                cand,
                prod_args,
                PyFusionKind::LShiftOr {
                    shift_args: prod_args,
                    other,
                },
            ));
            break;
        }
    }
    let (prod, prod_args, kind) = matched?;
    let first = buf.snapshot_at(next(prod))?;
    if buf.snaps()[first as usize].ins != next(prod)
        || buf.snap_entries(first).iter().any(|e| e.value() == prod)
    {
        return None;
    }
    let guard_snap = buf.snapshot_at(guard_op)?;
    if use_of(prod)?.last_snapshot > guard_snap {
        return None;
    }
    let stop = buf.snaps().get(guard_snap as usize + 1)?.ins;
    if buf.snaps()[first as usize..=guard_snap as usize]
        .iter()
        .any(|s| s.flags != 0)
    {
        return None;
    }
    if stop.0 - prod.0 > 64 {
        return None;
    }
    let prod_err = next(prod);
    let prod_guard = next(prod_err);
    let cons_err = next(consumer);
    for n in prod_err.0..stop.0 {
        let at = IrRef(n);
        if [prod_err, prod_guard, consumer, cons_err, guard_op].contains(&at) {
            continue;
        }
        if !matches!(
            buf.op(at),
            IrOp::NOP
                | IrOp::CARG
                | IrOp::EQ
                | IrOp::NE
                | IrOp::FLOAD
                | IrOp::SLOAD
                | IrOp::ILOAD
                | IrOp::ALOAD
                | IrOp::XLOAD
                | IrOp::FREF
                | IrOp::IREF
                | IrOp::AREF
                | IrOp::BOX
                | IrOp::UNBOX
                | IrOp::BAND
                | IrOp::CONV
        ) {
            return None;
        }
    }
    Some(PyGroup {
        prod,
        prod_args,
        consumer,
        kind,
        snapshots: (first, guard_snap),
    })
}

fn collect_uses(buf: &IrBuf) -> Vec<Uses> {
    let mut uses = vec![Uses::default(); usize::from(buf.nins().0 - REF_BIAS)];
    for at in buf.inst_refs() {
        let ins = buf.ins(at);
        let info = ins.op().info();
        for (mode, r) in [(info.op1, ins.op1), (info.op2, ins.op2)] {
            if mode == Operand::Ref && r >= REF_BIAS {
                let use_count = &mut uses[usize::from(r - REF_BIAS)].code;
                *use_count = use_count.saturating_add(1);
            }
        }
    }
    for n in 0..buf.snaps().len() as u32 {
        let mut entries = buf.snap_entries(n).iter();
        while let Some(e) = entries.next() {
            if let Some(i) = e.value().0.checked_sub(REF_BIAS) {
                uses[usize::from(i)].last_snapshot = n;
            }
            if e.is_frame() {
                let _ = entries.next();
            }
        }
    }
    uses
}

fn fuse_python_bitwise(buf: &mut IrBuf, consumers: &[IrRef]) {
    let uses = collect_uses(buf);
    let mut groups = Vec::new();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for &at in consumers.iter().rev() {
        if let Some(g) = plan_python(buf, at, &uses)
            && ranges.last().is_none_or(|&(_, end)| g.snapshots.0 > end)
        {
            ranges.push(g.snapshots);
            groups.push(g);
        }
    }
    if groups.is_empty() || buf.replay_snapshot_ranges(&ranges).is_err() {
        return;
    }
    let nop = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
    for g in groups {
        let op_args = buf.ins(g.consumer).ref1();
        let prod_err = next(g.prod);
        let prod_guard = next(prod_err);
        let cons_err = next(g.consumer);
        match g.kind {
            PyFusionKind::Orn { other, inverted } => {
                *buf.ins_mut(g.prod_args).unwrap() = nop;
                *buf.ins_mut(g.prod).unwrap() = nop;
                *buf.ins_mut(prod_err).unwrap() = nop;
                *buf.ins_mut(prod_guard).unwrap() = nop;
                *buf.ins_mut(op_args).unwrap() =
                    IrIns::new(IrOp::CARG, IrType::NIL, other.0, inverted.0);
                buf.ins_mut(g.consumer).unwrap().op2 = bigint::INT_ORN.0;
                *buf.ins_mut(cons_err).unwrap() = nop;
            }
            PyFusionKind::Andn { other, inverted } => {
                *buf.ins_mut(g.prod_args).unwrap() = nop;
                *buf.ins_mut(g.prod).unwrap() = nop;
                *buf.ins_mut(prod_err).unwrap() = nop;
                *buf.ins_mut(prod_guard).unwrap() = nop;
                *buf.ins_mut(op_args).unwrap() =
                    IrIns::new(IrOp::CARG, IrType::NIL, other.0, inverted.0);
                buf.ins_mut(g.consumer).unwrap().op2 = bigint::INT_ANDN.0;
                *buf.ins_mut(cons_err).unwrap() = nop;
            }
            PyFusionKind::LShiftOr { shift_args, other } => {
                *buf.ins_mut(g.prod).unwrap() = nop;
                *buf.ins_mut(prod_err).unwrap() = nop;
                *buf.ins_mut(prod_guard).unwrap() = nop;
                *buf.ins_mut(op_args).unwrap() =
                    IrIns::new(IrOp::CARG, IrType::NIL, shift_args.0, other.0);
                buf.ins_mut(g.consumer).unwrap().op2 = bigint::INT_LSHIFT_OR.0;
                *buf.ins_mut(cons_err).unwrap() = nop;
            }
        }
    }
    buf.rebuild_chains();
}

/// Called on a complete recording, before loop optimization, DCE and sinking.
/// The result and all following snapshots retain their original SSA references.
pub(crate) fn fuse(buf: &mut IrBuf) {
    let mut cursor = buf.chain(IrOp::CALLA);
    let mut adjusts = Vec::new();
    let mut has_product = false;
    let mut py_consumers = Vec::new();
    let mut has_py_producer = false;
    while cursor >= IrRef::FIRST {
        let ins = buf.ins(cursor);
        if ins.op2 == bigint::ADD_IF_NEGATIVE.0 {
            adjusts.push(cursor);
        } else if ins.op2 == bigint::MUL.0 || ins.op2 == bigint::SQUARE.0 {
            has_product = true;
        } else if ins.op2 == bigint::INT_OR.0 || ins.op2 == bigint::INT_AND.0 {
            py_consumers.push(cursor);
        } else if ins.op2 == bigint::INT_XOR.0 || ins.op2 == bigint::INT_LSHIFT.0 {
            has_py_producer = true;
        }
        cursor = IrRef(ins.prev);
    }
    if has_py_producer && !py_consumers.is_empty() {
        fuse_python_bitwise(buf, &py_consumers);
    }
    if !has_product || adjusts.is_empty() { return; }
    let uses = collect_uses(buf);
    let mut groups = Vec::new();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for at in adjusts.into_iter().rev() {
        if let Some(g) = plan(buf, at, &uses)
            && ranges.last().is_none_or(|&(_, end)| g.snapshots.0 > end)
        {
            ranges.push(g.snapshots);
            groups.push(g);
        }
    }
    if groups.is_empty() || buf.replay_snapshot_ranges(&ranges).is_err() { return; }
    let nop = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
    for Group { product, factors: [x, y], remainder, adjust, .. } in groups {
        let mod_args = buf.ins(remainder).ref1();
        let final_args = buf.ins(adjust).ref1();
        // Reuse the two operand-chain slots for (x, y, modulus). No ref moves.
        *buf.ins_mut(product).unwrap() = IrIns::new(IrOp::CARG, IrType::NIL, x.0, y.0);
        for unused in [next(product), remainder, next(remainder), final_args] {
            *buf.ins_mut(unused).unwrap() = nop;
        }
        let fused = buf.ins_mut(adjust).unwrap();
        fused.op1 = mod_args.0;
        fused.op2 = bigint::NORMALIZED_PRODUCT.0;
    }
    buf.rebuild_chains();
}
