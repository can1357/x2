//! `x.lower() == y.lower()` without the temporaries: one `str_eq_fold` call and its outcome
//! guard replace the conversions and the comparison (V8's open request crbug 450288145; WTF
//! `equalIgnoringASCIICase`, JDK `equalsIgnoreCase`, Go `EqualFold`).
//!
//! As in [`super::split_count`], the conversions are recorded as ordinary calls; the first
//! one registers a [`Candidate`] only after decoding ahead the exact straight-line shape up
//! to the comparison and proving every register written on the way a dying temporary. The
//! comparison rolls the group back and records the fused call instead, every exit of which
//! resumes at the first conversion; a trace that stops earlier keeps the real calls.
//!
//! Accepted shapes, `l` being the first conversion's result (Python `str.lower`, `str.upper`,
//! `str.casefold` of an exact str, no arguments; `JavaScript` `toLowerCase`/`toUpperCase` of
//! a string through their leaves):
//!
//! ```text
//! CALL_METHOD l, B, 0                    ; x.lower()
//! LOAD_METHOD m, y, <same name>          ; JS_LOAD_METHOD in JavaScript
//! CALL_METHOD r, m+2, 0                  ; y.lower(), y an exact str
//! <equality of l and r>
//!
//! CALL_METHOD l, B, 0                    ; x.lower()
//! <equality of l and a register or str constant>
//! ```
//!
//! where an equality is `CMP_EQ`/`CMP_NE`, `CMP_K` or `BR_CMP_VV`/`BR_CMP_VK` with `==`/`!=`,
//! or `JS_BINOP`/`JS_BINOP_K`/`JS_BR_CMP` with `===`, `!==`, `==`, `!=` (both operands are
//! strings, so the abstract forms are the strict ones). Anything between the two conversions
//! (staging the second receiver, an attribute load) leaves the ordinary recording.

use abi::{CmpFlags, CmpOp, Op, Value};
use compiler::opflags::{JS_BR_CMP_CONST, JS_OP_AEQ, JS_OP_ANE, JS_OP_SEQ, JS_OP_SNE};
use objects::descr::{self, NativeEntry};
use objects::string::{self, CaseMap, Str};
use objects::{BuiltinType, Gc, mro};
use vm::js_runtime::JsLeaf;

use super::access::{guard_type_version, runtime, slice_typed};
use super::{Abort, Group, Insn, Mode, RecResult, Recorder, Scratch, calls, decode, js};
use crate::helpers;
use crate::ir::{IrOp, IrRef, IrType};

/// An operand of a decoded equality.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operand {
    /// A register.
    Reg(usize),
    /// A constant of the code.
    Const(Value),
}

/// An equality instruction decoded ahead: Python `==`/`!=`, `JavaScript` `===`, `!==`, `==`,
/// `!=`, as a value or a compare-and-branch.
pub(super) struct Equality {
    /// `!=` or `!==`.
    pub(super) negated: bool,
    /// The operands, in no particular order (equality of two strs is symmetric).
    pub(super) operands: [Operand; 2],
    /// The register a value-producing form writes.
    pub(super) result: Option<usize>,
    /// Where a compare-and-branch form jumps.
    pub(super) target: Option<u32>,
}

impl Equality {
    /// The operand compared with register `reg`, when exactly one operand is `reg`.
    pub(super) fn other(&self, reg: usize) -> Option<Operand> {
        match self.operands {
            [Operand::Reg(a), b] if a == reg && b != Operand::Reg(reg) => Some(b),
            [a, Operand::Reg(b)] if b == reg && a != Operand::Reg(reg) => Some(a),
            _ => None,
        }
    }
}

/// `insn` as an [`Equality`], `None` for any other instruction.
pub(super) fn equality(rec: &Recorder, insn: &Insn) -> Option<Equality> {
    use Operand::{Const, Reg};
    let code = rec.code();
    let konst = |index: usize| code.consts().get(index).copied().map(Const);
    let python = |flags: usize| match CmpFlags::from_u8(u8::try_from(flags).ok()?)?.op() {
        CmpOp::Eq => Some(false),
        CmpOp::Ne => Some(true),
        _ => None,
    };
    let script = |op: u32| match op {
        JS_OP_SEQ | JS_OP_AEQ => Some(false),
        JS_OP_SNE | JS_OP_ANE => Some(true),
        _ => None,
    };
    let (negated, operands, result, target) = match insn.op {
        Op::CMP_EQ | Op::CMP_NE => {
            (insn.op == Op::CMP_NE, [Reg(insn.b), Reg(insn.c)], Some(insn.a), None)
        }
        Op::CMP_K => (python(insn.x as usize)?, [Reg(insn.b), konst(insn.c)?], Some(insn.a), None),
        Op::BR_CMP_VV => (python(insn.c)?, [Reg(insn.a), Reg(insn.b)], None, Some(insn.target())),
        Op::BR_CMP_VK => (python(insn.c)?, [Reg(insn.a), konst(insn.b)?], None, Some(insn.target())),
        Op::JS_BINOP => (script(js::binop_op(insn))?, [Reg(insn.b), Reg(insn.c)], Some(insn.a), None),
        Op::JS_BINOP_K => {
            (script(js::binop_op(insn))?, [Reg(insn.b), konst(insn.c)?], Some(insn.a), None)
        }
        Op::JS_BR_CMP => {
            let flags = u32::try_from(insn.c).ok()?;
            let second = if flags & JS_BR_CMP_CONST != 0 { konst(insn.b)? } else { Reg(insn.b) };
            (script(js::branch_cmp_op(flags))?, [Reg(insn.a), second], None, Some(insn.target()))
        }
        _ => return None,
    };
    Some(Equality { negated, operands, result, target })
}

/// Whether every register in `writes` is a temporary that nothing reads once `consumer` has
/// run (on both successors of a branch), unless `consumer` itself writes it (`result`).
pub(super) fn writes_die(
    rec: &Recorder,
    consumer: &Insn,
    result: Option<usize>,
    target: Option<u32>,
    writes: &[usize],
) -> bool {
    let nlocals = rec.code().nlocals();
    let mut rows = [None; 2];
    for (row, pc) in rows.iter_mut().zip([Some(consumer.next), target]) {
        if let Some(pc) = pc {
            let Some(index) = rec.live.index_of(pc) else {
                return false;
            };
            *row = Some(index);
        }
    }
    writes.iter().all(|&slot| {
        slot >= nlocals
            && (Some(slot) == result
                || rows.iter().flatten().all(|&row| !rec.live.contains(row, slot as u32)))
    })
}

/// Rolls a producer group back for its fused replacement ([`super::split_count`]'s protocol):
/// the slot map and pc of the group's start, so that every guard the replacement emits exits
/// before its first producer, and a failure or stitch rolls the whole group back.
pub(super) fn restart(rec: &mut Recorder, group: Group) {
    rec.ir.rollback(group.start);
    rec.slots.clone_from(&group.slots);
    rec.pc = group.pc;
    if rec.frames.is_empty() {
        // The root call's rollback/stitch group must survive a fusion in an
        // inlined callback. Its frame markers already describe the callee here.
        rec.insn_slots.clone_from(&group.slots);
        rec.insn_start = group.start;
        rec.fused = Some(group);
    }
    rec.fresh = None;
    rec.needsnap = true;
}

/// The comparison outcome a fused replacement already guarded: nothing left for `after`.
pub(super) const fn known(holds: bool) -> Scratch {
    Scratch {
        x: IrRef::NONE_OPERAND,
        y: IrRef::NONE_OPERAND,
        mode: Mode::Known(holds),
    }
}

/// What the first conversion's result is compared with.
#[derive(Clone, Copy)]
enum Other {
    /// The same conversion of the exact str in `receiver`, whose result lands in `result`;
    /// `name` is the method's attribute name.
    Converted {
        receiver: usize,
        result: usize,
        name: Value,
    },
    /// A read of an enclosing closure cell staged just before the comparison.
    Capture { index: usize, result: usize },
    /// A register the group does not write, or a constant, as it is.
    Plain(Operand),
}

/// A possible fused case-insensitive equality in the loop frame.
pub(super) struct Candidate {
    /// The first conversion, after its callee guards.
    group: Group,
    code: Gc<vm::code::Code>,
    base: usize,
    /// The first conversion's receiver (typed `str` for Python, the leaf's `this` for JS).
    text: IrRef,
    map: CaseMap,
    js: bool,
    /// The first conversion's result register.
    left: usize,
    other: Other,
    negated: bool,
    /// The consumer's pc, the recorder's instruction count there and the `CALLG` count.
    at: u32,
    count: u32,
    callgs: u32,
}

/// A decoded group: what `l` is compared with, the consumer, its distance in instructions
/// from the first conversion and the registers written before it.
struct Shape {
    other: Other,
    consumer: Insn,
    eq: Equality,
    distance: u32,
    writes: [usize; 4],
}

/// The conversion of a Python `str` method name.
fn python_map(name: &str) -> Option<CaseMap> {
    match name {
        "lower" => Some(CaseMap::Lower),
        "upper" => Some(CaseMap::Upper),
        "casefold" => Some(CaseMap::Fold),
        _ => None,
    }
}

/// Whether the attribute `name` of an exact str is the `str` method called `method`.
fn str_method(rec: &Recorder, name: Gc<Str>, method: &str) -> bool {
    let rt = runtime(rec);
    let ty = rt.ty(BuiltinType::Str);
    ty.version.get() != 0
        && mro::lookup_cached(rt, ty, name).is_some_and(|attr| {
            matches!(descr::native_entry(attr), Some(NativeEntry::Unbound { def, owner })
                if def.name == method && owner == ty)
        })
}

/// The group after the conversion `insn` named `method`, if it has an accepted shape.
fn shape(rec: &Recorder, insn: &Insn, method: &str, js: bool) -> Option<Shape> {
    let code = rec.code();
    let left = insn.a;
    let next = decode(code, insn.next)?;
    let load = if js { Op::JS_LOAD_METHOD } else { Op::LOAD_METHOD };
    if js && next.op == Op::LOAD_CELL && next.a != left {
        let index = next.d as usize;
        if !matches!(code.cells().get(index)?.source, compiler::CellSource::Closure(_) | compiler::CellSource::Value(_)) {
            return None;
        }
        let consumer = decode(code, next.next)?;
        let eq = equality(rec, &consumer)?;
        if eq.other(left)? != Operand::Reg(next.a) { return None; }
        return Some(Shape { other: Other::Capture { index, result: next.a },
            consumer, eq, distance: 2, writes: [left, next.a, left, next.a] });
    }
    if next.op != load {
        let eq = equality(rec, &next)?;
        let other = eq.other(left)?;
        return Some(Shape { other: Other::Plain(other), consumer: next, eq, distance: 1, writes: [left; 4] });
    }
    let call = decode(code, next.next)?;
    let consumer = decode(code, call.next)?;
    let receiver = next.b;
    let name = code.attr_sites().get(next.c)?.name;
    let site = Gc::<Str>::exact(name)?;
    let writes = [left, next.a, next.a + 2, call.a];
    if call.op != Op::CALL_METHOD
        || call.b != next.a + 2
        || call.c != 0
        || call.a == left
        || writes.contains(&receiver)
        || !calls::text_is(site, method)
        || !rec.value(receiver).is_str()
        || (!js && !str_method(rec, site, method))
    {
        return None;
    }
    let eq = equality(rec, &consumer)?;
    (eq.other(left)? == Operand::Reg(call.a)).then_some(Shape {
        other: Other::Converted { receiver, result: call.a, name },
        consumer,
        eq,
        distance: 3,
        writes,
    })
}

/// Registers the group of the conversion `insn` (receiver `text`) when it has a shape whose
/// writes die; the second conversion of an eligible group keeps the first's candidate.
fn register(rec: &mut Recorder, insn: &Insn, text: IrRef, map: CaseMap, js: bool, method: &str) {
    if rec.frames.iter().any(|frame| !frame.plain_return() || frame.generator.is_some())
        || rec.elided.is_some() || rec.snap_override.is_some()
        || (!rec.frames.is_empty() && rec.run.is_some())
    {
        return;
    }
    let Some(shape) = shape(rec, insn, method, js) else {
        return;
    };
    let step = rec.count + shape.distance;
    let at = shape.consumer.pc;
    if rec
        .case_eq
        .as_ref()
        .is_some_and(|plan| plan.at == at && plan.count == step && plan.callgs == rec.callgs)
    {
        return;
    }
    if runtime(rec).heap().alloc_observed()
        || !writes_die(rec, &shape.consumer, shape.eq.result, shape.eq.target, &shape.writes)
    {
        return;
    }
    rec.case_eq = Some(Candidate {
        group: Group {
            start: rec.ir.nins(),
            slots: rec.slots.clone(),
            pc: insn.pc,
        },
        code: rec.code(),
        base: rec.baseslot,
        text,
        map,
        js,
        left: insn.a,
        other: shape.other,
        negated: shape.eq.negated,
        at,
        count: step,
        callgs: rec.callgs,
    });
}

/// A no-argument `str` method call recorded through `native_method`, its callee identity and
/// exact-str receiver (`text`) already guarded.
pub(super) fn producer(rec: &mut Recorder, insn: &Insn, callee: Value, text: IrRef) {
    let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(callee) else {
        return;
    };
    let Some(map) = python_map(def.name) else {
        return;
    };
    if insn.op == Op::CALL_METHOD && insn.c == 0 && owner == runtime(rec).ty(BuiltinType::Str) {
        register(rec, insn, text, map, false, def.name);
    }
}

/// A `toLowerCase`/`toUpperCase` leaf call on a string (`this`), its callee guarded.
pub(super) fn js_producer(rec: &mut Recorder, insn: &Insn, leaf: JsLeaf, this: IrRef) {
    let (map, method) = match leaf {
        JsLeaf::StringLower => (CaseMap::Lower, "toLowerCase"),
        JsLeaf::StringUpper => (CaseMap::Upper, "toUpperCase"),
        _ => return,
    };
    if insn.op == Op::CALL_METHOD && insn.c == 0 && rec.value(insn.b).is_str() {
        register(rec, insn, this, map, true, method);
    }
}

/// The comparison `insn` as the consumer of a registered group: the group rolled back, the
/// `str_eq_fold` call and its outcome guard recorded, and the outcome for `after`.
pub(super) fn consume(rec: &mut Recorder, insn: &Insn) -> RecResult<Option<Scratch>> {
    if rec.case_eq.as_ref().is_none_or(|plan| plan.at != insn.pc) {
        return Ok(None);
    }
    let plan = rec.case_eq.take().expect("checked candidate");
    if rec.code() != plan.code || rec.baseslot != plan.base
        || rec.count != plan.count || rec.callgs != plan.callgs {
        return Ok(None);
    }
    let other = match plan.other {
        Other::Converted { receiver, result, name } => {
            let leaf = if plan.map == CaseMap::Upper { JsLeaf::StringUpper } else { JsLeaf::StringLower };
            // The second load found the leaf; nothing ran since that could change the lookup.
            if !rec.value(receiver).is_str()
                || (plan.js && js::str_proto_method(rec, name).and_then(JsLeaf::of) != Some(leaf))
            {
                return Ok(None);
            }
            rec.value(result)
        }
        Other::Capture { result, .. } => rec.value(result),
        Other::Plain(Operand::Reg(slot)) => rec.value(slot),
        Other::Plain(Operand::Const(value)) => value,
    };
    let (Some(left), Some(other)) = (Gc::<Str>::exact(rec.value(plan.left)), Gc::<Str>::exact(other))
    else {
        return Ok(None);
    };
    let equal = string::eq(left, other);
    restart(rec, plan.group);
    helpers::guard_unobserved_allocs(rec)?;
    let text = slice_typed(rec, plan.text, IrType::STR)?;
    let mut mode = match plan.map {
        CaseMap::Lower => 0,
        CaseMap::Upper => helpers::STR_FOLD_UPPER,
        CaseMap::Fold => helpers::STR_FOLD_CASEFOLD,
    };
    if plan.js {
        mode |= helpers::STR_FOLD_JS;
    }
    let second = match plan.other {
        Other::Converted { receiver, name, .. } => {
            mode |= helpers::STR_FOLD_BOTH;
            if plan.js {
                let Some((receiver, _)) = js::guard_str_method(rec, receiver, name)? else {
                    return Err(Abort("fused conversion's method load"));
                };
                receiver
            } else {
                // The exact type's version fixes the method the dropped `LOAD_METHOD` found.
                let receiver = rec.get(receiver)?;
                let version = runtime(rec).ty(BuiltinType::Str).version.get();
                guard_type_version(rec, receiver, version)?;
                receiver
            }
        }
        Other::Capture { index, .. } => super::access::captured_operand(rec, index, IrType::STR)?,
        Other::Plain(Operand::Reg(slot)) => rec.get(slot)?,
        Other::Plain(Operand::Const(value)) => rec.constant(value)?,
    };
    let mode = rec.ki64(mode)?;
    let outcome = helpers::call(rec, helpers::STR_EQ_FOLD, &[text, second, mode])?;
    let expected = rec.kval(Value::from_bool(equal))?;
    rec.guard(IrOp::EQ, outcome, expected)?;
    rec.pc = insn.pc;
    rec.needsnap = true;
    Ok(Some(known(equal != plan.negated)))
}

/// The equality `insn` fused with the conversions ([`consume`]) or the slice
/// ([`super::slice_use::consume_equality`]) before it, if a candidate waits for it.
pub(super) fn fused_compare(rec: &mut Recorder, insn: &Insn) -> RecResult<Option<Scratch>> {
    if let Some(scratch) = consume(rec, insn)? {
        return Ok(Some(scratch));
    }
    super::slice_use::consume_equality(rec, insn)
}
