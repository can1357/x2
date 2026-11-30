//! Positional calls of a function made by this trace. Frame identity is the allocation,
//! never the closure the recording happened to run.

use abi::Value;
use compiler::FunctionInputs;
use objects::Gc;
use vm::function::Function;

use super::{Abort, RecResult, Recorder, access};
use crate::ir::{CallId, Field, IrBuf, IrOp, IrRef, IrType};

/// The code, optional inputs, and cells of a `NEWFUNC` (at most two window words).
pub(super) struct Recipe {
    pub code: IrRef,
    window: [IrRef; 2],
    inputs: usize,
    cells: usize,
    defaults: bool,
}

impl Recipe {
    pub(super) fn of(ir: &IrBuf, function: IrRef) -> Option<Self> {
        if ir.op(function) != IrOp::NEWFUNC {
            return None;
        }
        let [code, spec, _, w0, w1] = crate::ir::sunk::format_args(ir, ir.ins(function).ref1())?;
        let spec = vm::code::function_spec(Value::int(ir.const_raw(spec)?.cast_signed())?);
        let inputs = [FunctionInputs::DEFAULTS, FunctionInputs::KWDEFAULTS,
            FunctionInputs::ANNOTATE, FunctionInputs::TYPE_PARAMS]
            .into_iter().filter(|&flag| spec.inputs.contains(flag)).count();
        Some(Self { code, window: [w0, w1], inputs, cells: spec.cells as usize,
            defaults: spec.inputs.contains(FunctionInputs::DEFAULTS) })
    }

    /// The closure tuple is immutable; its entries are the very cells from the window.
    /// Do not forward the cell's contents, which a STORE_CELL or another activation can change.
    pub(super) fn cell(&self, index: usize) -> Option<IrRef> {
        if index >= self.cells { return None; }
        self.window.get(self.inputs + index).copied()
    }
}

/// A move or an inlined wrapper passing an argument preserves its SSA ref. Any earlier IR
/// use of the new function could have exposed it, and an opaque call that runs Python could
/// have handed the published frame's function to guest code. In either case leave identity
/// and version checks to ordinary call recording. Any other helper (a read, an allocation,
/// whose collection only queues finalizers, or a raise, which leaves the trace) neither sees
/// nor exposes it.
pub(super) fn private(ir: &IrBuf, function: IrRef) -> bool {
    ((function.0 + 1)..ir.nins().0).all(|index| {
        let ins = ir.ins(IrRef(index));
        ins.op1 != function.0 && ins.op2 != function.0 && ins.op() != IrOp::CALLG
            && !(ins.op().is_call()
                && crate::helpers::info(CallId(ins.op2)).effects.contains(crate::ir::Effects::PYTHON))
    })
}

/// Try the existing positional fast binding, but take defaults from this construction's
/// tuple, not the recording instance. The call can use the construction code without a
/// version guard only while the object has not been exposed between creation and call.
pub(super) fn inline(
    rec: &mut Recorder, function: Gc<Function>, object: IrRef, window: usize, given: usize,
) -> RecResult<bool> {
    let Some(recipe) = Recipe::of(rec.ir(), object) else { return Ok(false) };
    let code = function.code().value(access::runtime(rec));
    if rec.ir().const_bits(recipe.code) != Some(code.to_bits()) || !private(rec.ir(), object) {
        return Ok(false);
    }
    let Some((arity, fill)) = super::calls::binds_positionally(function, given) else {
        return Ok(false);
    };
    if fill > 0 {
        if !recipe.defaults { return Ok(false); }
        let defaults = recipe.window[0];
        let defaults = match rec.ir().ty(defaults).base() {
            IrType::VAL => rec.emit(IrOp::UNBOX, IrType::TUPLE.guarded(), defaults.0, 0)?,
            IrType::TUPLE => defaults,
            _ => return Ok(false),
        };
        let len = rec.emit(IrOp::FLOAD, IrType::I64, defaults.0, Field::TupleLen as u16)?;
        let count = rec.ki64(i64::try_from(fill).map_err(|_| Abort("too many defaults"))?)?;
        rec.guard(IrOp::UGE, len, count)?;
        let first = rec.emit(IrOp::SUB, IrType::I64, len.0, count.0)?;
        let items = rec.emit(IrOp::FREF, IrType::PTR, defaults.0, Field::TupleItem0 as u16)?;
        for i in 0..fill {
            let index = rec.ki64(i as i64)?;
            let index = rec.emit(IrOp::ADD, IrType::I64, first.0, index.0)?;
            let at = access::aref(rec, items, index)?;
            let arg = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
            rec.set(window + given + i, arg);
        }
    }
    let value = function.value(access::runtime(rec));
    rec.push(value, super::Binding::Window(window), arity, None, Some(object))?;
    Ok(true)
}
