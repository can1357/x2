//! An entry-pair hint from the compiler (or from arbitrary serialized constants) is
//! not authority to jump. Prove the canonical path for a fresh, dense two-item row
//! under the interpreter's protocol guards, once when training an iterator site.

use abi::{Op, Value};
use compiler::{CodeFlags, opflags::JsControlOp};
use objects::{Gc, bytes, tuple::{self, Tuple}};

use super::Code;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Word {
    Unknown,
    Row,
    Control,
    Int(isize),
    Key,
    Value,
}

/// Site data: the two local slots and displacement from the canonical loop header.
/// Wide patterns, changed lowerings and unverifiable hints simply retain the JS path.
pub(crate) fn plan(code: &Code, step_pc: u32, intrinsic: Value) -> Option<u32> {
    if !code.has_flags(CodeFlags::JS | CodeFlags::JS_FUNCTION_METADATA) || !intrinsic.is_heap() {
        return None;
    }
    let record = Gc::<Tuple>::exact(*code.consts().last()?)?;
    let &[_, _, rows] = tuple::as_slice(&record) else { return None };
    let bytes = Gc::<bytes::Bytes>::downcast(rows)?;
    let step = *code.canon().get(step_pc as usize)?;
    if step.op() != Some(Op::ITER_NEXT) || step.a() < code.nlocals() { return None }
    let jump = code.canon().get(step_pc as usize + 1)?.x_displacement();
    let header = (step_pc + 2).checked_add_signed(i32::try_from(jump).ok()?)?;
    let (words, _) = bytes::as_bytes(&bytes).as_chunks::<4>();
    let (rows, _) = words.as_chunks::<4>();
    let (first, second, body) = rows.iter().find_map(|row| {
        let [site, first, second, body] = row.map(u32::from_le_bytes);
        (site as usize == step.c()).then_some((first, second, body))
    })?;
    let advance = u16::try_from(body.checked_sub(header)?).ok()?;
    if advance == 0 || body > step_pc || first == second || first as usize >= code.nlocals()
        || second as usize >= code.nlocals() || first > 255 || second > 255
    {
        return None;
    }
    let targets = [first as usize, second as usize];
    prove(code, intrinsic, step.a(), header, body, targets)?;
    Some(first | (second << 8) | (u32::from(advance) << 16))
}

/// Allow only non-raising operations with known results. No store to another local,
/// live-out scratch register, heap object or cell; no calls except the actual VM's
/// JsControl(BindStart, row, 2). This call returns the row itself under the same guards
/// used before native cursor advancement. Its header and window must be private temps.
fn prove(code: &Code, intrinsic: Value, item: usize, mut pc: u32, body: u32, targets: [usize; 2]) -> Option<()> {
    use Word::{Control, Int, Key, Row, Unknown};
    let sets = code.live_sets()?;
    let resume = sets.index_of(body)?;
    if sets.contains(resume, item as u32) { return None }
    let dead = |r: usize| r >= code.nlocals() && !sets.contains(resume, r as u32);
    let scope = |at| code.handler_at(at).map(|h| (h.target, h.exc_dst));
    let binding_scope = scope(pc);
    let words = code.canon();
    let mut regs = [Unknown; 256];
    regs[item] = Row;
    let mut acquired = false;
    while pc < body {
        sets.index_of(pc)?;
        if scope(pc) != binding_scope { return None }
        let ins = *words.get(pc as usize)?;
        let (a, b, c) = (ins.a(), ins.b(), ins.c());
        let op = ins.op()?;
        let next = pc.checked_add(op.words() as u32)?;
        let val = match op {
            Op::NOP => { pc = next; continue; }
            Op::CLEAR => {
                let end = a.checked_add(ins.d())?;
                if !(a..end).all(|r| targets.contains(&r) || dead(r)) { return None }
                regs.get_mut(a..end)?.fill(Unknown);
                pc = next;
                continue;
            }
            Op::MOVE => *regs.get(ins.d())?,
            Op::LOAD_CONST if *code.consts().get(ins.d())? == intrinsic => Control,
            Op::LOAD_SMALLINT => Int(ins.sd()),
            Op::CALL if !acquired && c == 3 && regs.get(b.checked_sub(2)?) == Some(&Control)
                && regs.get(b..b + 3)? == [Int(JsControlOp::BindStart as isize), Row, Int(2)] => {
                let start = b.checked_sub(4)?;
                if !(start..b + 3).all(dead) { return None }
                regs.get_mut(start..b + 3)?.fill(Unknown);
                acquired = true;
                Row
            }
            // Jump on failed strict identity. Two copies of the same row never take it.
            Op::JS_BR_CMP if acquired && c == 0 && regs[a] == Row && regs[b] == Row => {
                pc = next;
                continue;
            }
            Op::JS_GET_ELEM if acquired && regs[b] == Row => match regs[c] {
                Int(0) => Key,
                Int(1) => Word::Value,
                _ => return None,
            },
            Op::JMP => {
                let target = next.checked_add_signed(i32::try_from(ins.sd()).ok()?)?;
                if target <= pc || target > body { return None }
                pc = target;
                continue;
            }
            _ => return None,
        };
        if !targets.contains(&a) && !dead(a) { return None }
        regs[a] = val;
        pc = next;
    }
    (pc == body && acquired && regs[targets[0]] == Key && regs[targets[1]] == Word::Value).then_some(())
}
