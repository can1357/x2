//! Turn a completed loop's nonescaping `str_plan` into a length calculation. Keep a
//! snapshot-only recipe for its exact string: a named local, or several aliases of it,
//! can outlive `len`, including on the back edge. Incomplete traces retain the real calls.

use abi::{Kind, Value};
use objects::Gc;
use objects::string::Str;
use objects::tuple::{self, Tuple};

use super::RecResult;
use crate::helpers;
use crate::ir::{CallId, Effects, Field, IrBuf, IrIns, IrOp, IrRef, IrType, Operand};

/// The plan tuple is a recorder-rooted constant. Reject unsupported words now, rather
/// than compiling a loop that exits on every float, conversion, or integer-as-float.
fn supported(ir: &IrBuf, chain: IrRef) -> Option<()> {
    let [plan, args @ ..] = crate::ir::sunk::format_args(ir, chain)?;
    let plan = Gc::<Tuple>::exact(Value::from_bits(ir.const_bits(plan)?))?;
    let mut args = args.iter();
    let mut items = tuple::as_slice(&plan).iter().copied();
    while let Some(item) = items.next() {
        if Gc::<Str>::exact(item).is_some() {
            continue;
        }
        let expected = if item.is_none() {
            Kind::Str
        } else {
            let low = items.next()?;
            if !item.is_int() || !low.is_int() {
                return None;
            }
            let word = ((item.as_int() as u64) << 32) | (low.as_int() as u64 & 0xffff_ffff);
            objects::format::length_kind(word)?
        };
        if ir.ty(*args.next()?).kind() != Some(expected) {
            return None;
        }
    }
    Some(())
}

/// Whether `ins` is `len()` of a str (`FLOAD str.length` of its operand).
fn is_length(ins: IrIns) -> bool {
    ins.op() == IrOp::FLOAD && ins.op2 == Field::StrLength as u16
}

fn uses(ins: IrIns, r: IrRef) -> bool {
    let info = ins.op().info();
    (info.op1 == Operand::Ref && ins.ref1() == r) || (info.op2 == Operand::Ref && ins.ref2() == r)
}

/// A boxed plan result followed only by its error, refusal and unbox guards. All uses of
/// the typed string are lengths or snapshots; even a use by a later plan is an escape.
struct Candidate {
    call: IrRef,
    text: IrRef,
    refused: IrRef,
    lengths: Vec<IrRef>,
}

fn candidate(ir: &IrBuf, text: IrRef) -> Option<Candidate> {
    let unbox = ir.ins(text);
    if unbox.op() != IrOp::UNBOX || unbox.t.base() != IrType::STR {
        return None;
    }
    let call = unbox.ref1();
    let build = ir.ins(call);
    if build.op() != IrOp::CALLA || build.op2 != helpers::STR_PLAN.0 {
        return None;
    }
    supported(ir, build.ref1())?;
    let err = IrRef(call.0 + 1);
    if ir.op(err) != IrOp::ERRCHK {
        return None;
    }
    let mut refused = None;
    let mut lengths = Vec::new();
    for r in (call.0 + 1..ir.nins().0).map(IrRef) {
        let ins = ir.ins(r);
        if uses(ins, call) && r != err && r != text {
            let other = if ins.ref1() == call {
                ins.ref2()
            } else {
                ins.ref1()
            };
            if ins.op() != IrOp::NE
                || ir.const_bits(other) != Some(Value::UNBOUND.to_bits())
                || refused.replace(r).is_some()
            {
                return None;
            }
        }
        if uses(ins, text) {
            if !is_length(ins) {
                return None;
            }
            lengths.push(r);
        }
    }
    let snaps = ir.snaps().len() as u32;
    if (0..snaps).any(|n| ir.snap_entries(n).iter().any(|e| e.value() == call)) {
        return None;
    }
    // An input in the next iteration would be a real use not yet visible in this
    // iteration's IR. Do not turn that carried value into a virtual string.
    for e in ir
        .snap_entries(snaps - 1)
        .iter()
        .filter(|e| e.value() == text)
    {
        if ir
            .inst_refs()
            .any(|r| ir.op(r) == IrOp::SLOAD && u32::from(ir.ins(r).op1) == e.slot())
        {
            return None;
        }
    }
    Some(Candidate {
        call,
        text,
        refused: refused?,
        lengths,
    })
}

impl Candidate {
    fn lower(self, ir: &mut IrBuf) -> RecResult<()> {
        let Self {
            call,
            text,
            refused,
            lengths,
        } = self;
        let zero = helpers::ir_ok(ir.ki64(0))?;
        let args = ir.ins(call).op1;
        let mut put = |r, op, t, a, b| {
            *ir.ins_mut(r).expect("recorded instruction") = IrIns::new(op, t, a, b);
        };
        put(
            call,
            IrOp::CALLL,
            IrType::I64,
            args,
            helpers::STR_PLAN_LEN.0,
        );
        put(IrRef(call.0 + 1), IrOp::NOP, IrType::NIL, 0, 0);
        // The original refusal's snapshot, not the later len call: an observer or
        // mismatching value replays ordinary formatting and any exception.
        put(refused, IrOp::GE, IrType::NIL.guarded(), call.0, zero.0);
        put(text, IrOp::VSTR, IrType::STR, args, 0);
        for r in ir.inst_refs() {
            let ins = ir.ins_mut(r).expect("recorded instruction");
            let info = ins.op().info();
            if lengths.contains(&r) {
                *ins = IrIns::new(IrOp::NOP, IrType::NIL, 0, 0);
                continue;
            }
            if info.op1 == Operand::Ref && lengths.contains(&ins.ref1()) {
                ins.op1 = call.0;
            }
            if info.op2 == Operand::Ref && lengths.contains(&ins.ref2()) {
                ins.op2 = call.0;
            }
        }
        for n in 0..ir.snaps().len() as u32 {
            for e in ir.snap_entries_mut(n) {
                if lengths.contains(&e.value()) {
                    *e = e.with_value(call);
                }
            }
        }
        Ok(())
    }
}

/// Every entry in these snapshots is a value (no inlined frames, image slots or delayed
/// stores). The plain trace, saved by `close` before this pass, is never rewritten.
pub(super) fn specialize(ir: &mut IrBuf) -> RecResult<bool> {
    if !ir
        .inst_refs()
        .any(|r| ir.op(r) == IrOp::CALLA && ir.ins(r).op2 == helpers::STR_PLAN.0)
    {
        return Ok(false);
    }
    let crosses_python = ir.inst_refs().any(|r| {
        let ins = ir.ins(r);
        ins.op() == IrOp::CALLG
            || (ins.op().is_call()
                && helpers::info(CallId(ins.op2))
                    .effects
                    .contains(Effects::PYTHON))
    });
    if crosses_python
        || (0..ir.snaps().len() as u32).any(|n| {
            ir.snap_entries(n)
                .iter()
                .any(|e| e.is_frame() || e.is_store())
        })
    {
        return Ok(false);
    }
    let mut changed = false;
    for r in ir.inst_refs() {
        let ins = ir.ins(r);
        if is_length(ins)
            && let Some(plan) = candidate(ir, ins.ref1())
        {
            plan.lower(ir)?;
            changed = true;
        }
    }
    if changed {
        ir.rebuild_chains();
    }
    Ok(changed)
}
