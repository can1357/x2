//! Python operator dunders as frames (objects-api.md §16.4).
//!
//! `a + b`, `a += b` and the rich comparisons whose next protocol step is a plain Python
//! special method push that method as a `CONT_OPERATOR` frame of the current driver instead
//! of calling it through a nested driver; when the frame returns, the protocol resumes
//! natively from the step that ran (`number::operand_resume`, `compare::compare_resume`:
//! `NotImplemented` handling, the reflected method, the `TypeError`).
//!
//! The continuation's state travels in the frame: the operation and the protocol stage are
//! encoded in `FrameInfo.flags` (see [`encode`]), and the two operands are kept in the two
//! stack words just below the frame's header ([`frame::enter_operator`]), which the collector
//! reports for `CONT_OPERATOR` frames.

use abi::{CmpOp, Ctl, St, Value};
use objects::compare::{self, RichOp};
use objects::number::{self, OperandCall, OperandStage, OperatorForm};
use objects::{BinOp, Gc, PyResult, Rt, TypeFlags};

use crate::frame::{self, CONT_OPERATOR};
use crate::function::Function;
use crate::operand::Operands;

/// The operation a `CONT_OPERATOR` frame continues.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Operator {
    /// A binary operator, plain or in place.
    Binary(BinOp, OperatorForm),
    /// A rich comparison.
    Compare(RichOp),
}

/// The rich comparison of a comparison opcode's id (`None` for `is`, `in` and their negations).
pub const fn rich_op(op: CmpOp) -> Option<RichOp> {
    match op {
        CmpOp::Eq => Some(RichOp::Eq),
        CmpOp::Ne => Some(RichOp::Ne),
        CmpOp::Lt => Some(RichOp::Lt),
        CmpOp::Le => Some(RichOp::Le),
        CmpOp::Gt => Some(RichOp::Gt),
        CmpOp::Ge => Some(RichOp::Ge),
        _ => None,
    }
}

const RICH_OPS: [RichOp; 6] = [
    RichOp::Lt,
    RichOp::Le,
    RichOp::Eq,
    RichOp::Ne,
    RichOp::Gt,
    RichOp::Ge,
];

const STAGES: [OperandStage; 5] = [
    OperandStage::InPlace,
    OperandStage::Priority,
    OperandStage::Forward,
    OperandStage::ForwardAfterPriority,
    OperandStage::Reflected,
];

/// `FrameInfo.flags` of a `CONT_OPERATOR` frame: bits 0–3 the continuation id, 4–6 the stage,
/// 7 compare (1) or binary (0), 8 in place, 9–13 the operator's index.
const fn encode(operator: Operator, stage: OperandStage) -> u16 {
    let stage = match stage {
        OperandStage::InPlace => 0,
        OperandStage::Priority => 1,
        OperandStage::Forward => 2,
        OperandStage::ForwardAfterPriority => 3,
        OperandStage::Reflected => 4,
    };
    let rest = match operator {
        Operator::Binary(op, form) => {
            let inplace = match form {
                OperatorForm::Binary => 0,
                OperatorForm::InPlace => 1 << 8,
            };
            inplace | ((op as u16) << 9)
        }
        Operator::Compare(op) => {
            let index = match op {
                RichOp::Lt => 0,
                RichOp::Le => 1,
                RichOp::Eq => 2,
                RichOp::Ne => 3,
                RichOp::Gt => 4,
                RichOp::Ge => 5,
            };
            (1 << 7) | (index << 9)
        }
    };
    CONT_OPERATOR | (stage << 4) | rest
}

/// The inverse of [`encode`].
fn decode(flags: u16) -> Option<(Operator, OperandStage)> {
    let stage = *STAGES.get(usize::from((flags >> 4) & 7))?;
    let index = usize::from((flags >> 9) & 31);
    let operator = if flags & (1 << 7) != 0 {
        Operator::Compare(*RICH_OPS.get(index)?)
    } else {
        let form = if flags & (1 << 8) != 0 {
            OperatorForm::InPlace
        } else {
            OperatorForm::Binary
        };
        Operator::Binary(*BinOp::ALL.get(index)?, form)
    };
    Some((operator, stage))
}

/// The next protocol call of `operator` on `(a, b)` after `after` (`None`: the first).
fn next_call(
    rt: &Rt,
    operator: Operator,
    a: Value,
    b: Value,
    after: Option<OperandStage>,
) -> Option<OperandCall> {
    match operator {
        Operator::Binary(op, form) => number::operand_call(rt, op, form, a, b, after),
        Operator::Compare(op) => compare::compare_call(rt, a, b, op, after),
    }
}

/// Starts `a <op> b` with its first protocol step as a frame, when that step permits it.
///
/// The step must be a plain Python special method (exact function, fast arity 2). Returns
/// the control of the pushed frame, or `None` when the operation must run natively. Call it
/// in the generic variant (D8).
///
/// # Safety
/// Handler-body contract; the instruction writes its result to `ret_dst` and is complete when
/// the frame returns (no X word left to fetch).
pub unsafe fn start(
    st: &mut St,
    o: impl Operands,
    operator: Operator,
    a: Value,
    b: Value,
    ret_dst: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract: `st.th` is the running runtime; the plan reads types only.
    let rt = unsafe { &*st.th.cast::<Rt>() };
    // Only classes can hold Python special methods; builtin operand pairs skip the plan.
    let heap = |value| rt.type_of(value).flags.get().contains(TypeFlags::HEAP_TYPE);
    if !heap(a) && !heap(b) {
        return None;
    }
    let call = next_call(rt, operator, a, b, None)?;
    let method = Gc::<Function>::exact(call.method)?;
    if usize::from(method.fast_arity()) != 2 {
        return None;
    }
    let flags = encode(operator, call.stage);
    // SAFETY: exact arity 2; caller contract.
    Some(unsafe {
        frame::enter_operator(
            st,
            o,
            method,
            [call.receiver, call.other],
            [a, b],
            flags,
            ret_dst,
        )
    })
}

/// The continuation of a returning `CONT_OPERATOR` frame: the protocol from the stage that
/// ran, given that step's `result`. Runs natively (a further Python step is called through
/// the call hook).
pub fn resume(rt: &mut Rt, flags: u16, a: Value, b: Value, result: Value) -> PyResult<Value> {
    let (operator, stage) = decode(flags).expect("written by `encode`");
    match operator {
        Operator::Binary(op, form) => number::operand_resume(rt, op, form, a, b, stage, result),
        Operator::Compare(op) => compare::compare_resume(rt, a, b, op, stage, result),
    }
}
