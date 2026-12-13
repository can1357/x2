//! Recording the `JavaScript` opcodes (`JS_BINOP`, `JS_BINOP_K`, `JS_UNARY`, `JS_BR_TRUTHY`,
//! `JS_BR_CMP`, `JS_GET_PROP`, `JS_SET_PROP`, `JS_LOAD_METHOD`, `JS_GET_ELEM`,
//! `JS_SET_ELEM`) with `JavaScript` semantics; nothing here changes how a Python opcode
//! records.
//!
//! - Immediate `+ - *` stay in integer IR until they cross the payload boundary. Exact wide
//!   results convert to `flt` for the JS Number representation; rounded products and mixed
//!   arithmetic use binary64. Integer `%` uses sign-normalized `MOD` with JS signed zero;
//!   floating `%` and `**` use pure native helpers. `str + str` reuses `str_concat`.
//! - The 32-bit bitwise operators widen to `i64` (`CONV int.i64`, or the inline `FTOI32` of a
//!   float), operate on `i64` and truncate through `i32`/`u32`: no call, no overflow exit.
//! - Numeric comparisons produce booleans as values; branches guard the observed outcome,
//!   except that a branch heading a small numeric diamond, or a small numeric tail of an
//!   inlined function, records both successors and merges them with `SELECT` ([`diamond`]).
//!   Strict and abstract (in)equality of other primitives and objects is settled by the
//!   operands' guarded types, `str_eq`, or the identity of the boxed objects.
//! - Truth tests follow `JavaScript`: objects are always true, `NaN` and `-0` false, a str by
//!   its length, `undefined` and `null` false.
//! - `BigInt` arithmetic, bitwise and shift operators, `-`, `~`, `++`, `--`, comparisons and
//!   truth tests ([`bigint`]): word-sized values unboxed to guarded `i64` operations whose
//!   results are sinkable `NEWBIGINT`s; larger ones through the `js_bigint_*` helpers.
//! - Plain dict properties guard their own keys and each link of the prototype chain.
//!   Methods also guard the callee and stage `this` according to the VM. Lists use checked
//!   native indices and have a growth path; strings index and count UTF-16 units. Typed arrays
//!   of every class load and store elements natively ([`typed`]); Python interop keeps the
//!   Python attribute probe.
//!
//! Everything else runs through `CALLG`.

use abi::{CmpOp, Kind, Op, Value};
use compiler::opflags::{
    JS_BINOP_K_LEFT, JS_BR_CMP_CONST, JS_BR_CMP_CONST_LEFT, JS_BR_CMP_LT, JS_BR_CMP_MAX, JS_BR_CMP_SENSE_BIT,
    JS_BR_IF_TRUE, JS_OP_ADD, JS_OP_AEQ, JS_OP_ANE, JS_OP_BITAND, JS_OP_BITOR, JS_OP_BITXOR,
    JS_OP_DIV, JS_OP_GE, JS_OP_GT, JS_OP_IN, JS_OP_INSTANCEOF, JS_OP_LE, JS_OP_LT, JS_OP_MOD,
    JS_OP_MUL, JS_OP_POW, JS_OP_SEQ,
    JS_OP_SHL, JS_OP_SHR, JS_OP_SNE, JS_OP_SUB, JS_OP_USHR, JS_UNARY_BITNOT, JS_UNARY_BOOL,
    JS_UNARY_DEC, JS_UNARY_INC, JS_UNARY_NEG, JS_UNARY_NOT, JS_UNARY_POS, JS_UNARY_TONUMERIC,
    JS_UNARY_TOSTRING, JS_UNARY_TYPEOF,
};
use objects::descr::NativeFunction;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::{Gc, Type};
use vm::function::Function;
use vm::generator::AnyGen;
use vm::js_runtime::{self, typed_array};
use vm::{TypeKey, VmThread};

use crate::helpers::{self, members};
use crate::ir::field::Field;
use crate::ir::ops::conv_mode;
use crate::ir::{IrBuf, IrOp, IrRef, IrType};
use crate::record::{Abort, AboveResult, Insn, Mode, Pending, RecResult, Recorder, Scratch, access, arith};
use crate::record::{generic, join};
use diamond::Prepared;

pub(super) mod control;
pub(super) mod counter;
pub(super) mod bigint;
pub(super) mod diamond;
pub(super) mod regexp_match;
pub(super) mod typed;
mod atomics;
mod bytes;
mod data_view;
mod typed_copy;
pub(super) mod utf16;
pub(super) use atomics::atomic_access;
pub(super) use bytes::{
    ByteSpan, byte_compare, byte_complete, byte_copy, byte_decode, byte_encode_into, byte_fill,
    byte_is_view, byte_search, byte_search_text,
};
pub(super) use data_view::{data_view_access, data_view_kind};
pub(super) use typed::{index_of_line, typed_array_at, typed_array_search};
pub(super) use typed::hash_view;
pub(super) use typed_copy::lower as lower_typed_copy;

/// An operand: a constant (`K` operand) or a register.
#[derive(Clone, Copy)]
struct Operand {
    /// The constant, for a `K` operand.
    constant: Option<Value>,
    /// The register (the constant's index for a `K` operand).
    slot: usize,
}

impl Operand {
    /// A fixed property name.
    const fn name(value: Value) -> Self {
        Self {
            constant: Some(value),
            slot: 0,
        }
    }

    /// The dynamic key slot, or none for a constant key.
    fn key_slot(self) -> Option<usize> {
        self.constant.is_none().then_some(self.slot)
    }

    /// Register `slot`.
    const fn reg(slot: usize) -> Self {
        Self {
            constant: None,
            slot,
        }
    }

    /// Constant `index` of the current code.
    fn konst(rec: &Recorder, index: usize) -> RecResult<Self> {
        let value = rec
            .code()
            .consts()
            .get(index)
            .copied()
            .ok_or(Abort("constant out of range"))?;
        Ok(Self {
            constant: Some(value),
            slot: index,
        })
    }

    /// The operand's value now.
    fn value(self, rec: &Recorder) -> Value {
        self.constant.unwrap_or_else(|| rec.value(self.slot))
    }

    /// True for a register holding a wide int (`i64`).
    fn wide(self, rec: &Recorder) -> bool {
        self.constant.is_none() && rec.holds_wide(self.slot)
    }

    /// The typed operand: the constant, or the register guarded to its kind.
    fn load(self, rec: &mut Recorder) -> RecResult<IrRef> {
        match self.constant {
            Some(value) => rec.constant(value),
            None => rec.get(self.slot),
        }
    }
}

/// The `JavaScript` type of a value, as far as the recorder lowers it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JsType {
    /// An immediate int or a float.
    Number,
    /// An exact `str`.
    String,
    /// `undefined`.
    Undefined,
    /// `null` (`None`).
    Null,
    /// A bool.
    Boolean,
    /// A `BigInt` (a native `obj` of the registered `BigInt` type).
    BigInt,
    /// An exact dict, list, tuple or function, or another object. The JS primitives that
    /// are native `obj`s ([`PRIMITIVE_OBJS`]) are not objects.
    Object,
}

impl JsType {
    /// The type of `value`; `None` for values left to the runtime (Python big ints,
    /// Symbols, other specials, str subclasses).
    fn of(rec: &Recorder, value: Value) -> Option<Self> {
        if bigint::classify(rec, value).is_some() {
            return Some(Self::BigInt);
        }
        Some(match value.kind() {
            Kind::Int | Kind::Float => Self::Number,
            Kind::Str if Gc::<Str>::exact(value).is_some() => Self::String,
            Kind::Bool => Self::Boolean,
            Kind::None => Self::Null,
            Kind::Special if value.is_undefined() => Self::Undefined,
            Kind::Dict | Kind::List | Kind::Tuple | Kind::Func => Self::Object,
            Kind::Obj if !primitive_obj(rec, value, &PRIMITIVE_OBJS) => Self::Object,
            _ => return None,
        })
    }

    /// `null` or `undefined`.
    const fn nullish(self) -> bool {
        matches!(self, Self::Undefined | Self::Null)
    }
}

/// The JS primitives that are native `obj`s: a BigInt's `===` compares its payload and `0n`
/// is falsy; a Symbol's loose equality with an object runs `ToPrimitive`.
static PRIMITIVE_OBJS: [&TypeKey; 2] =
    [&js_runtime::JS_BIGINT_TYPE, &js_runtime::JS_SYMBOL_VALUE_TYPE];
/// The only native-`obj` primitive whose truth is not constant.
static BIGINT_OBJ: [&TypeKey; 1] = [&js_runtime::JS_BIGINT_TYPE];

/// True when the recorded `value` is an `obj` of one of the `types` (or one of them is not
/// registered, so that no `obj` can be proven otherwise).
fn primitive_obj(rec: &Recorder, value: Value, types: &[&'static TypeKey]) -> bool {
    if value.kind() != Kind::Obj {
        return false;
    }
    let class = access::runtime(rec).type_of(value);
    types.iter().any(|&key| vm(rec).registered_type(key).is_none_or(|ty| ty == class))
}

/// Guards that the generic `obj` `r` has none of the `types`; false (no guard) when one of
/// them is not registered.
fn guard_not_primitive(
    rec: &mut Recorder,
    r: IrRef,
    types: &[&'static TypeKey],
) -> RecResult<bool> {
    if types.iter().any(|&key| vm(rec).registered_type(key).is_none()) {
        return Ok(false);
    }
    let loaded = rec.emit(IrOp::FLOAD, IrType::PTR, r.0, Field::HdrType as u16)?;
    for &key in types {
        let Some(class) = vm(rec).registered_type(key) else {
            return Err(Abort("unregistered JS primitive type"));
        };
        let excluded = access::kptr(rec, class.header_ptr().as_ptr() as usize)?;
        rec.guard(IrOp::NE, loaded, excluded)?;
    }
    Ok(true)
}

/// True for the values numeric lowerings take: immediate ints and floats (never bools).
const fn number(value: Value) -> bool {
    value.is_int() || value.is_float()
}

/// True for an exact `str`.
fn exact_str(value: Value) -> bool {
    Gc::<Str>::exact(value).is_some()
}

/// `CONV` of `r` from `from` to `to` (an unguarded conversion).
fn conv(rec: &mut Recorder, r: IrRef, from: IrType, to: IrType) -> RecResult<IrRef> {
    rec.emit(IrOp::CONV, to, r.0, conv_mode(from, to))
}

/// The `i64` (guarded back to `int`) as an `int`.
fn i64_to_int(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    rec.emit(
        IrOp::CONV,
        IrType::INT.guarded(),
        r.0,
        conv_mode(IrType::I64, IrType::INT),
    )
}

/// The number `r` (`int` or `flt`) as an `i64` whose low 32 bits are its `ToInt32`: the
/// widened `int`, or the inline `FTOI32` of a float (its `ToUint32`, the same low bits).
pub(super) fn int32_input(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    if rec.ty(r) == IrType::FLT {
        let low = rec.emit(IrOp::FTOI32, IrType::U32, r.0, 0)?;
        conv(rec, low, IrType::U32, IrType::I64)
    } else {
        conv(rec, r, IrType::INT, IrType::I64)
    }
}

/// The low 32 bits of the `i64` `r` as a signed 32-bit `int` (an `int32` result).
pub(super) fn int32_result(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    let low = conv(rec, r, IrType::I64, IrType::I32)?;
    let wide = conv(rec, low, IrType::I32, IrType::I64)?;
    i64_to_int(rec, wide)
}

/// A flags operand (B or C) as the `u32` the `opflags` constants are.
fn flags(field: usize) -> u32 {
    u32::try_from(field).unwrap_or(u32::MAX)
}

/// Records a `JavaScript` instruction before it runs.
pub(super) fn before(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if insn.op == Op::JS_GET_ELEM && plain_symbol_read(rec, insn)? { return Ok(()); }
    if rec.side && matches!(insn.op, Op::JS_GET_PROP | Op::JS_GET_ELEM | Op::JS_LOAD_METHOD)
        && rec.start.pc == rec.code.at(rec.pc)
        && let Some(map) = js_runtime::exact_js_dict(access::runtime(rec), rec.value(insn.b))
    {
        return polymorphic_read(rec, insn, map);
    }
    // A side trace starting at a polymorphic read (its parent's layout guard failed) calls
    // the site's cache; one that merely resumes there records the receiver's layout.
    if rec.side && rec.depth() == 0 && rec.start.pc == rec.code.at(rec.pc)
        && insn.form == Op::JS_GET_PROP_CACHED
        && rec.code().attr_sites().get(insn.c).is_some_and(vm::jit_api::js_cache::get_prop_polymorphic)
        && cached_property_read(rec, insn)?
    {
        return Ok(());
    }
    match insn.op {
        Op::JS_BINOP | Op::JS_BINOP_K => binop(rec, insn),
        Op::JS_UNARY => unary(rec, insn),
        Op::JS_BR_TRUTHY => match truth(rec, insn.a)? {
            Some(Scratch { mode: Mode::Test | Mode::FloatTruth, x, .. })
                if !x.is_const() && diamond::branch(rec, insn, Prepared::Nothing)? =>
            {
                Ok(())
            }
            Some(scratch) => {
                rec.scratch = scratch;
                rec.pending = Pending::Js;
                Ok(())
            }
            None => generic::callg(rec, insn),
        },
        Op::JS_BR_CMP => {
            if let Some(scratch) = super::case_eq::fused_compare(rec, insn)? {
                rec.scratch = scratch;
                rec.pending = Pending::Js;
                return Ok(());
            }
            let f = flags(insn.c);
            let op = branch_cmp_op(f);
            let x = Operand::reg(insn.a);
            let y = if f & JS_BR_CMP_CONST != 0 {
                Operand::konst(rec, insn.b)?
            } else {
                Operand::reg(insn.b)
            };
            let (x, y) = if f & JS_BR_CMP_CONST_LEFT != 0 { (y, x) } else { (x, y) };
            if fused_concat_comparison(rec, insn, op, x, y)? {
                return Ok(());
            }
            bigint::sign_adjust(rec, insn, op, x, y);
            match compare(rec, op, x, y)? {
                Some(Scratch { mode: Mode::Numeric { .. }, .. }) if diamond::branch(rec, insn, Prepared::Nothing)? => Ok(()),
                Some(Scratch { x, y, mode: Mode::Identity }) if diamond::branch(rec, insn, Prepared::StrEqual(x, y))? => {
                    Ok(())
                }
                Some(scratch) => {
                    rec.scratch = scratch;
                    rec.pending = Pending::Js;
                    Ok(())
                }
                None => generic::callg(rec, insn),
            }
        }
        Op::JS_GET_PROP => get_prop(rec, insn),
        Op::JS_SET_PROP => set_prop(rec, insn),
        Op::JS_LOAD_METHOD => load_method(rec, insn),
        Op::JS_GET_ELEM => get_elem(rec, insn),
        Op::JS_SET_ELEM => set_elem(rec, insn),
        _ => generic::callg(rec, insn),
    }
}

/// Records the outcome of an instruction `before` left pending; `next` is where control went.
pub(super) fn after(rec: &mut Recorder, insn: &Insn, next: u32) -> RecResult<()> {
    match insn.op {
        Op::JS_LOAD_METHOD => {
            let Scratch { x: callee, y: receiver, .. } = rec.scratch;
            let observed = rec.value(insn.a);
            let callee = guard_method_callee(rec, callee, observed)?;
            let second = if rec.value(insn.a + 2) == Value::NO_SELF {
                rec.kval(Value::NO_SELF)?
            } else {
                receiver
            };
            rec.set(insn.a, callee);
            rec.set(insn.a + 2, second);
            Ok(())
        }
        Op::JS_BINOP | Op::JS_BINOP_K => {
            let result = rec.value(insn.a);
            if !result.is_bool() {
                return rec.generic_after(insn);
            }
            let holds = result.as_bool();
            guard_compare(rec, binop_op(insn), holds)?;
            rec.set(insn.a, IrBuf::kbool(holds));
            Ok(())
        }
        Op::JS_UNARY => {
            let result = rec.value(insn.a);
            match flags(insn.c) {
                JS_UNARY_NOT | JS_UNARY_BOOL => {
                    if !result.is_bool() {
                        return Err(Abort("truth test without a bool"));
                    }
                    let result = result.as_bool();
                    guard_truth(rec, result ^ (flags(insn.c) == JS_UNARY_NOT))?;
                    rec.set(insn.a, IrBuf::kbool(result));
                    Ok(())
                }
                JS_UNARY_TYPEOF if exact_str(result) => {
                    // The operand's guarded type fixes the string.
                    let k = rec.constant(result)?;
                    rec.set(insn.a, k);
                    Ok(())
                }
                _ => rec.generic_after(insn),
            }
        }
        Op::JS_BR_TRUTHY => {
            let taken = next == insn.target();
            let truthy = taken == (flags(insn.b) == JS_BR_IF_TRUE);
            if !matches!(rec.scratch.mode, Mode::Known(_)) {
                branch_snapshot(rec, insn, taken)?;
            }
            guard_truth(rec, truthy)
        }
        Op::JS_BR_CMP => {
            let taken = next == insn.target();
            let holds = taken == (flags(insn.c) & JS_BR_CMP_SENSE_BIT != 0);
            if !matches!(rec.scratch.mode, Mode::Known(_)) {
                branch_snapshot(rec, insn, taken)?;
            }
            guard_compare(rec, branch_cmp_op(flags(insn.c)), holds)
        }
        _ => Ok(()),
    }
}

/// Takes the snapshot of a branch's outcome guard at the successor not taken: the test has no
/// effect, so an exit goes on there instead of evaluating it again.
fn branch_snapshot(rec: &mut Recorder, insn: &Insn, taken: bool) -> RecResult<()> {
    let other = if taken { insn.next } else { insn.target() };
    rec.take_snapshot(other, crate::ir::snap::SNAP_BRANCH)?;
    rec.needsnap = false;
    Ok(())
}

// ── binary operators ────────────────────────────────────────────────────────────────

/// The binary selector, excluding the constant-side bit on `JS_BINOP_K`.
pub(super) const fn binop_op(insn: &Insn) -> u32 {
    if matches!(insn.op, Op::JS_BINOP_K) {
        insn.x & !JS_BINOP_K_LEFT
    } else {
        insn.x
    }
}

/// The branch comparison selector, excluding the constant operand flags and sense.
pub(super) const fn branch_cmp_op(flags: u32) -> u32 {
    JS_OP_SEQ + ((flags & JS_BR_CMP_MAX) >> 1)
}

/// `JS_BINOP` / `JS_BINOP_K`: `R[A] = R[B] op Y`, the operator in X.
fn binop(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let op = binop_op(insn);
    if op == JS_OP_ADD && super::slice_use::consume_append(rec, insn)? { return Ok(()); }
    if let Some(scratch) = super::case_eq::fused_compare(rec, insn)? {
        rec.scratch = scratch;
        rec.pending = Pending::Js;
        return Ok(());
    }
    let x = Operand::reg(insn.b);
    let y = if insn.op == Op::JS_BINOP_K {
        Operand::konst(rec, insn.c)?
    } else {
        Operand::reg(insn.c)
    };
    let (x, y) = if insn.op == Op::JS_BINOP_K && insn.x & JS_BINOP_K_LEFT != 0 {
        (y, x)
    } else {
        (x, y)
    };
    let (vx, vy) = (x.value(rec), y.value(rec));
    if bigint::binary(rec, insn, op, x, y)? {
        return Ok(());
    }
    if (JS_OP_SEQ..=JS_OP_GE).contains(&op) && fused_concat_comparison(rec, insn, op, x, y)? {
        return Ok(());
    }
    match op {
        JS_OP_ADD if exact_str(vx) && exact_str(vy) => {
            if append_loop(rec, insn, x, y)? { return Ok(()); }
            if y.constant.is_none()
                && let Some(right) = rec.peek(y.slot)
                && let Some(joined) = access::fuse_concat(rec, insn, right, (x.constant, x.slot), true)?
            {
                rec.set(insn.a, joined);
                return Ok(());
            }
            let left = x.load(rec)?;
            let joined =
                access::str_concat_at(rec, insn, left, (x.constant, x.slot), (y.constant, y.slot))?;
            rec.set(insn.a, joined);
            Ok(())
        }
        JS_OP_ADD if (exact_str(vx) && number(vy)) || (number(vx) && exact_str(vy)) => {
            match concat_number(rec, x, y, exact_str(vx))? {
                Some(joined) => {
                    rec.set(insn.a, joined);
                    Ok(())
                }
                None => generic::callg(rec, insn),
            }
        }
        JS_OP_ADD..=JS_OP_POW if number(vx) && number(vy) => {
            let r = arithmetic(rec, insn, op, x, y)?;
            rec.set(insn.a, r);
            Ok(())
        }
        JS_OP_BITAND..=JS_OP_USHR if number(vx) && number(vy) => {
            let r = bitwise(rec, op, x, y)?;
            rec.set(insn.a, r);
            Ok(())
        }
        JS_OP_IN => property_in(rec, insn, x, y),
        JS_OP_INSTANCEOF => instanceof(rec, insn, x, y),
        JS_OP_SEQ..=JS_OP_GE => match compare(rec, op, x, y)? {
            // BigInt and string comparisons can also prepare numeric IR operands. Only
            // primitive Numbers take this path; keep an immediate branch as one guard.
            Some(Scratch { x, y, mode: Mode::Numeric { .. } })
                if number(vx) && number(vy) && !(x.is_const() && y.is_const())
                    && !super::decode(rec.code(), insn.next)
                        .is_some_and(|next| next.op == Op::JS_BR_TRUTHY && next.a == insn.a) =>
            {
                let result = arith::numeric_predicate(rec, cmp_op(op), x, y)?;
                rec.set(insn.a, result);
                Ok(())
            }
            Some(scratch) => {
                rec.scratch = scratch;
                rec.pending = Pending::Js;
                Ok(())
            }
            None => generic::callg(rec, insn),
        },
        _ => generic::callg(rec, insn),
    }
}

/// Batch a counted loop whose whole body is `text += piece; ++i; if (i < bound) backedge`.
/// `piece` and `bound` are invariant and no read can see an intermediate `text` or `i`.
/// Publish the state *before the final increment* so the ordinary backedge guard,
/// snapshots and poll still execute in order. A decline replays from the first add.
fn append_loop(rec: &mut Recorder, insn: &Insn, left: Operand, piece: Operand) -> RecResult<bool> {
    if left.constant.is_some() || left.slot != insn.a
        || !rec.code().loops().contains(&insn.pc)
    {
        return Ok(false);
    }
    let Some(inc) = super::decode(rec.code(), insn.next) else { return Ok(false) };
    let Some(branch) = super::decode(rec.code(), inc.next) else { return Ok(false) };
    let index = inc.a;
    if inc.op != Op::JS_UNARY || flags(inc.c) != JS_UNARY_INC || inc.b != index
        || branch.op != Op::JS_BR_CMP || branch.a != index || branch.target() != insn.pc
        || flags(branch.c) & !JS_BR_CMP_CONST != (JS_BR_CMP_LT << 1 | JS_BR_CMP_SENSE_BIT)
        || index == insn.a || (piece.constant.is_none() && (index == piece.slot || insn.a == piece.slot))
    {
        return Ok(false);
    }
    let bound = if flags(branch.c) & JS_BR_CMP_CONST != 0 {
        Operand::konst(rec, branch.b)?
    } else {
        if branch.b == insn.a || branch.b == index { return Ok(false); }
        Operand::reg(branch.b)
    };
    let (observed_index, observed_bound) = (rec.value(index), bound.value(rec));
    let a = Gc::<Str>::exact(left.value(rec)).expect("exact string");
    let b = Gc::<Str>::exact(piece.value(rec)).expect("exact string");
    if !observed_index.is_int() || !observed_bound.is_int()
        || observed_index.as_int() >= observed_bound.as_int()
        || string::len(b) > 32 || string::joins_surrogates(a, b) || string::joins_surrogates(b, b)
    {
        return Ok(false);
    }
    helpers::guard_unobserved_allocs(rec)?;
    let index_ref = rec.get(index)?;
    let end = bound.load(rec)?;
    let i = conv(rec, index_ref, IrType::INT, IrType::I64)?;
    let end = conv(rec, end, IrType::INT, IrType::I64)?;
    let zero = rec.ki64(0)?;
    let one = rec.ki64(1)?;
    let max = rec.ki64(128)?;
    let remaining = rec.emit(IrOp::SUB, IrType::I64, end.0, i.0)?;
    rec.guard(IrOp::GT, remaining, zero)?;
    let count = rec.emit(IrOp::MIN, IrType::I64, remaining.0, max.0)?;
    let offset = rec.emit(IrOp::SUB, IrType::I64, count.0, one.0)?;
    let advanced = rec.emit(IrOp::ADD, IrType::I64, i.0, offset.0)?;
    let advanced = i64_to_int(rec, advanced)?;
    let left = left.load(rec)?;
    let piece = piece.load(rec)?;
    let joined = helpers::call(rec, helpers::natives::JS_APPEND_REPEAT, &[left, piece, count])?;
    let joined = rec.emit(IrOp::UNBOX, IrType::STR.guarded(), joined.0, 0)?;
    rec.set(index, advanced);
    rec.set(insn.a, joined);
    Ok(true)
}

/// `x + y` of an exact str and a number (`text_first` when the str is `x`): an `int` through
/// the `js_concat_int` native, which writes the digits straight into the joined string, a
/// `flt` through `js_concat_float`; the result typed `str`. `None`, for the generic step,
/// unless the loaded number is typed `int` or `flt` and the str `str`.
fn concat_number(rec: &mut Recorder, x: Operand, y: Operand, text_first: bool) -> RecResult<Option<IrRef>> {
    let (text, number) = if text_first { (x, y) } else { (y, x) };
    if number.wide(rec) {
        return Ok(None);
    }
    let empty = text.constant.and_then(Gc::<Str>::exact).is_some_and(|s| string::len(s) == 0);
    let number = number.load(rec)?;
    if empty && let Some(cached) = access::cached_masked_int_str(rec, number)? {
        return Ok(Some(cached));
    }
    let text = text.load(rec)?;
    if rec.ty(text).base() != IrType::STR {
        return Ok(None);
    }
    let (helper, number) = match rec.ty(number).base() {
        IrType::INT => (helpers::natives::JS_CONCAT_INT, access::widen(rec, number)?),
        IrType::FLT => (helpers::natives::JS_CONCAT_FLOAT, number),
        _ => return Ok(None),
    };
    let number_first = rec.ki64(i64::from(!text_first))?;
    let joined = helpers::call(rec, helper, &[text, number, number_first])?;
    rec.emit(IrOp::UNBOX, IrType::STR.guarded(), joined.0, 0).map(Some)
}

/// `x op y` for `+ - * / % **` on numbers. Floats, including wide JS integers, keep their
/// representation in mixed arithmetic; this also preserves binary64 rounding and signed zero.
fn arithmetic(rec: &mut Recorder, insn: &Insn, op: u32, x: Operand, y: Operand) -> RecResult<IrRef> {
    let (vx, vy) = (x.value(rec), y.value(rec));
    let (rx, ry) = (x.load(rec)?, y.load(rec)?);
    if vx.is_int() && vy.is_int() && rec.ty(rx) == IrType::INT && rec.ty(ry) == IrType::INT {
        let (a, b) = (vx.as_int(), vy.as_int());
        match op {
            JS_OP_ADD | JS_OP_SUB | JS_OP_MUL => return int_arithmetic(rec, op, rx, ry, a, b),
            JS_OP_MOD => {
                let ry = super::divisor::speculate(rec, insn, ry, vy)?;
                return int_remainder(rec, rx, ry, a, b);
            }
            _ => {}
        }
    }
    if op == JS_OP_MOD {
        return float_remainder(rec, insn, rx, ry, vx, vy);
    }
    if op == JS_OP_POW {
        return arith::js_pow(rec, rx, ry, (vx, vy));
    }
    let fx = arith::to_flt(rec, rx)?;
    let fy = arith::to_flt(rec, ry)?;
    match op {
        JS_OP_ADD => rec.emit(IrOp::ADD, IrType::FLT, fx.0, fy.0),
        JS_OP_SUB => rec.emit(IrOp::SUB, IrType::FLT, fx.0, fy.0),
        JS_OP_MUL => rec.emit(IrOp::MUL, IrType::FLT, fx.0, fy.0),
        // IEEE division: `x / 0` is an infinity or `NaN`, no guard.
        JS_OP_DIV => rec.emit(IrOp::DIV, IrType::FLT, fx.0, fy.0),
        _ => unreachable!("JS arithmetic opcode"),
    }
}

/// Floating JS `%`: specialize loaded divisors when binary64 arithmetic gives the exact
/// remainder. A hot failed divisor guard disables speculation at this site.
fn float_remainder(
    rec: &mut Recorder,
    insn: &Insn,
    x: IrRef,
    y: IrRef,
    vx: Value,
    vy: Value,
) -> RecResult<IrRef> {
    let number = |v: Value| if v.is_int() { v.as_int() as f64 } else { v.as_f64() };
    let (a, b) = (number(vx), number(vy));
    let integer = rec.ty(x) == IrType::INT;
    let x = arith::to_flt(rec, x)?;
    let magnitude = b.abs();
    if a.abs() < magnitude {
        // Includes signed zero and finite % infinity; an unordered comparison exits.
        let y = arith::to_flt(rec, y)?;
        let ax = rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?;
        let ay = rec.emit(IrOp::ABS, IrType::FLT, y.0, 0)?;
        rec.guard(IrOp::LT, ax, ay)?;
        return Ok(x);
    }

    let pow2 = super::divisor::power_of_two(magnitude);
    let exact_integer = magnitude >= 1.0
        && magnitude.is_finite()
        && magnitude.trunc() == magnitude
        && a.abs() < EXACT_NUMBER_LIMIT_F64
        && a.trunc() == a;
    if !a.is_finite()
        || a == 0.0
        || !(pow2 || exact_integer)
        || !super::divisor::guard_loaded(rec, insn, y, vy)?.is_const()
    {
        let y = arith::to_flt(rec, y)?;
        return helpers::call(rec, helpers::JS_FMOD, &[x, y]);
    }

    // Work on the magnitude; restoring the sign afterwards also produces negative zero.
    let zero = rec.kflt(0.0)?;
    let negative = a.is_sign_negative();
    rec.guard(if negative { IrOp::LT } else { IrOp::GT }, x, zero)?;
    let ax = if negative { rec.emit(IrOp::NEG, IrType::FLT, x.0, 0)? } else { x };
    if !integer {
        let limit = rec.kflt(if pow2 { f64::INFINITY } else { EXACT_NUMBER_LIMIT_F64 })?;
        rec.guard(IrOp::LT, ax, limit)?;
        if !pow2 {
            let truncated = rec.emit(IrOp::FPMATH, IrType::FLT, ax.0, crate::ir::ops::FPM_TRUNC)?;
            rec.guard(IrOp::EQ, ax, truncated)?;
        }
    }
    let divisor = rec.kflt(magnitude)?;
    let q = if pow2 {
        // Reciprocal scaling is exact unless it underflows, in which case truncation is zero.
        let reciprocal = rec.kflt(1.0 / magnitude)?;
        rec.emit(IrOp::MUL, IrType::FLT, ax.0, reciprocal.0)?
    } else {
        // With integer operands and ax < 2^53 the rounded quotient cannot cross an
        // integer boundary, and truncating it gives an exact product no greater than ax.
        rec.emit(IrOp::DIV, IrType::FLT, ax.0, divisor.0)?
    };
    let q = rec.emit(IrOp::FPMATH, IrType::FLT, q.0, crate::ir::ops::FPM_TRUNC)?;
    let product = rec.emit(IrOp::MUL, IrType::FLT, q.0, divisor.0)?;
    let r = rec.emit(IrOp::SUB, IrType::FLT, ax.0, product.0)?;
    if negative { rec.emit(IrOp::NEG, IrType::FLT, r.0, 0) } else { Ok(r) }
}

/// Every integer up to and including `2**53` is exactly representable as binary64.
const EXACT_NUMBER_LIMIT: i64 = 1 << 53;

/// The first magnitude outside the immediate payload. The negative endpoint itself is
/// representable as an immediate, while the positive endpoint is not.
const IMMEDIATE_LIMIT: i64 = Value::INT_MAX + 1;
const EXACT_NUMBER_LIMIT_F64: f64 = 9_007_199_254_740_992.0;

/// Signed addition, subtraction or multiplication of immediate operands. Do not let a
/// JS Number's wide integer representation escape as a Python big int in a slot.
fn int_arithmetic(
    rec: &mut Recorder,
    op: u32,
    x: IrRef,
    y: IrRef,
    a: i64,
    b: i64,
) -> RecResult<IrRef> {
    let int = IrType::INT.guarded();
    let (guarded, exact) = match op {
        JS_OP_ADD => (IrOp::ADDOV, Some(a + b)),
        JS_OP_SUB => (IrOp::SUBOV, Some(a - b)),
        _ => (IrOp::MULOV, a.checked_mul(b)),
    };
    if let Some(exact) = exact {
        if Value::int(exact).is_some() {
            if op != JS_OP_MUL {
                return rec.emit(guarded, int, x.0, y.0);
            }
            let zero = rec.kint(0)?;
            if exact == 0 && (a < 0 || b < 0) {
                let (negative, other) = if a < 0 { (x, y) } else { (y, x) };
                rec.guard(IrOp::LT, negative, zero)?;
                rec.guard(IrOp::EQ, other, zero)?;
                return rec.kflt(-0.0);
            }
            let product = rec.emit(guarded, int, x.0, y.0)?;
            if x == y || (x.is_const() && a > 0) || (y.is_const() && b > 0) {
                // A square is `-0` for no int, nor is a product with a positive constant
                // factor (its zero is `+0 * k`): no sign guard.
                return Ok(product);
            }
            // `-0` needs a zero product and a negative factor. Factors that are not negative
            // guard just that, which also holds for their zero products (`i & 15` times a
            // count); a product of a negative factor guards that it is not zero.
            if a >= 0 && b >= 0 {
                let either = rec.emit(IrOp::BOR, IrType::INT, x.0, y.0)?;
                rec.guard(IrOp::GE, either, zero)?;
            } else {
                rec.guard(IrOp::NE, product, zero)?;
            }
            return Ok(product);
        }
        if exact.unsigned_abs() <= EXACT_NUMBER_LIMIT.unsigned_abs() {
            let (x, y) = (access::widen(rec, x)?, access::widen(rec, y)?);
            // The sum or difference of two immediate payloads always fits in i64.
            let (ir, ty) = match op {
                JS_OP_ADD => (IrOp::ADD, IrType::I64),
                JS_OP_SUB => (IrOp::SUB, IrType::I64),
                _ => (IrOp::MULOV, IrType::I64.guarded()),
            };
            let wide = rec.emit(ir, ty, x.0, y.0)?;
            return wide_number(rec, wide, exact < 0, op == JS_OP_MUL);
        }
    }
    // A product outside the exact range must round as binary64. Keep this path
    // distinct from the immediate fast path (boxing is observable in Python).
    let (x, y) = (arith::to_flt(rec, x)?, arith::to_flt(rec, y)?);
    let product = rec.emit(IrOp::MUL, IrType::FLT, x.0, y.0)?;
    if (a < 0) != (b < 0) {
        let limit = rec.kflt(-EXACT_NUMBER_LIMIT_F64)?;
        rec.guard(IrOp::LE, product, limit)?;
    } else {
        let limit = rec.kflt(EXACT_NUMBER_LIMIT_F64)?;
        rec.guard(IrOp::GE, product, limit)?;
    }
    Ok(product)
}

/// Convert an exact wide integer result to its JS Number storage type, exiting if it now
/// fits in the immediate payload or (for multiplication) needs binary64 rounding.
fn wide_number(rec: &mut Recorder, wide: IrRef, negative: bool, check_exact: bool) -> RecResult<IrRef> {
    let sign = if negative { -1 } else { 1 };
    let immediate = rec.ki64(sign * IMMEDIATE_LIMIT)?;
    rec.guard(if negative { IrOp::LT } else { IrOp::GE }, wide, immediate)?;
    if check_exact {
        let limit = rec.ki64(sign * EXACT_NUMBER_LIMIT)?;
        rec.guard(if negative { IrOp::GE } else { IrOp::LE }, wide, limit)?;
    }
    conv(rec, wide, IrType::I64, IrType::FLT)
}

/// Truncated remainder on two immediate ints. Floor and truncation give the same
/// remainder when the operands have the same sign, so normalize the divisor's sign.
fn int_remainder(rec: &mut Recorder, x: IrRef, y: IrRef, a: i64, b: i64) -> RecResult<IrRef> {
    let zero = rec.kint(0)?;
    if b == 0 {
        rec.guard(IrOp::EQ, y, zero)?;
        return rec.kflt(f64::NAN);
    }
    rec.guard(if a < 0 { IrOp::LT } else { IrOp::GE }, x, zero)?;
    rec.guard(if b < 0 { IrOp::LT } else { IrOp::GT }, y, zero)?;
    let r = if (a < 0) == (b < 0) {
        rec.emit(IrOp::MOD, IrType::INT.guarded(), x.0, y.0)?
    } else {
        // Widen before negating: `-Value::INT_MIN` is not an immediate.
        let (x, y) = (access::widen(rec, x)?, access::widen(rec, y)?);
        let y = rec.emit(IrOp::NEG, IrType::I64, y.0, 0)?;
        let remainder = rec.emit(IrOp::MOD, IrType::I64.guarded(), x.0, y.0)?;
        // The magnitude is at most that of the dividend and the sign is unchanged.
        i64_to_int(rec, remainder)?
    };
    if a < 0 {
        if a % b == 0 {
            rec.guard(IrOp::EQ, r, zero)?;
            return rec.kflt(-0.0);
        }
        rec.guard(IrOp::NE, r, zero)?;
    }
    Ok(r)
}

/// `x op y` for `& | ^ << >> >>>` on numbers: `ToInt32` of each (`ToUint32` of a `>>>`
/// left operand), the operation on `i64`, the 32-bit result as an `int`.
fn bitwise(rec: &mut Recorder, op: u32, x: Operand, y: Operand) -> RecResult<IrRef> {
    let (rx, ry) = (x.load(rec)?, y.load(rec)?);
    let a = int32_input(rec, rx)?;
    let b = int32_input(rec, ry)?;
    let ir = match op {
        JS_OP_BITAND => Some(IrOp::BAND),
        JS_OP_BITOR => Some(IrOp::BOR),
        JS_OP_BITXOR => Some(IrOp::BXOR),
        _ => None,
    };
    if let Some(ir) = ir {
        let r = rec.emit(ir, IrType::I64, a.0, b.0)?;
        return int32_result(rec, r);
    }
    let mask = rec.ki64(31)?;
    let count = rec.emit(IrOp::BAND, IrType::I64, b.0, mask.0)?;
    match op {
        JS_OP_SHL => {
            let r = rec.emit(IrOp::BSHL, IrType::I64, a.0, count.0)?;
            int32_result(rec, r)
        }
        JS_OP_SHR => {
            let low = conv(rec, a, IrType::I64, IrType::I32)?;
            let signed = conv(rec, low, IrType::I32, IrType::I64)?;
            let r = rec.emit(IrOp::BSAR, IrType::I64, signed.0, count.0)?;
            i64_to_int(rec, r)
        }
        _ => {
            let low = conv(rec, a, IrType::I64, IrType::U32)?;
            let unsigned = conv(rec, low, IrType::U32, IrType::I64)?;
            let r = rec.emit(IrOp::BSHR, IrType::I64, unsigned.0, count.0)?;
            i64_to_int(rec, r)
        }
    }
}

// ── comparisons ─────────────────────────────────────────────────────────────────────

/// True for `!==` and `!=`.
const fn negated(op: u32) -> bool {
    matches!(op, JS_OP_SNE | JS_OP_ANE)
}

/// The numeric comparison of a `JS_OP_*` comparison.
const fn cmp_op(op: u32) -> CmpOp {
    match op {
        JS_OP_SNE | JS_OP_ANE => CmpOp::Ne,
        JS_OP_LT => CmpOp::Lt,
        JS_OP_LE => CmpOp::Le,
        JS_OP_GT => CmpOp::Gt,
        JS_OP_GE => CmpOp::Ge,
        _ => CmpOp::Eq,
    }
}

/// Compare the pieces of a dying concatenation instead of materializing it. A branch
/// must leave the temporary dead on both successors; every guard resumes at the join.
fn fused_concat_comparison(
    rec: &mut Recorder, insn: &Insn, op: u32, x: Operand, y: Operand,
) -> RecResult<bool> {
    let branch = insn.op == Op::JS_BR_CMP;
    let overwrites = (!branch).then_some(insn.a);
    let fresh = |operand: Operand| {
        if operand.constant.is_some() { return None; }
        let r = rec.peek(operand.slot)?;
        if branch { rec.take_fresh(r, insn.target(), None)?; }
        match rec.take_fresh(r, insn.next, overwrites)? {
            super::FreshKind::Concat { parts, len } => Some((parts, len)),
            _ => None,
        }
    };
    let ((parts, len), other, reversed) = if let Some(parts) = fresh(x) {
        (parts, y, false)
    } else if let Some(parts) = fresh(y) {
        (parts, x, true)
    } else {
        return Ok(false);
    };
    let (Some(a), Some(b)) = (Gc::<Str>::exact(x.value(rec)), Gc::<Str>::exact(y.value(rec))) else {
        return Ok(false);
    };
    if other.constant.is_none()
        && rec.peek(other.slot).is_some_and(|r| rec.fresh_start().is_some_and(|start| r >= start))
    {
        return Ok(false);
    }
    let cmp = cmp_op(op);
    let equality = matches!(cmp, CmpOp::Eq | CmpOp::Ne);
    let parts = &parts[..usize::from(len)];
    let regrouped = equality && len > 2;
    if regrouped && !access::concat_can_regroup(rec, parts) {
        return Ok(false);
    }
    let order = if equality {
        if string::eq(a, b) { core::cmp::Ordering::Equal } else { core::cmp::Ordering::Greater }
    } else {
        string::compare_utf16(a, b)
    };
    let holds = match cmp {
        CmpOp::Eq => order.is_eq(),
        CmpOp::Ne => order.is_ne(),
        CmpOp::Lt => order.is_lt(),
        CmpOp::Le => order.is_le(),
        CmpOp::Gt => order.is_gt(),
        CmpOp::Ge => order.is_ge(),
        _ => unreachable!("JavaScript comparison"),
    };
    let predicate = rec.fuse_previous(|rec| {
        helpers::guard_unobserved_allocs(rec)?;
        let empty = rec.kobj(access::runtime(rec).shared().consts.empty_str)?;
        let mut args = [empty; 6];
        for (out, &part) in args.iter_mut().zip(parts) {
            *out = access::concat_part(rec, part)?;
            if regrouped { access::guard_concat_decoded(rec, part, *out)?; }
        }
        args[4] = if let Some(value) = other.constant {
            rec.constant(value)?
        } else {
            access::concat_part(rec, super::ConcatPart::Reg(other.slot))?
        };
        args[5] = rec.ki64(i64::from(equality))?;
        let order = helpers::call(rec, helpers::natives::JS_CONCAT_COMPARE, &args)?;
        let zero = rec.ki64(0)?;
        let (a, b) = if reversed { (zero, order) } else { (order, zero) };
        if branch {
            rec.guard(arith::compare_guard(cmp, false, holds), a, b)?;
            Ok(None)
        } else {
            arith::numeric_predicate(rec, cmp, a, b).map(Some)
        }
    })?;
    if let Some(predicate) = predicate {
        rec.set(insn.a, predicate);
    } else {
        rec.scratch = known_compare(op, holds != negated(op));
        rec.pending = Pending::Js;
    }
    Ok(true)
}

/// The type guard of an operand of `JavaScript` type `t`: its typed ref, or `None` when the
/// trace cannot type it so.
fn guard_type(rec: &mut Recorder, operand: Operand, t: JsType) -> RecResult<Option<IrRef>> {
    if let Some(value) = operand.constant {
        return rec.constant(value).map(Some);
    }
    if t == JsType::Undefined {
        let r = rec.get_val(operand.slot)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::EQ, r, undefined)?;
        return Ok(Some(r));
    }
    let r = rec.get(operand.slot)?;
    let typed = match t {
        JsType::Number => matches!(rec.ty(r), IrType::INT | IrType::FLT),
        JsType::String => rec.ty(r) == IrType::STR,
        // A computed `BOOL` (a comparison's result) is a boolean as much as a constant one.
        JsType::Boolean => matches!(rec.ty(r), IrType::TRUE | IrType::FALSE | IrType::BOOL),
        JsType::Null => rec.ty(r) == IrType::NONE,
        JsType::BigInt if rec.ty(r) == IrType::OBJ => {
            if !r.is_const() {
                bigint::guard_class(rec, r)?;
            }
            true
        }
        JsType::BigInt => false,
        JsType::Object if rec.ty(r) == IrType::OBJ => {
            guard_not_primitive(rec, r, &PRIMITIVE_OBJS)?
        }
        JsType::Object => matches!(
            rec.ty(r),
            IrType::DICT | IrType::LIST | IrType::TUPLE | IrType::FUNC
        ),
        JsType::Undefined => false,
    };
    Ok(typed.then_some(r))
}

/// Prepares the comparison `op` (`JS_OP_SEQ..=JS_OP_GE`) of `x` and `y` for
/// [`guard_compare`]: numbers as `Numeric`, equal strs or objects as `Identity` (`x == y`
/// exactly when the operands are equal; a Symbol against anything under `===`), an outcome
/// the guarded types decide as `Known` (holding the comparison's result). `None` for the
/// coercions left to the runtime.
fn compare(rec: &mut Recorder, op: u32, x: Operand, y: Operand) -> RecResult<Option<Scratch>> {
    let (vx, vy) = (x.value(rec), y.value(rec));
    if number(vx) && number(vy) {
        let (rx, ry) = (x.load(rec)?, y.load(rec)?);
        let (rx, ry, flt) = arith::unify(rec, rx, ry)?;
        return Ok(Some(Scratch {
            x: rx,
            y: ry,
            mode: Mode::Numeric { flt },
        }));
    }
    if let Some(scratch) = bigint::compare(rec, op, x, y)? {
        return Ok(Some(scratch));
    }
    if matches!(op, JS_OP_LT | JS_OP_LE | JS_OP_GT | JS_OP_GE) && exact_str(vx) && exact_str(vy) {
        let (rx, ry) = (x.load(rec)?, y.load(rec)?);
        return super::str_order::compare(rec, (rx, vx), (ry, vy), Some(op)).map(Some);
    }
    if !matches!(op, JS_OP_SEQ | JS_OP_SNE | JS_OP_AEQ | JS_OP_ANE) {
        return Ok(None);
    }
    let (tx, ty) = (JsType::of(rec, vx), JsType::of(rec, vy));
    let strict = matches!(op, JS_OP_SEQ | JS_OP_SNE);
    if let Some(t) = tx.filter(|t| t.nullish()) {
        return nullish_compare(rec, op, x, t, y, ty);
    }
    if let Some(t) = ty.filter(|t| t.nullish()) {
        return nullish_compare(rec, op, y, t, x, tx);
    }
    if strict && let Some(scratch) = symbol_compare(rec, op, x, y)? {
        return Ok(Some(scratch));
    }
    let (Some(tx), Some(ty)) = (tx, ty) else {
        return Ok(None);
    };
    if tx != ty && !strict {
        // `1 == "1"`, `true == 1`, `obj == "x"`: conversions.
        return Ok(None);
    }
    // One object on both sides (`==` alike): the identity guard alone decides, `x` typed by
    // its load (no float, so no NaN). Neither side needs the header load proving it is no
    // primitive `obj`: a BigInt or Symbol equals itself as well.
    if tx == JsType::Object && vx == vy && x.constant.is_none() && y.constant.is_none() {
        let rx = rec.get(x.slot)?;
        let ry = rec.get_val(y.slot)?;
        if rx == ry {
            return Ok(Some(known_compare(op, true)));
        }
        return Ok(Some(Scratch {
            x: rec.boxed(rx)?,
            y: rec.boxed(ry)?,
            mode: Mode::Identity,
        }));
    }
    let (Some(rx), Some(ry)) = (guard_type(rec, x, tx)?, guard_type(rec, y, ty)?) else {
        return Ok(None);
    };
    if tx != ty {
        return Ok(Some(known_compare(op, false)));
    }
    Ok(Some(match tx {
        JsType::Boolean if fixed_bool(rec, rx) && fixed_bool(rec, ry) => known_compare(op, vx == vy),
        // A computed boolean (`/re/.test(s) !== flag`): booleans are equal exactly when they
        // are the same singleton.
        JsType::Boolean => Scratch {
            x: boxed_bool(rec, rx, vx)?,
            y: boxed_bool(rec, ry, vy)?,
            mode: Mode::Identity,
        },
        JsType::String => {
            let [x, y] = access::str_equal(rec, (rx, vx), (ry, vy))?;
            Scratch { x, y, mode: Mode::Identity }
        }
        // The same ref (`BindStart`'s list for its source): equal, nothing to guard.
        JsType::Object if rx == ry => known_compare(op, true),
        JsType::Object => Scratch {
            x: rec.boxed(rx)?,
            y: rec.boxed(ry)?,
            mode: Mode::Identity,
        },
        JsType::Number | JsType::Undefined | JsType::Null | JsType::BigInt => return Ok(None),
    }))
}

/// The strict comparison `op` of a Symbol with any value. A Symbol is strictly equal to
/// itself alone, so with one side guarded to be a Symbol the identity of the two words
/// decides, whatever the other side holds. `None` when neither operand is a Symbol.
fn symbol_compare(rec: &mut Recorder, op: u32, x: Operand, y: Operand) -> RecResult<Option<Scratch>> {
    let Some(class) = vm(rec).registered_type(&js_runtime::JS_SYMBOL_VALUE_TYPE) else {
        return Ok(None);
    };
    let symbol = |rec: &Recorder, operand: Operand| {
        let value = operand.value(rec);
        value.kind() == Kind::Obj && access::runtime(rec).type_of(value) == class
    };
    let (symbol, other) = if symbol(rec, x) {
        (x, y)
    } else if symbol(rec, y) {
        (y, x)
    } else {
        return Ok(None);
    };
    if other.wide(rec) {
        return Ok(Some(known_compare(op, false)));
    }
    let rs = symbol.load(rec)?;
    if rec.ty(rs) != IrType::OBJ {
        return Ok(None);
    }
    if !rs.is_const() {
        access::guard_type_is(rec, rs, class)?;
    }
    let ro = match other.constant {
        Some(value) => rec.constant(value)?,
        None => rec.get_val(other.slot)?,
    };
    if rs == ro {
        return Ok(Some(known_compare(op, true)));
    }
    // A typed word that is no generic object is no Symbol.
    if !matches!(rec.ty(ro), IrType::VAL | IrType::OBJ) {
        return Ok(Some(known_compare(op, false)));
    }
    Ok(Some(Scratch {
        x: rec.boxed(rs)?,
        y: rec.boxed(ro)?,
        mode: Mode::Identity,
    }))
}

/// Whether the boolean `r`'s value is fixed by its type (a constant or a guarded load).
fn fixed_bool(rec: &Recorder, r: IrRef) -> bool {
    matches!(rec.ty(r), IrType::TRUE | IrType::FALSE)
}

/// The boxed boolean `r` (recorded as `value`): the singleton when its type fixes it.
fn boxed_bool(rec: &mut Recorder, r: IrRef, value: Value) -> RecResult<IrRef> {
    if fixed_bool(rec, r) { rec.kval(value) } else { rec.boxed(r) }
}

/// An equality comparison settled by existing type or value guards.
fn known_compare(op: u32, equal: bool) -> Scratch {
    Scratch {
        x: IrRef::NONE_OPERAND,
        y: IrRef::NONE_OPERAND,
        mode: Mode::Known(equal != negated(op)),
    }
}

/// Comparing to nullish values never coerces the other operand. Guard the singleton
/// that fixes the comparison, but allow the other operand to change shape or type.
fn nullish_compare(
    rec: &mut Recorder,
    op: u32,
    nullish: Operand,
    t: JsType,
    other: Operand,
    other_type: Option<JsType>,
) -> RecResult<Option<Scratch>> {
    if guard_type(rec, nullish, t)?.is_none() {
        return Ok(None);
    }
    let loose = matches!(op, JS_OP_AEQ | JS_OP_ANE);
    if other.wide(rec) {
        return Ok(Some(known_compare(op, false)));
    }
    if loose && let Some(other_t) = other_type.filter(|t| t.nullish()) {
        return Ok(guard_type(rec, other, other_t)?.map(|_| known_compare(op, true)));
    }
    if other.constant.is_some() {
        return Ok(Some(known_compare(op, !loose && other_type == Some(t))));
    }
    let rhs = rec.get_val(other.slot)?;
    if !matches!(rec.ty(rhs), IrType::VAL | IrType::NONE) {
        return Ok(Some(known_compare(op, false)));
    }
    let rhs = rec.boxed(rhs)?;
    if loose {
        let null = rec.kval(Value::NONE)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::NE, rhs, null)?;
        rec.guard(IrOp::NE, rhs, undefined)?;
        return Ok(Some(known_compare(op, false)));
    }
    let singleton = rec.kval(nullish.value(rec))?;
    Ok(Some(Scratch {
        x: rhs,
        y: singleton,
        mode: Mode::Identity,
    }))
}

/// Guards that the comparison `op` prepared by [`compare`] has outcome `holds`.
fn guard_compare(rec: &mut Recorder, op: u32, holds: bool) -> RecResult<()> {
    let Scratch { x, y, mode } = rec.scratch;
    match mode {
        Mode::Known(known) if known == holds => Ok(()),
        Mode::Known(_) => Err(Abort("comparison outcome mismatch")),
        Mode::Numeric { flt } => rec.guard(arith::compare_guard(cmp_op(op), flt, holds), x, y),
        Mode::Identity => {
            let equal = holds != negated(op);
            rec.guard(if equal { IrOp::EQ } else { IrOp::NE }, x, y)
        }
        _ => Err(Abort("comparison without operands")),
    }
}

// ── truth ───────────────────────────────────────────────────────────────────────────

/// The `JavaScript` truth test of slot `slot`, or `None` when the runtime decides it.
fn truth(rec: &mut Recorder, slot: usize) -> RecResult<Option<Scratch>> {
    let value = rec.value(slot);
    let none = IrRef::NONE_OPERAND;
    let known = |truthy: bool| Scratch {
        x: none,
        y: none,
        mode: Mode::Known(truthy),
    };
    if value.is_undefined() {
        let r = rec.get_val(slot)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::EQ, r, undefined)?;
        return Ok(Some(known(false)));
    }
    if value.kind() == Kind::Special {
        return Ok(None);
    }
    if rec.holds_wide(slot) {
        return Ok(Some(Scratch {
            x: rec.get_val(slot)?,
            y: rec.ki64(0)?,
            mode: Mode::Test,
        }));
    }
    let r = rec.get(slot)?;
    let (x, y) = match rec.ty(r) {
        IrType::TRUE => return Ok(Some(known(true))),
        IrType::FALSE | IrType::NONE => return Ok(Some(known(false))),
        // Every object is true, an empty array or object included; a big int is nonzero.
        IrType::DICT | IrType::LIST | IrType::TUPLE | IrType::FUNC | IrType::BIGINT => {
            return Ok(Some(known(true)));
        }
        // Except a JS BigInt, a native `obj` that is falsy as `0n`.
        IrType::OBJ
            if !primitive_obj(rec, value, &BIGINT_OBJ)
                && guard_not_primitive(rec, r, &BIGINT_OBJ)? =>
        {
            return Ok(Some(known(true)));
        }
        IrType::OBJ => return bigint::truth(rec, slot),
        IrType::INT => (r, rec.kint(0)?),
        IrType::FLT => {
            return Ok(Some(Scratch {
                x: rec.emit(IrOp::ABS, IrType::FLT, r.0, 0)?,
                y: rec.kflt(0.0)?,
                mode: Mode::FloatTruth,
            }));
        }
        IrType::BOOL => {
            let int = conv(rec, r, IrType::BOOL, IrType::INT)?;
            (int, rec.kint(0)?)
        }
        IrType::STR => {
            if let Some(text) = join::known_text(rec, r) {
                return Ok(Some(known(string::len(text) != 0)));
            }
            let text = join::contents(rec, r);
            let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
            (len, rec.ki64(0)?)
        }
        _ => return Ok(None),
    };
    Ok(Some(Scratch {
        x,
        y,
        mode: Mode::Test,
    }))
}

/// Guards that the operand prepared by [`truth`] has truth `truthy`.
fn guard_truth(rec: &mut Recorder, truthy: bool) -> RecResult<()> {
    let Scratch { x, y, mode } = rec.scratch;
    match mode {
        Mode::Known(known) if known == truthy => Ok(()),
        Mode::Known(_) => Err(Abort("branch outcome mismatch")),
        Mode::Test => rec.guard(if truthy { IrOp::NE } else { IrOp::EQ }, x, y),
        Mode::FloatTruth => {
            // An exit resumes at the other branch, so the guard must accept every
            // value with this outcome, including both zero and NaN when false.
            rec.guard(if truthy { IrOp::GT } else { IrOp::ULE }, x, y)
        }
        _ => Err(Abort("truth test without an operand")),
    }
}

// ── unary operators ─────────────────────────────────────────────────────────────────

/// Guarded unary numeric input. The bitwise operator can use integer constants for
/// `null`, `undefined` and booleans, since its next step is ToInt32.
fn unary_number(rec: &mut Recorder, source: Operand, bitwise: bool) -> RecResult<Option<IrRef>> {
    let value = source.value(rec);
    if number(value) {
        return source.load(rec).map(Some);
    }
    if value.is_bool() {
        let x = source.load(rec)?;
        let int = match rec.ty(x) {
            IrType::TRUE => rec.kint(1)?,
            IrType::FALSE => rec.kint(0)?,
            IrType::BOOL => conv(rec, x, IrType::BOOL, IrType::INT)?,
            _ => return Ok(None),
        };
        return if bitwise {
            Ok(Some(int))
        } else {
            arith::to_flt(rec, int).map(Some)
        };
    }
    if let Some(t) = JsType::of(rec, value).filter(|t| t.nullish())
        && guard_type(rec, source, t)?.is_some()
    {
        if bitwise {
            return rec.kint(0).map(Some);
        }
        let n = if value.is_none() { 0.0 } else { f64::NAN };
        return rec.kflt(n).map(Some);
    }
    Ok(None)
}

fn sloppy_this(rec: &mut Recorder, slot: usize) -> RecResult<IrRef> {
    let observed = rec.value(slot);
    if js_runtime::is_js_object(observed) {
        let object = rec.get(slot)?;
        // An OBJ tag also holds heap primitives: Symbol and BigInt.
        if rec.ty(object).base() == IrType::OBJ {
            let class = access::runtime(rec).type_of(observed);
            access::guard_type_is(rec, object, class)?;
        }
        return Ok(object);
    }
    let receiver = rec.get_val(slot)?;
    let function = access::frame_function_ref(rec)?;
    let global = rec.emit(IrOp::FLOAD, IrType::VAL, function.0, Field::FuncBuiltins as u16)?;
    if receiver.is_const() && (observed.is_none() || observed.is_undefined()) {
        return Ok(global);
    }
    helpers::call(rec, members::JS_SLOPPY_THIS, &[receiver, global])
}

/// `JS_UNARY`: `R[A] = op R[B]`, the operator in C.
fn unary(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let source = Operand::reg(insn.b);
    let value = source.value(rec);
    let op = flags(insn.c);
    if op == compiler::opflags::JS_UNARY_SLOPPY_THIS {
        let result = sloppy_this(rec, insn.b)?;
        rec.set(insn.a, result);
        return Ok(());
    }
    // `typeof` and `ToString` retain their previous generic handling of Python wide ints.
    if source.wide(rec) && matches!(op, JS_UNARY_TYPEOF | JS_UNARY_TOSTRING) {
        return generic::callg(rec, insn);
    }
    if bigint::unary(rec, op, source, insn.a)? {
        return Ok(());
    }
    let r = match op {
        JS_UNARY_POS | JS_UNARY_TONUMERIC | JS_UNARY_NEG | JS_UNARY_BITNOT | JS_UNARY_INC
        | JS_UNARY_DEC => {
            let Some(x) = unary_number(rec, source, op == JS_UNARY_BITNOT)? else {
                return generic::callg(rec, insn);
            };
            match op {
                JS_UNARY_POS | JS_UNARY_TONUMERIC => x,
                JS_UNARY_NEG if rec.ty(x) == IrType::INT => {
                    let a = value.as_int();
                    if matches!(a, 0 | Value::INT_MIN) {
                        let k = rec.kint(a)?;
                        rec.guard(IrOp::EQ, x, k)?;
                        rec.kflt(-(a as f64))?
                    } else {
                        let zero = rec.kint(0)?;
                        rec.guard(IrOp::NE, x, zero)?;
                        rec.emit(IrOp::NEG, IrType::INT.guarded(), x.0, 0)?
                    }
                }
                JS_UNARY_NEG => rec.emit(IrOp::NEG, IrType::FLT, x.0, 0)?,
                JS_UNARY_BITNOT => {
                    let wide = int32_input(rec, x)?;
                    let inverted = rec.emit(IrOp::BNOT, IrType::I64, wide.0, 0)?;
                    int32_result(rec, inverted)?
                }
                _ => {
                    let (op, ir) = if op == JS_UNARY_INC {
                        (JS_OP_ADD, IrOp::ADD)
                    } else {
                        (JS_OP_SUB, IrOp::SUB)
                    };
                    if rec.ty(x) == IrType::INT {
                        let one = rec.kint(1)?;
                        int_arithmetic(rec, op, x, one, value.as_int(), 1)?
                    } else {
                        let one = rec.kflt(1.0)?;
                        rec.emit(ir, IrType::FLT, x.0, one.0)?
                    }
                }
            }
        }
        JS_UNARY_NOT | JS_UNARY_BOOL => {
            let Some(scratch) = truth(rec, insn.b)? else {
                return generic::callg(rec, insn);
            };
            rec.scratch = scratch;
            rec.pending = Pending::Js;
            return Ok(());
        }
        JS_UNARY_TYPEOF => {
            if !guard_typeof(rec, insn.b, value)? {
                return generic::callg(rec, insn);
            }
            rec.pending = Pending::Js;
            return Ok(());
        }
        JS_UNARY_TOSTRING if exact_str(value) => rec.get(insn.b)?,
        JS_UNARY_TOSTRING => {
            let Some(t) =
                JsType::of(rec, value).filter(|&t| t != JsType::Object && t != JsType::String)
            else {
                return generic::callg(rec, insn);
            };
            if value.is_int() || value.is_float() {
                rec.begin_run()?;
            }
            let Some(x) = guard_type(rec, Operand::reg(insn.b), t)? else {
                return generic::callg(rec, insn);
            };
            let boxed = rec.boxed(x)?;
            let text = helpers::call(rec, helpers::JS_TO_STRING, &[boxed])?;
            rec.emit(IrOp::UNBOX, IrType::STR.guarded(), text.0, 0)?
        }
        _ => return generic::callg(rec, insn),
    };
    rec.set(insn.a, r);
    Ok(())
}

/// Guards the operand's kind, and the class's callability when its tag alone is insufficient.
fn guard_typeof(rec: &mut Recorder, slot: usize, value: Value) -> RecResult<bool> {
    if value.kind() == Kind::Obj {
        // `obj` includes Python callables and noncallables. The unique type version
        // guards both the actual class and its potentially mutable `__call__` slot.
        let version = access::runtime(rec).type_of(value).version.get();
        if version == 0 {
            return Ok(false);
        }
        let object = rec.get(slot)?;
        access::guard_type_version(rec, object, version)?;
        return Ok(true);
    }
    if value.is_bigint() {
        rec.get(slot)?;
        return Ok(true);
    }
    let Some(t) = JsType::of(rec, value) else {
        return Ok(false);
    };
    Ok(guard_type(rec, Operand::reg(slot), t)?.is_some())
}

// ── properties and elements ─────────────────────────────────────────────────────────

/// The attribute name of `insn` (an `I_ATTR` operand in C), when it is an exact `str`.
fn attr_name(rec: &Recorder, insn: &Insn) -> Option<(Value, Gc<Str>)> {
    let name = rec.code().attr_sites().get(insn.c).map(|site| site.name)?;
    Gc::<Str>::exact(name).map(|text| (name, text))
}

/// True for the name `length`.
fn is_length(name: Gc<Str>) -> bool {
    string::narrow_units(&name) == Some(b"length".as_slice())
}

/// Whether `object` resolves `JS_GET_PROP`/`JS_SET_PROP` through Python's attribute protocol
/// (`attribute::getattr_opt` / `attribute::setattr`) rather than JS dict/array/str/primitive
/// or generator-prototype special cases. A JS `BigInt` starts at `BigInt.prototype`: the
/// generic step looks it up.
fn js_uses_py_attr(rec: &Recorder, object: Value) -> bool {
    object.is_heap()
        && !js_runtime::has_native_iterator_prototype(access::runtime(rec), object)
        && !is_native_function(object)
        && !object.is_str()
        && !object.is_bigint()
        && !primitive_obj(rec, object, &BIGINT_OBJ)
        && Gc::<Dict>::downcast(object).is_none()
        && Gc::<List>::exact(object).is_none()
        && AnyGen::downcast(object).is_none()
        && !js_runtime::uses_class_prototype_protocol(access::runtime(rec), object)
        && !js_runtime::uses_instance_descriptors(access::runtime(rec), object)
        && !js_runtime::reparented(access::runtime(rec), access::runtime(rec).type_of(object))
        && !js_runtime::native_expando_receiver(access::runtime(rec), object)
        && !typed_array::is_buffer_family(object)
}

/// Whether `object` is a native function whose own property dict precedes the
/// `Function.prototype` lookup.
fn is_native_function(object: Value) -> bool {
    Gc::<NativeFunction>::downcast(object).is_some()
}

/// Whether `object` is a JS callable (matches `js_runtime::is_callable`) that is not a class,
/// in which case `JS_LOAD_METHOD` consults `Function.prototype` before Python attributes.
fn js_checks_function_proto(rec: &Recorder, object: Value) -> bool {
    Gc::<Type>::downcast(object).is_none()
        && js_runtime::is_callable(access::runtime(rec), object)
}

/// The VM whose per-interpreter prototype roots are used by the current trace.
fn vm(rec: &Recorder) -> &VmThread {
    // SAFETY: recorded frames always belong to this runtime's live VM.
    unsafe { VmThread::from_rt_ref(access::runtime(rec)) }
}

/// The prototype where a property lookup on the array or primitive `object` starts, as the
/// VM's lookup chooses it (`Boolean.prototype` for a boolean); `None` for other values.
fn primitive_proto(rec: &Recorder, object: Value) -> Option<Value> {
    let vm = vm(rec);
    if Gc::<List>::exact(object).is_some() {
        Some(js_runtime::array_proto(vm))
    } else if exact_str(object) {
        Some(js_runtime::string_proto(vm))
    } else if number(object) || object.is_bigint() {
        Some(js_runtime::number_proto(vm))
    } else if object.is_bool() {
        Some(js_runtime::boolean_proto(vm))
    } else {
        None
    }
}

fn guard_identity(rec: &mut Recorder, lhs: IrRef, rhs: IrRef) -> RecResult<()> {
    let lhs = rec.boxed(lhs)?;
    let rhs = rec.boxed(rhs)?;
    rec.guard(IrOp::EQ, lhs, rhs)
}

/// An exact string key's content must match when the property name dictates which
/// operation to use (for example `arr["length"]` versus `arr["0"]`).
fn guard_key_name(rec: &mut Recorder, key: Operand) -> RecResult<()> {
    if key.constant.is_none() {
        let name = key.value(rec);
        let expected = rec.kobj(name)?;
        let actual = key.load(rec)?;
        let [x, y] = access::str_equal(rec, (actual, name), (expected, name))?;
        rec.guard(IrOp::EQ, x, y)?;
    }
    Ok(())
}

/// Proves absence on the live template rather than specializing the trace to one
/// receiver's shape. A collision or an unhashed string must take normal lookup.
///
/// The filter guard is speculative (`divisor::speculated_guard`): keys that vary at the
/// site collide with the template's keys for some hash seeds, and a hot collision exit
/// would leave the loop for a side trace on every such key. It refuses the site instead;
/// the root records again with the probe ([`guard_dict_presence`]).
fn guard_shape_miss(rec: &mut Recorder, receiver: IrRef, map: Gc<Dict>, key: Operand) -> RecResult<bool> {
    if !Gc::<Str>::exact(key.value(rec)).is_some_and(|text| dict::shape_excludes(map, text))
        || !super::divisor::allowed(rec.code().at(rec.pc).addr())
    {
        return Ok(false);
    }
    let zero = rec.ki64(0)?;
    access::guard_inline_template(rec, receiver)?;
    let owner = rec.emit(IrOp::FLOAD, IrType::OBJ.guarded(), receiver.0, Field::DictLiteralOwner as u16)?;
    let filter = rec.emit(IrOp::FLOAD, IrType::U16, owner.0, Field::FrozenKeyFilter as u16)?;
    let bits = conv(rec, filter, IrType::U16, IrType::I64)?;
    let name = key.load(rec)?;
    let hash = rec.emit(IrOp::FLOAD, IrType::I64, name.0, Field::StrHash as u16)?;
    let uncached = rec.ki64(-1)?;
    rec.guard(IrOp::NE, hash, uncached)?;
    let mask = rec.ki64(i64::from(u16::BITS - 1))?;
    let shift = rec.emit(IrOp::BAND, IrType::I64, hash.0, mask.0)?;
    let shifted = rec.emit(IrOp::BSHR, IrType::I64, bits.0, shift.0)?;
    let one = rec.ki64(1)?;
    let candidate = rec.emit(IrOp::BAND, IrType::I64, shifted.0, one.0)?;
    super::divisor::speculated_guard(rec, IrOp::EQ, candidate, zero)?;
    Ok(true)
}

/// Most slots of a [`guard_table_miss`] table (8-byte hashes).
const MISS_TABLE_MAX: usize = 256;

/// Proves a dynamic string key absent from a dict whose key set the trace fixes (a shape or
/// keys-version guard, invariant for a constant prototype or a loop-invariant receiver):
/// the recorder hashes the dict's keys into a table of their full hashes indexed by the low
/// bits, collision-free at a power-of-two size, empty slots `-1` (the uncached-hash
/// sentinel the key's own guard excludes). The key is absent when its slot holds another
/// hash: `and`, one load and a compare, no probe loop and no speculation. A key whose full
/// hash matches exits. Declines (`false`) for keys that are not exact hashed strs.
fn guard_table_miss(rec: &mut Recorder, receiver: IrRef, map: Gc<Dict>, key: Operand) -> RecResult<bool> {
    let Some(name) = Gc::<Str>::exact(key.value(rec)) else { return Ok(false) };
    let Some(wanted) = string::cached_hash(name) else { return Ok(false) };
    let rt = access::runtime_mut(rec);
    let mut hashes = Vec::with_capacity(dict::len(map));
    let mut cursor = 0;
    while let Some((k, _)) = dict::next_item(map, &mut cursor) {
        let Some(text) = Gc::<Str>::exact(k) else { return Ok(false) };
        hashes.push(string::hash(rt, text));
    }
    if hashes.contains(&wanted) || !access::specialize_dict_layout(rec, receiver, map) {
        return Ok(false);
    }
    let Some(size) = (3..=MISS_TABLE_MAX.trailing_zeros())
        .map(|bits| 1_usize << bits)
        .filter(|&size| size >= 2 * hashes.len())
        .find(|&size| {
            let mut used = vec![false; size];
            hashes.iter().all(|&h| !core::mem::replace(&mut used[h as usize & (size - 1)], true))
        })
    else {
        return Ok(false);
    };
    if !access::guard_dict_keys(rec, receiver, map)? {
        return Ok(false);
    }
    let mut table = vec![-1_i64; size];
    for &h in &hashes {
        table[h as usize & (size - 1)] = h;
    }
    let bytes = objects::bytes::new_zeroed(access::runtime_mut(rec), size * 8).map_err(|_| {
        access::runtime_mut(rec).clear_exception();
        Abort("absent-key table allocation")
    })?;
    // SAFETY: the fresh, unpublished bytes object holds `size * 8` zeroed payload bytes; its
    // payload is 8-aligned (a 32-byte header in a 16-byte granule).
    unsafe {
        core::ptr::copy_nonoverlapping(table.as_ptr().cast::<u8>(), objects::bytes::data_ptr(bytes), size * 8);
    }
    let owner = bytes.value(access::runtime(rec));
    let owner = rec.kobj(owner)?;
    let data = rec.emit(IrOp::FREF, IrType::PTR, owner.0, Field::BytesData as u16)?;
    let name = key.load(rec)?;
    let hash = rec.emit(IrOp::FLOAD, IrType::I64, name.0, Field::StrHash as u16)?;
    let uncached = rec.ki64(-1)?;
    rec.guard(IrOp::NE, hash, uncached)?;
    let mask = rec.ki64((size - 1) as i64)?;
    let index = rec.emit(IrOp::BAND, IrType::I64, hash.0, mask.0)?;
    let at = access::aref(rec, data, index)?;
    let stored = rec.emit(IrOp::XLOAD, IrType::I64, at.0, 3 | crate::ir::ops::XLOAD_READONLY)?;
    rec.guard(IrOp::NE, stored, hash)?;
    Ok(true)
}

/// A shape/keys-version guard fixes the answer to a constant-key probe and excludes
/// descriptor metadata. Otherwise re-probe without Python, distinguishing a genuine miss
/// from a lookup needing user code, after guarding that the dict has no metadata (which
/// could make a found key an accessor or replace the default prototype).
fn guard_dict_presence(
    rec: &mut Recorder,
    receiver: IrRef,
    map: Gc<Dict>,
    key: Operand,
    present: bool,
) -> RecResult<()> {
    if key.constant.is_some() && access::specialize_dict_layout(rec, receiver, map)
        && access::guard_dict_keys(rec, receiver, map)?
    {
        return Ok(());
    }
    if !present && key.constant.is_none() && guard_shape_miss(rec, receiver, map, key)? {
        return Ok(());
    }
    // A constant prototype with metadata was guarded accessor-free by `chain_property`.
    if dict::metadata(map).is_none() {
        access::guard_plain_js_dict(rec, receiver)?;
    }
    if let Some(slot) = key.key_slot() {
        if present {
            if access::js_own_probe(rec, map, receiver, key.value(rec), Some(slot), false)?.is_some() {
                return Ok(());
            }
        } else if guard_table_miss(rec, receiver, map, key)? || access::guard_dict_miss(rec, receiver, map, slot)? {
            return Ok(());
        }
    }
    let key = key.load(rec)?;
    let actual = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, key])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(if present { IrOp::NE } else { IrOp::EQ }, actual, missing)?;
    if present {
        let unsupported = rec.kval(Value::UNBOUND)?;
        rec.guard(IrOp::NE, actual, unsupported)?;
    }
    Ok(())
}

/// A small literal has fixed strings in its shared key template; the shape guard rules
/// out attached descriptors. Enumerations still create fresh, sinkable arrays, and a
/// descriptor loads the live value before constructing its fresh result.
pub(super) fn own_property(
    rec: &mut Recorder, kind: objects::Intrinsic, slot: usize, key: Option<usize>,
) -> RecResult<Option<IrRef>> {
    use objects::Intrinsic::{JsHasOwn, JsHasOwnProperty, JsOwnDescriptor, JsOwnSymbols};
    let object = rec.value(slot);
    if js_runtime::native_expando_receiver(access::runtime(rec), object) { return Ok(None); }
    if let Some(items) = Gc::<List>::exact(object) {
        return array_own_property(rec, kind, slot, items, key);
    }
    if matches!(kind, JsHasOwn | JsHasOwnProperty | JsOwnDescriptor)
        && let Some(key_slot) = key
        && let Some(text) = Gc::<Str>::exact(rec.value(key_slot))
        && js_runtime::ordinary_instance(access::runtime(rec), object)
    {
        let class = access::runtime(rec).type_of(object);
        if class.version.get() == 0 || js_runtime::uses_instance_descriptors(access::runtime(rec), object) {
            return Ok(None);
        }
        if let Some(index) = objects::attrs::key_index(class, text)
            && objects::instance::inline_value(object, index as u32).is_some()
        {
            guard_key_name(rec, Operand::reg(key_slot))?;
            let receiver = rec.get(slot)?;
            let value = access::inline_load(rec, receiver, object, class.version.get(), index as u32)?;
            return if kind == JsOwnDescriptor {
                reflected_data(rec, value, true).map(Some)
            } else { Ok(Some(IrBuf::kbool(true))) };
        }
    }
    let (map, receiver) = if let Some(map) = js_runtime::exact_property_dict(access::runtime(rec), object) {
        if object.is_obj() && map.ty().version.get() == 0 { return Ok(None) }
        (map, access::guard_dict(rec, slot, map)?)
    } else if let Some(map) = js_runtime::reflected_instance_storage(access::runtime(rec), object) {
        let class = access::runtime(rec).type_of(object);
        if class.version.get() == 0 { return Ok(None) }
        let receiver = rec.get(slot)?;
        access::guard_shape(rec, receiver, object, class.version.get())?;
        let field = rec.ki64(i64::from(class.layout().dict_field))?;
        let live = helpers::call(rec, helpers::ATTR_FIELD, &[receiver, field])?;
        (map, rec.emit(IrOp::UNBOX, IrType::DICT.guarded(), live.0, 0)?)
    } else { return Ok(None) };
    if matches!(kind, JsHasOwn | JsHasOwnProperty | JsOwnDescriptor) {
        let Some(key_slot) = key else { return Ok(None) };
        let name = rec.value(key_slot);
        if !exact_str(name) { return Ok(None) }
        let Some(found) = dict::lookup_fast(access::runtime(rec), map, name) else { return Ok(None) };
        if found.is_none() && js_runtime::is_builtins_dict(vm(rec), object) { return Ok(None) }
        let key = Operand::reg(key_slot);
        if !access::specialize_dict_layout(rec, receiver, map) {
            return Ok(None);
        }
        guard_key_name(rec, key)?;
        if !access::guard_dict_keys(rec, receiver, map)? { return Ok(None) }
        if kind != JsOwnDescriptor {
            return Ok(Some(IrBuf::kbool(found.is_some())));
        }
        if found.is_none() { return rec.kval(Value::UNDEFINED).map(Some) }
        let Some(value) = access::dict_versioned_get(rec, receiver, map, name)? else { return Ok(None) };
        return reflected_data(rec, value, true).map(Some);
    }
    if js_runtime::own_string_storage(access::runtime(rec), object).is_none()
        || !access::specialize_dict_layout(rec, receiver, map)
    {
        return Ok(None);
    }
    let mut keys = [Value::NONE; 16];
    let count = if kind == JsOwnSymbols {
        0
    } else {
        let Some(count) = js_runtime::small_string_keys(map, &mut keys) else { return Ok(None) };
        count
    };
    if !access::guard_dict_keys(rec, receiver, map)? { return Ok(None) }
    if count != 0 && map.shape.get() != 0 {
        // Equal shapes need not share the original Python string objects.
        let expected = rec.kobj(dict::inline_key_owner(map).expect("compact literal"))?;
        let owner = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::DictLiteralOwner as u16)?;
        guard_identity(rec, owner, expected)?;
    }
    // Globals and these prototypes have virtual own keys outside the table.
    for root in [&js_runtime::JS_BUILTINS_KEY, &js_runtime::JS_OBJECT_PROTO_KEY,
                 &js_runtime::JS_ARRAY_PROTO_KEY, &js_runtime::JS_STRING_PROTO_KEY, &js_runtime::JS_GENERATOR_PROTO_KEY] {
        let special = vm(rec).state(root);
        if special.is_heap() {
            let other = rec.kobj(special)?;
            rec.guard(IrOp::NE, receiver, other)?;
        }
    }
    let mut values = [IrRef::NONE; 16];
    for (out, &key) in values.iter_mut().zip(&keys[..count]) {
        *out = rec.kobj(key)?;
    }
    access::new_list(rec, &values[..count]).map(Some)
}

/// A writable data descriptor; array `length` alone isn't enumerable or configurable.
fn reflected_data(rec: &mut Recorder, value: IrRef, enumerable: bool) -> RecResult<IrRef> {
    let flags = IrBuf::kbool(enumerable);
    let mut fields = [(Value::NONE, value), (Value::NONE, IrBuf::kbool(true)), (Value::NONE, flags), (Value::NONE, flags)];
    for ((key, _), spelling) in fields.iter_mut().zip(["value", "writable", "enumerable", "configurable"]) {
        let rt = access::runtime_mut(rec);
        *key = objects::intern::intern_static(rt, spelling)
            .map_err(|_| { rt.clear_exception(); Abort("descriptor key allocation") })?;
    }
    super::fixed_dict::new(rec, &fields)
}

fn array_own_property(
    rec: &mut Recorder, kind: objects::Intrinsic, slot: usize, items: Gc<List>, key: Option<usize>,
) -> RecResult<Option<IrRef>> {
    use objects::Intrinsic::{JsHasOwn, JsHasOwnProperty, JsOwnDescriptor, JsOwnKeys, JsOwnSymbols};
    if items.header().aux() != 0 { return Ok(None) }
    let array = rec.get(slot)?;
    access::guard_dense_list(rec, array)?;
    if kind == JsOwnSymbols { return access::new_list(rec, &[]).map(Some) }
    let len = list_len(rec, array)?;
    if matches!(kind, JsHasOwn | JsHasOwnProperty | JsOwnDescriptor) {
        let Some(slot) = key else { return Ok(None) };
        let Some(text) = Gc::<Str>::exact(rec.value(slot)) else { return Ok(None) };
        guard_key_name(rec, Operand::reg(slot))?;
        let length = is_length(text);
        let index = js_runtime::canonical_index(rec.value(slot)).filter(|&i| i <= MAX_LIST_INDEX);
        let present = if length { true } else if let Some(i) = index {
            let pos = rec.ki64(i as i64)?;
            let hit = i < list::len(items);
            rec.guard(if hit { IrOp::ABC } else { IrOp::ULE }, len, pos)?;
            hit
        } else { false };
        if kind != JsOwnDescriptor { return Ok(Some(IrBuf::kbool(present))); }
        if !present { return rec.kval(Value::UNDEFINED).map(Some); }
        let value = if length { i64_to_int(rec, len)? } else {
            let pos = rec.ki64(index.expect("present element") as i64)?;
            let at = list_item(rec, array, len, pos)?;
            rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?
        };
        return reflected_data(rec, value, !length).map(Some);
    }
    let count = list::len(items);
    if count > 16 { return Ok(None) }
    let expected = rec.ki64(count as i64)?;
    rec.guard(IrOp::EQ, len, expected)?;
    let mut keys = [IrRef::NONE; 17];
    for (i, entry) in keys[..count].iter_mut().enumerate() {
        let rt = access::runtime_mut(rec);
        let key = objects::intern::intern_str(rt, &i.to_string())
            .map_err(|_| { rt.clear_exception(); Abort("array index name") })?;
        *entry = rec.kobj(key)?;
    }
    if kind == JsOwnKeys {
        let rt = access::runtime_mut(rec);
        let key = objects::intern::intern_static(rt, "length")
            .map_err(|_| { rt.clear_exception(); Abort("array length name") })?;
        keys[count] = rec.kobj(key)?;
    }
    access::new_list(rec, &keys[..count + usize::from(kind == JsOwnKeys)]).map(Some)
}

/// A traced property: actual recording-time data plus the live value. Presence-only
/// consumers inspect the outer `Option` and never load the stored value.
type Property = Option<(Value, IrRef)>;

/// Returns `None` for paths that may run user code or need a longer prototype walk,
/// `Some(None)` for a guarded miss, or a live value on a guarded hit. All checks before
/// falling back are read-only.
///
/// Rooted prototypes past the receiver may carry data-only descriptors (a default
/// `prototype`'s hidden `constructor`, a builtin prototype's non-enumerable methods): their
/// keys version is guarded ([`access::guard_descriptor_table`]), pinning the `[[Prototype]]`
/// override a miss follows (Generator.prototype's %IteratorPrototype%, an
/// `Object.setPrototypeOf` target) and, for a constant key, writable data. A dynamic key
/// needs every property writable data, except at `Object.prototype`, the chain's end, where
/// only an accessor would change a read.
fn chain_property(
    rec: &mut Recorder,
    mut object: Value,
    mut slot: Option<usize>,
    mut key: Operand,
    read: bool,
) -> RecResult<Option<Property>> {
    let object_proto = js_runtime::object_proto(vm(rec));
    let name = key.value(rec);
    for _ in 0..8 {
        if object.is_none() || object.is_undefined() || object.is_unbound() {
            return Ok(Some(None));
        }
        let rt = access::runtime(rec);
        let storage = if slot.is_some() {
            js_runtime::exact_property_dict(rt, object)
        } else {
            js_runtime::exact_js_dict(rt, object)
        };
        let Some(map) = storage else {
            return Ok(None);
        };
        let Some(found) = dict::lookup_fast(rt, map, name) else {
            return Ok(None);
        };
        if slot.is_some() && object.is_obj() && map.ty().version.get() == 0 {
            return Ok(None);
        }
        let mut override_proto = None;
        if dict::metadata(map).is_some() {
            // A hit in a mixed data/accessor prototype may still be plain data at this
            // particular name. Pin the live key before applying the constant-name proof;
            // dynamic misses retain their reusable absence guard.
            if key.constant.is_none() && slot.is_none() && found.is_some()
                && !js_runtime::raw_readable(rt, map) && exact_str(name)
            {
                guard_key_name(rec, key)?;
                key = Operand::name(name);
            }
            let rt = access::runtime(rec);
            if key.constant.is_none() {
                if object == object_proto && slot.is_none() {
                    // The chain's end: a dynamic key reads `Object.prototype` raw unless a
                    // guest installed an accessor there (which makes its keys version
                    // permanently uncacheable). Its attributes don't affect a read. Its
                    // intrinsic `__proto__` accessor is present: a miss's runtime presence
                    // guard exits on it, but a hit's raw read could land on it.
                    if dict::has_accessors(map) || (found.is_some() && !js_runtime::raw_readable(rt, map)) {
                        return Ok(None);
                    }
                    let receiver = rec.kobj(object)?;
                    let version = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::DictKeysVersion as u16)?;
                    let uncacheable = access::k32(rec, dict::KEYS_UNCACHEABLE)?;
                    rec.guard(IrOp::NE, version, uncacheable)?;
                } else {
                    // Elsewhere a dynamic key needs every property of the table's dict to be
                    // writable data (a builtin prototype's non-enumerable methods); the
                    // guarded keys version pins that and any `[[Prototype]]` override.
                    if !js_runtime::plain_writable(rt, map) {
                        return Ok(None);
                    }
                    let Some((_, proto)) = js_runtime::descriptor_table(rt, map, None) else {
                        return Ok(None);
                    };
                    override_proto = proto;
                    let receiver = rec.kobj(object)?;
                    if !access::guard_descriptor_table(rec, receiver, map)? {
                        return Ok(None);
                    }
                }
            } else {
                // A read of an accessor key needs its getter; a store over a present key
                // needs it writable data (`descriptor_table`).
                if read && found.is_some() && js_runtime::is_accessor(rt, map, name) {
                    return Ok(None);
                }
                let shadowed = (!read && found.is_some()).then_some(name);
                let Some((_, proto)) = js_runtime::descriptor_table(rt, map, shadowed) else {
                    return Ok(None);
                };
                override_proto = proto;
                let receiver = rec.kobj(object)?;
                if !access::guard_descriptor_table(rec, receiver, map)? {
                    return Ok(None);
                }
                if read && let Some(observed) = found {
                    let value = access::dict_versioned_get(rec, receiver, map, name)?;
                    return Ok(value.map(|value| Some((observed, value))));
                }
            }
        }
        if read && let Some(observed) = found {
            let value = if let Some(slot) = slot {
                access::dict_own_get(rec, slot, map, name, key.key_slot())?
            } else {
                let receiver = rec.kobj(object)?;
                access::dict_own_get_at(rec, receiver, map, name, key.key_slot())?
            };
            return Ok(Some(Some((observed, value))));
        }
        let receiver = if let Some(slot) = slot {
            access::guard_dict(rec, slot, map)?
        } else {
            rec.kobj(object)?
        };
        guard_dict_presence(rec, receiver, map, key, found.is_some())?;
        if let Some(observed) = found {
            return Ok(Some(Some((observed, IrRef::NONE_OPERAND))));
        }
        if let Some(proto) = override_proto {
            // The storage's guarded keys version pins the override (setting the
            // prototype re-versions it), as the VM's walk takes it first.
            object = proto;
        } else if object.is_obj() {
            // The receiver's type guard (or rooted constant) proves the JsProtoDict layout.
            // Guard the raw slot: an unbound link ends the walk just like null.
            let proto = map.fields().get(js_runtime::PROTO_FIELD as usize);
            let actual = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::DictPrototype as u16)?;
            let expected = rec.constant(proto)?;
            guard_identity(rec, actual, expected)?;
            object = proto;
        } else if object == object_proto {
            if slot.is_some() {
                let same = rec.kobj(object_proto)?;
                guard_identity(rec, receiver, same)?;
            }
            return Ok(Some(None));
        } else {
            object = object_proto;
        }
        // The previous link guard (or the VM's fixed Object.prototype root) pins
        // subsequent receivers to their rooted recording-time objects.
        slot = None;
    }
    Ok(None)
}

/// At a fixed-name bytecode site the property IC can inform the trace's choice
/// between a predicted entry and a probe. Computed keys have no such site.
fn named_site_property(rec: &mut Recorder, insn: &Insn, name: Value, text: Gc<Str>) -> RecResult<Option<IrRef>> {
    if let Some(map) = Gc::<Dict>::exact(rec.value(insn.b))
        && map.shape.strings() == 0
        && let Some(value) = access::predicted_named_entry(rec, insn, map, name)?
    {
        return Ok(Some(value));
    }
    named_property(rec, insn.b, Operand::name(name), text)
}

fn named_property(
    rec: &mut Recorder,
    slot: usize,
    mut key: Operand,
    text: Gc<Str>,
) -> RecResult<Option<IrRef>> {
    let object = rec.value(slot);
    let property_key = key.value(rec);
    if let Some(name) = string::narrow_units(&text)
        && let Some(value) = typed::metadata(rec, slot, object, property_key, name)?
    {
        guard_key_name(rec, key)?;
        return Ok(Some(value));
    }
    if let Some(class) = Gc::<Type>::downcast(object)
        && string::narrow_units(&text) == Some(b"prototype")
        && class.version.get() != 0
        && let Some(value) = js_runtime::data_prototype(access::runtime(rec), class)
    {
        guard_key_name(rec, key)?;
        let receiver = rec.get(slot)?;
        let ctor = rec.kobj(object)?;
        guard_identity(rec, receiver, ctor)?;
        let version = class.version.get();
        crate::deps::guard_version(rec, object, ctor, Field::TypeVersion, version, version)?;
        return rec.constant(value).map(Some);
    }
    if let Some(map) = projected_own_slot(rec, object, key) {
        return access::dict_own_get(rec, slot, map, key.value(rec), None).map(Some);
    }
    // A metadata-bearing ordinary object may simply lack this optional property.
    // Only a certified ordinary receiver inherits from the fixed Object.prototype.
    if let Some(name) = key.constant
        && let Some(map) = Gc::<Dict>::exact(object)
        && (map.shape.plain_table() || dict::metadata(map).is_some())
        && dict::lookup_fast(access::runtime(rec), map, name) == Some(None)
        && !js_runtime::is_builtins_dict(vm(rec), object)
    {
        let receiver = access::guard_dict(rec, slot, map)?;
        if access::ordinary_named_miss(rec, receiver, map, name)? {
            let proto = js_runtime::object_proto(vm(rec));
            let globals = rec.kobj(vm(rec).state(&js_runtime::JS_BUILTINS_KEY))?;
            rec.guard(IrOp::NE, receiver, globals)?;
            return match chain_property(rec, proto, None, key, true)? {
                Some(Some((_, value))) => Ok(Some(value)),
                Some(None) => rec.kval(Value::UNDEFINED).map(Some),
                None => Ok(None),
            };
        }
    }
    if let Some(map) = Gc::<Dict>::exact(object)
        && dict::metadata(map).is_some()
        && js_runtime::own_data(access::runtime(rec), object, key.value(rec)).is_some()
    {
        let name = key.value(rec);
        // A receiver sharing its layout's descriptors holds the value in its own word.
        if key.constant.is_some()
            && let Some(shared) = js_runtime::shared_slot(access::runtime(rec), object, name)
            && shared.word == js_runtime::SharedWord::Data
        {
            let at = access::shared_layout_slot(rec, slot, map, shared)?;
            return rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some);
        }
        let receiver = rec.get(slot)?;
        if (key.constant.is_some() || key.load(rec)?.is_const())
            && let Some(value) = access::dict_versioned_get(rec, receiver, map, name)?
        {
            return Ok(Some(value));
        }
        if key.constant.is_some()
            && let Some(bits) = vm::jit_api::js_cache::dict_data_bits(access::runtime(rec), object, name)
        {
            // Receivers of one key and descriptor layout share the trained entry.
            let receiver = rec.boxed(receiver)?;
            let bits = rec.ki64(bits.cast_signed())?;
            let name = rec.kobj(name)?;
            let name = rec.boxed(name)?;
            let value = helpers::call(rec, members::JS_DICT_DATA, &[receiver, bits, name])?;
            let missing = rec.kval(Value::MISSING)?;
            rec.guard(IrOp::NE, value, missing)?;
            return Ok(Some(value));
        }
        let name = key.load(rec)?;
        let value = helpers::call(rec, members::JS_OWN_DATA, &[receiver, name])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::NE, value, missing)?;
        return Ok(Some(value));
    }
    let property = if js_runtime::exact_property_dict(access::runtime(rec), object).is_some() {
        chain_property(rec, object, Some(slot), key, true)?
    } else if let Some(proto) = primitive_proto(rec, object) {
        if object.is_list() || object.is_str() {
            if js_runtime::canonical_index(key.value(rec)).is_some() {
                return indexed_read(rec, slot, object, key);
            }
            if !is_length(text) && !guard_no_array_properties(rec, slot, object, key.constant.map(|_| key.value(rec)))? {
                return Ok(None);
            }
            guard_key_name(rec, key)?;
            key = Operand::name(key.value(rec));
            if is_length(text) {
                let receiver = rec.get(slot)?;
                let len = if let Some(text) = Gc::<Str>::exact(object) {
                    str_len(rec, receiver, text)?
                } else {
                    list_len(rec, receiver)?
                };
                return i64_to_int(rec, len).map(Some);
            }
        }
        rec.get(slot)?;
        chain_property(rec, proto, None, key, true)?
    } else if js_runtime::arguments_items(access::runtime(rec), object).is_some() {
        if js_runtime::canonical_index(key.value(rec)).is_some() {
            return indexed_read(rec, slot, object, key);
        }
        if !is_length(text) {
            return Ok(None);
        }
        guard_key_name(rec, key)?;
        return arguments_read(rec, slot, object, None);
    } else if js_runtime::array_subclass_items(access::runtime(rec), object).is_some() {
        if js_runtime::canonical_index(key.value(rec)).is_some() {
            return indexed_read(rec, slot, object, key);
        }
        guard_key_name(rec, key)?;
        key = Operand::name(key.value(rec));
        if is_length(text) {
            // An array's own `length`, which nothing shadows.
            let receiver = typed_receiver(rec, slot, object)?;
            let len = list_len(rec, receiver)?;
            return i64_to_int(rec, len).map(Some);
        }
        array_subclass_property(rec, slot, object, key)?
    } else {
        return Ok(None);
    };
    match property {
        Some(Some((_, value))) => Ok(Some(value)),
        Some(None) => rec.kval(Value::UNDEFINED).map(Some),
        None => Ok(None),
    }
}

/// `Reflect.get(object, key)` with an ordinary data lookup or proven miss. In particular,
/// raw slots never bypass an accessor or a proxy trap.
pub(super) fn reflect_get(rec: &mut Recorder, object_slot: usize, key_slot: usize) -> RecResult<Option<IrRef>> {
    let name = rec.value(key_slot);
    let Some(text) = Gc::<Str>::exact(name) else { return Ok(None); };
    let object = rec.value(object_slot);
    let Some(map) = Gc::<Dict>::exact(object) else { return Ok(None) };
    if js_runtime::own_data(access::runtime(rec), object, name).is_none() {
        // Nothing except ordinary prototype lookup may synthesize the property.
        if dict::metadata(map).is_some() || js_runtime::is_builtins_dict(vm(rec), object) { return Ok(None); }
        let receiver = rec.get(object_slot)?;
        access::guard_plain_js_dict(rec, receiver)?;
        let globals = rec.kobj(vm(rec).state(&js_runtime::JS_BUILTINS_KEY))?;
        rec.guard(IrOp::NE, receiver, globals)?;
    }
    named_property(rec, object_slot, Operand::reg(key_slot), text)
}

/// A present constant string on a projected receiver with descriptor metadata:
/// all descriptors affect symbols alone. The named slot's guard pins that fact.
fn projected_own_slot(rec: &Recorder, object: Value, key: Operand) -> Option<Gc<Dict>> {
    let name = key.constant?;
    let rt = access::runtime(rec);
    let map = js_runtime::exact_js_dict(rt, object)?;
    (map.shape.strings() != 0 && dict::metadata(map).is_some() && name.is_str()
        && dict::lookup_fast(rt, map, name)?.is_some()).then_some(map)
}

fn dict_set(rec: &mut Recorder, insn: &Insn, key: Operand) -> RecResult<bool> {
    let object = rec.value(insn.b);
    if let Some(map) = projected_own_slot(rec, object, key) {
        access::dict_own_set(rec, insn, insn.b, map, key.value(rec), None, None)?;
        return Ok(true);
    }
    let Some(map) = js_runtime::exact_property_dict(access::runtime(rec), object) else {
        return Ok(false);
    };
    // An own miss can invoke an inherited setter or hit a read-only property.
    let inherited = if object.is_obj() {
        // A presence-only walk proves any found property is plain data, not a descriptor.
        if chain_property(rec, object, Some(insn.b), key, false)?.is_none() {
            return Ok(false);
        }
        None
    } else {
        // Guard the default prototype even when recording on the root itself:
        // a different exact receiver can reach the same trace.
        Some(js_runtime::object_proto(vm(rec)))
    };
    access::dict_own_set(rec, insn, insn.b, map, key.value(rec), key.key_slot(), inherited)?;
    Ok(true)
}

fn property_in(rec: &mut Recorder, insn: &Insn, key: Operand, rhs: Operand) -> RecResult<()> {
    if key.wide(rec) || rhs.wide(rec) {
        return generic::callg(rec, insn);
    }
    let object = rhs.value(rec);
    let name = key.value(rec);
    let mut present = None;
    if let Some(items) = Gc::<List>::exact(object) {
        // An own named property or a `[[Prototype]]` override precedes `Array.prototype`,
        // as for named reads.
        let plain = |rec: &mut Recorder| -> RecResult<bool> {
            Ok(rhs.constant.is_none() && guard_no_array_properties(rec, rhs.slot, object, None)?)
        };
        if let Some(index) = js_runtime::canonical_index(name) {
            let receiver = rhs.load(rec)?;
            let at = index_ref(rec, key, index)?;
            if guard_own_array_index(rec, items, receiver, at, index)? {
                present = Some(true);
            } else if plain(rec)? {
                let prototype = js_runtime::array_proto(vm(rec));
                present = indexed_proto_property(rec, prototype, at, index, false)?.map(|p| p.is_some());
            }
        } else if let Some(text) = Gc::<Str>::exact(name) {
            rhs.load(rec)?;
            if is_length(text) {
                guard_key_name(rec, key)?;
                present = Some(true);
            } else if plain(rec)? {
                guard_key_name(rec, key)?;
                let proto = js_runtime::array_proto(vm(rec));
                present = chain_property(rec, proto, None, Operand::name(name), false)?
                    .map(|p| p.is_some());
            }
        }
    } else if exact_str(name)
        && js_runtime::exact_property_dict(access::runtime(rec), object).is_some()
        && rhs.constant.is_none()
    {
        present = chain_property(rec, object, Some(rhs.slot), key, false)?.map(|p| p.is_some());
    }
    if let Some(present) = present {
        rec.set(insn.a, IrBuf::kbool(present));
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// The walk for dicts and arrays with ordinary storage. A dynamic first receiver
/// must prove its prototype; every further link is a rooted, guarded constant.
fn instance_chain(rec: &mut Recorder, lhs: Operand, target: Value) -> RecResult<Option<bool>> {
    let mut object = lhs.value(rec);
    let mut receiver = lhs.load(rec)?;
    let object_proto = js_runtime::object_proto(vm(rec));
    for _ in 0..8 {
        let next = if let Some(map) = js_runtime::exact_js_dict(access::runtime(rec), object) {
            if object.is_obj() {
                access::guard_type_is(rec, receiver, map.ty())?;
            }
            if object == object_proto {
                let expected = rec.kobj(object_proto)?;
                guard_identity(rec, receiver, expected)?;
                return Ok(Some(false));
            }
            let end = rec.kobj(object_proto)?;
            rec.guard(IrOp::NE, receiver, end)?;
            if dict::metadata(map).is_some() {
                let Some((_, proto)) = js_runtime::descriptor_table(access::runtime(rec), map, None) else {
                    return Ok(None);
                };
                if !access::guard_descriptor_table(rec, receiver, map)? { return Ok(None) }
                if let Some(proto) = proto {
                    proto
                } else if object.is_obj() {
                    return Ok(None);
                } else { object_proto }
            } else {
                access::guard_plain_js_dict(rec, receiver)?;
                if object.is_obj() {
                    let proto = map.fields().get(js_runtime::PROTO_FIELD as usize);
                    let link = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::DictPrototype as u16)?;
                    let expected = rec.constant(proto)?;
                    guard_identity(rec, link, expected)?;
                    proto
                } else { object_proto }
            }
        } else if let Some(items) = Gc::<List>::exact(object) {
            if list::js_properties(items).is_some() { return Ok(None) }
            let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
            let mask = access::k32(rec, objects::list::JS_PROPERTIES)?;
            let flag = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
            let zero = access::k32(rec, 0)?;
            rec.guard(IrOp::EQ, flag, zero)?;
            js_runtime::array_proto(vm(rec))
        } else { return Ok(None) };
        if next.is_none() || next.is_unbound() || next.is_undefined() { return Ok(Some(false)); }
        if next == target { return Ok(Some(true)); }
        object = next;
        receiver = rec.kobj(next)?;
    }
    Ok(None)
}

fn instanceof(rec: &mut Recorder, insn: &Insn, lhs: Operand, rhs: Operand) -> RecResult<()> {
    if lhs.wide(rec) || rhs.wide(rec) {
        return generic::callg(rec, insn);
    }
    let (value, ctor) = (lhs.value(rec), rhs.value(rec));
    // An elided throw's exception (jit.md §11) is no IR value: the construction the throw
    // dropped guarded its exact class, which answers for it. Anything that needs the object
    // itself takes the generic step, which gives the elision up.
    let elided = rec.elided_exception() == Some(value);
    if let Some(class) = Gc::<Type>::downcast(ctor) {
        let rt = access::runtime(rec);
        // A class with a `Symbol.hasInstance` method answers by calling it.
        if js_runtime::has_instance_override(rt, ctor) || class.version.get() == 0 {
            return generic::callg(rec, insn);
        }
        // A value with its own `[[Prototype]]` state answers by its JS prototype chain.
        let ordinary = js_runtime::instance_of_type(rt, value, class);
        let actual_version = (ordinary.is_some() && value.is_heap()).then(|| rt.type_of(value).version.get());
        let observed = if let Some(result) = ordinary {
            result
        } else if !elided
            && let Some(target) = js_runtime::cached_instance_target(rt, class)
            && let Some(result) = instance_chain(rec, lhs, target)?
        {
            result
        } else {
            return generic::callg(rec, insn);
        };
        for proto in [js_runtime::function_proto(vm(rec)), js_runtime::object_proto(vm(rec))] {
            let Some(map) = Gc::<Dict>::exact(proto) else { return generic::callg(rec, insn) };
            let map_ref = rec.kobj(proto)?;
            if !access::guard_descriptor_table(rec, map_ref, map)? {
                return generic::callg(rec, insn);
            }
        }
        if actual_version == Some(0) {
            return generic::callg(rec, insn);
        }
        let expected = rec.kobj(ctor)?;
        let callable = rhs.load(rec)?;
        guard_identity(rec, callable, expected)?;
        // Defining `Symbol.hasInstance` on the class (or a base) later changes its version.
        let version = class.version.get();
        crate::deps::guard_version(rec, ctor, expected, Field::TypeVersion, version, version)?;
        if !elided {
            let object = lhs.load(rec)?;
            if let Some(version) = actual_version {
                access::guard_type_version(rec, object, version)?;
            } else if value.kind() == Kind::Special {
                let expected = rec.kval(value)?;
                guard_identity(rec, object, expected)?;
            }
        }
        rec.set(insn.a, IrBuf::kbool(observed));
        return Ok(());
    }
    if !elided && js_runtime::instance_of_function_fast(access::runtime(rec), value, ctor).is_some() {
        let lhs = lhs.load(rec)?;
        let rhs = rhs.load(rec)?;
        let value = helpers::call(rec, members::JS_FUNCTION_INSTANCEOF, &[lhs, rhs])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::NE, value, missing)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// The largest array index (2^32 − 2): a larger index is an ordinary property, which the
/// VM stores without changing the length.
const MAX_LIST_INDEX: usize = 4_294_967_294;

fn list_len(rec: &mut Recorder, list: IrRef) -> RecResult<IrRef> {
    rec.emit(IrOp::FLOAD, IrType::I64, list.0, Field::ListLen as u16)
}

fn list_item(rec: &mut Recorder, list: IrRef, len: IrRef, index: IrRef) -> RecResult<IrRef> {
    rec.guard(IrOp::ABC, len, index)?;
    let items = rec.emit(IrOp::FLOAD, IrType::PTR, list.0, Field::ListItems as u16)?;
    access::aref(rec, items, index)
}

/// Guard the prototype result after an own indexed miss. In the usual case neither
/// prototype has indexed keys: their keys-version guards cover every index.
fn indexed_proto_property(
    rec: &mut Recorder,
    prototype: Value,
    index: IrRef,
    observed: usize,
    read: bool,
) -> RecResult<Option<Property>> {
    let root = js_runtime::object_proto(vm(rec));
    let mut indexed = false;
    for proto in [prototype, root] {
        let Some(storage) = Gc::<Dict>::exact(proto) else {
            return Ok(None);
        };
        if proto == prototype && dict::metadata(storage).is_some()
            && !js_runtime::descriptor_table(access::runtime(rec), storage, None)
                .is_some_and(|(_, parent)| parent.is_none_or(|parent| parent == root))
        {
            return Ok(None);
        }
        let mut cursor = 0;
        while let Some((name, _)) = dict::next_item(storage, &mut cursor) {
            if Gc::<Str>::exact(name).is_none() {
                // A symbol key (`Array.prototype[Symbol.unscopables]`) is never an index and
                // compares by identity; an arbitrary Python key can participate in
                // re-entrant equality.
                if js_runtime::napi_api::is_symbol(access::runtime(rec), name) {
                    continue;
                }
                return Ok(None);
            }
            if let Some(n) = js_runtime::canonical_index(name) {
                if n == observed {
                    let expected = rec.ki64(observed as i64)?;
                    rec.guard(IrOp::EQ, index, expected)?;
                    return chain_property(rec, prototype, None, Operand::name(name), read);
                }
                indexed = true;
            }
        }
        let receiver = rec.kobj(proto)?;
        if !access::guard_dict_keys(rec, receiver, storage)? {
            return Ok(None);
        }
    }
    if indexed {
        let expected = rec.ki64(observed as i64)?;
        rec.guard(IrOp::EQ, index, expected)?;
    }
    Ok(Some(None))
}

/// Return a traced inherited value or a guarded `undefined`, declining observable reads.
fn indexed_proto_read(
    rec: &mut Recorder,
    prototype: Value,
    index: IrRef,
    observed: usize,
) -> RecResult<Option<IrRef>> {
    match indexed_proto_property(rec, prototype, index, observed, true)? {
        Some(Some((_, value))) => Ok(Some(value)),
        Some(None) => rec.kval(Value::UNDEFINED).map(Some),
        None => Ok(None),
    }
}

/// Guard an array's observed `HasOwnProperty` result; its holes may change
/// independently of length. Sparse storage is never read using a dense item load.
fn guard_own_array_index(
    rec: &mut Recorder,
    items: Gc<List>,
    receiver: IrRef,
    index: IrRef,
    observed: usize,
) -> RecResult<bool> {
    let present = list::has_own_index(items, observed);
    if list::has_holes(items) {
        guard_holey_index(rec, items, receiver, index, observed)?;
    } else {
        access::guard_dense_elements(rec, receiver)?;
        let len = list_len(rec, receiver)?;
        rec.guard(if present { IrOp::ABC } else { IrOp::ULE }, len, index)?;
    }
    Ok(present)
}

/// Guards the own-index outcome `HasOwnProperty(index)` of the exact array `receiver` (`items`
/// now, with holes) for the item `observed` (`index`, an `i64` already guarded below
/// `u32::MAX`), whether it is present, without a call: that the array still has holes (only
/// then is its hole bitmap there), the index against the length and, within it, the item's
/// bit in the bitmap past the item capacity ([`list::BITMAP_PAST_CAP`]), set for a hole.
fn guard_holey_index(
    rec: &mut Recorder,
    items: Gc<List>,
    receiver: IrRef,
    index: IrRef,
    observed: usize,
) -> RecResult<bool> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
    let mask = access::k32(rec, list::JS_HOLES)?;
    let holes = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::NE, holes, zero)?;
    let len = list_len(rec, receiver)?;
    if observed >= list::len(items) {
        rec.guard(IrOp::ULE, len, index)?;
        return Ok(false);
    }
    rec.guard(IrOp::ABC, len, index)?;
    let six = rec.ki64(6)?;
    let word = rec.emit(IrOp::BSHR, IrType::I64, index.0, six.0)?;
    let at = hole_word(rec, receiver, list::BITMAP_PAST_CAP, word)?;
    let bits = rec.emit(IrOp::XLOAD, IrType::I64, at.0, access::XLOAD_WORD)?;
    // A raw shift counts modulo 64: the item's bit within its word.
    let shifted = rec.emit(IrOp::BSHR, IrType::I64, bits.0, index.0)?;
    let one = rec.ki64(1)?;
    let hole = rec.emit(IrOp::BAND, IrType::I64, shifted.0, one.0)?;
    let present = list::has_own_index(items, observed);
    let none = rec.ki64(0)?;
    rec.guard(if present { IrOp::EQ } else { IrOp::NE }, hole, none)?;
    Ok(present)
}

/// The address of the `u64` word `word` (an `i64` ref) words past `past` words past the item
/// capacity of the exact array `receiver` with holes: its hole count
/// ([`list::COUNT_PAST_CAP`], `word` zero) or a word of its hole bitmap
/// ([`list::BITMAP_PAST_CAP`]).
fn hole_word(rec: &mut Recorder, receiver: IrRef, past: usize, word: IrRef) -> RecResult<IrRef> {
    let base = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::ListItems as u16)?;
    let cap = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::ListCap as u16)?;
    let past = rec.ki64(past as i64)?;
    let first = rec.emit(IrOp::ADD, IrType::I64, cap.0, past.0)?;
    let word = rec.emit(IrOp::ADD, IrType::I64, first.0, word.0)?;
    let three = rec.ki64(3)?;
    let offset = rec.emit(IrOp::BSHL, IrType::I64, word.0, three.0)?;
    rec.emit(IrOp::ADD, IrType::PTR, base.0, offset.0)
}

/// Fills the hole at `index` (an `i64` ref the caller guarded a hole of the exact array
/// `receiver` with holes, and below its length) with `item` without a call, as
/// `list::set_item_unchecked` does: clears its bitmap bit and counts one hole less, under a
/// guard that another hole remains (filling the last one makes the array dense, which the
/// runtime records in its header), then stores the item behind the barrier.
fn fill_hole(rec: &mut Recorder, receiver: IrRef, index: IrRef, item: IrRef) -> RecResult<()> {
    let zero = rec.ki64(0)?;
    let counted = hole_word(rec, receiver, list::COUNT_PAST_CAP, zero)?;
    let count = rec.emit(IrOp::XLOAD, IrType::I64, counted.0, access::XLOAD_WORD)?;
    let one = rec.ki64(1)?;
    rec.guard(IrOp::LT, one, count)?;
    let six = rec.ki64(6)?;
    let word = rec.emit(IrOp::BSHR, IrType::I64, index.0, six.0)?;
    let at = hole_word(rec, receiver, list::BITMAP_PAST_CAP, word)?;
    let bits = rec.emit(IrOp::XLOAD, IrType::I64, at.0, access::XLOAD_WORD)?;
    // A raw shift counts modulo 64; the bit is set (a hole), so flipping it clears it.
    let bit = rec.emit(IrOp::BSHL, IrType::I64, one.0, index.0)?;
    let cleared = rec.emit(IrOp::BXOR, IrType::I64, bits.0, bit.0)?;
    let fewer = rec.emit(IrOp::SUB, IrType::I64, count.0, one.0)?;
    // No guard from here on: an exit must not see the fill half done. The caller's hole guard
    // already bounded the index by the length.
    let base = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::ListItems as u16)?;
    let slot = access::aref(rec, base, index)?;
    rec.emit(IrOp::ASTORE, IrType::NIL, slot.0, item.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, at.0, cleared.0)?;
    rec.emit(IrOp::XSTORE, IrType::NIL, counted.0, fewer.0)?;
    access::item_barrier(rec, receiver, index, item)
}

fn str_len(rec: &mut Recorder, source: IrRef, text: Gc<Str>) -> RecResult<IrRef> {
    if rec.ir().op(source) == IrOp::NEWSTRJOIN {
        // Every packed join unit is Latin-1, even when its length is computed at runtime.
        return rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16);
    }
    if let Some(known) = join::known_text(rec, source) {
        return rec.ki64(string::utf16_len(known) as i64);
    }
    if text.utf16_back().is_none() || super::format_length::is_js_plan(rec.ir(), source) {
        return helpers::call(rec, members::JS_UTF16_LEN, &[source]);
    }
    let src = join::contents(rec, source);
    utf16::length(rec, src)
}

/// The index, or a negative value for a non-index. Before using it, guard nonnegativity
/// or guard an unsigned in-bounds comparison (`ABC`), which excludes negative values too.
fn raw_index(rec: &mut Recorder, key: Operand, index: usize) -> RecResult<IrRef> {
    if key.constant.is_some() {
        return rec.ki64(index as i64);
    }
    let r = key.load(rec)?;
    let ty = rec.ty(r);
    if ty == IrType::INT {
        conv(rec, r, IrType::INT, IrType::I64)
    } else if ty == IrType::FLT {
        // Exact numeric conversion also accepts -0 as index zero.
        let int = rec.emit(IrOp::CONV, IrType::INT.guarded(), r.0, conv_mode(IrType::FLT, IrType::INT))?;
        conv(rec, int, IrType::INT, IrType::I64)
    } else {
        helpers::call(rec, members::JS_INDEX, &[r])
    }
}

fn guard_index(rec: &mut Recorder, raw: IrRef) -> RecResult<()> {
    // Unsigned comparison rejects both negative keys and names >= 2^32 - 1.
    let limit = rec.ki64(i64::from(u32::MAX))?;
    rec.guard(IrOp::ULT, raw, limit)
}

fn index_ref(rec: &mut Recorder, key: Operand, index: usize) -> RecResult<IrRef> {
    let raw = raw_index(rec, key, index)?;
    guard_index(rec, raw)?;
    Ok(raw)
}

fn indexed_read(
    rec: &mut Recorder,
    slot: usize,
    object: Value,
    key: Operand,
) -> RecResult<Option<IrRef>> {
    if js_runtime::arguments_items(access::runtime(rec), object).is_some() {
        let Some(index) = js_runtime::canonical_index(key.value(rec)) else { return Ok(None) };
        let index_ref = raw_index(rec, key, index)?;
        return arguments_read(rec, slot, object, Some((index, index_ref)));
    }
    // An instance of a class extending `Array` reads its own elements alike, under a guard
    // of its class; a miss would consult its class's prototypes, which only the
    // interpreter walks.
    let subclass = js_runtime::array_subclass_items(access::runtime(rec), object);
    let items = Gc::<List>::exact(object).or(subclass);
    let text = Gc::<Str>::exact(object);
    if items.is_none() && text.is_none() {
        return Ok(None);
    }
    let name = key.value(rec);
    let Some(index) = js_runtime::canonical_index(name) else {
        return Ok(None);
    };
    if subclass.is_some_and(|items| !list::has_own_index(items, index)) {
        return Ok(None);
    }
    let index_ref = raw_index(rec, key, index)?;
    let receiver = if subclass.is_some() { typed_receiver(rec, slot, object)? } else { rec.get(slot)? };
    if let Some(items) = items {
        if list::has_holes(items) && subclass.is_none() {
            guard_index(rec, index_ref)?;
            if guard_holey_index(rec, items, receiver, index_ref, index)? {
                let base = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::ListItems as u16)?;
                let at = access::aref(rec, base, index_ref)?;
                return rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some);
            }
        } else if list::has_holes(items) {
            guard_index(rec, index_ref)?;
            let found = helpers::call(rec, members::JS_LIST_OWN, &[receiver, index_ref])?;
            let missing = rec.kval(Value::MISSING)?;
            let present = list::has_own_index(items, index);
            rec.guard(if present { IrOp::NE } else { IrOp::EQ }, found, missing)?;
            if present {
                return Ok(Some(found));
            }
        } else {
            access::guard_dense_elements(rec, receiver)?;
            let len = list_len(rec, receiver)?;
            if index < list::len(items) {
                let at = list_item(rec, receiver, len, index_ref)?;
                return rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some);
            }
            guard_index(rec, index_ref)?;
            rec.guard(IrOp::ULE, len, index_ref)?;
        }
        // A miss goes on to the `[[Prototype]]`, which the array's JS properties may override.
        if !guard_no_array_properties(rec, slot, object, None)? {
            return Ok(None);
        }
        let prototype = js_runtime::array_proto(vm(rec));
        return indexed_proto_read(rec, prototype, index_ref, index);
    }
    let text = text.expect("indexed string");
    if index >= string::utf16_len(text) {
        guard_index(rec, index_ref)?;
        let len = str_len(rec, receiver, text)?;
        rec.guard(IrOp::ULE, len, index_ref)?;
        let prototype = js_runtime::string_proto(vm(rec));
        return indexed_proto_read(rec, prototype, index_ref, index);
    }
    if string::unit_width(text) == 1 {
        let source = join::contents(rec, receiver);
        let len = rec.emit(IrOp::FLOAD, IrType::I64, source.0, Field::StrLength as u16)?;
        return access::latin1_item_at(rec, source, len, index_ref).map(Some);
    }
    guard_index(rec, index_ref)?;
    let item = helpers::call(rec, members::JS_UTF16_ITEM, &[receiver, index_ref])?;
    rec.guard_accepted(item)?;
    Ok(Some(item))
}

/// A read of the `arguments` object `object` (slot `slot`) while it has no own-property
/// table: its `length` (`index` `None`), the list's, or the item at `index` (with its `i64`
/// ref) below it, under guards of its exact type, of the table's absence and of the bound.
/// `None`, with nothing emitted, for a table, or an index at or past the length (a miss
/// goes on to `Object.prototype`, which the interpreter walks).
fn arguments_read(
    rec: &mut Recorder,
    slot: usize,
    object: Value,
    index: Option<(usize, IrRef)>,
) -> RecResult<Option<IrRef>> {
    let rt = access::runtime(rec);
    let Some(items) = js_runtime::arguments_items(rt, object) else { return Ok(None) };
    if js_runtime::native_expando_storage(rt, object).is_some()
        || index.is_some_and(|(index, _)| index >= list::len(items))
    {
        return Ok(None);
    }
    let receiver = typed_receiver(rec, slot, object)?;
    if !access::guard_pristine_native(rec, slot, object)? {
        return Ok(None);
    }
    let len = list_len(rec, receiver)?;
    match index {
        None => i64_to_int(rec, len).map(Some),
        Some((_, index_ref)) => {
            let at = list_item(rec, receiver, len, index_ref)?;
            rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some)
        }
    }
}

fn typed_receiver(rec: &mut Recorder, slot: usize, object: Value) -> RecResult<IrRef> {
    let receiver = rec.get(slot)?;
    access::guard_type_is(rec, receiver, access::runtime(rec).type_of(object))?;
    Ok(receiver)
}

/// An exit at a dictionary read already rejected the parent's specialization.
/// Resolve the live key instead of pinning a second layout, leaving the other
/// side available for a different outcome (such as a different method callee).
fn polymorphic_read(rec: &mut Recorder, insn: &Insn, map: Gc<Dict>) -> RecResult<()> {
    if insn.op != Op::JS_GET_ELEM
        && let Some((name, _)) = attr_name(rec, insn)
        && shared_named_read(rec, insn, name)?
    {
        return Ok(());
    }
    let object = rec.value(insn.b);
    let key = if insn.op == Op::JS_GET_ELEM {
        Operand::reg(insn.c)
    } else if let Some((name, _)) = attr_name(rec, insn) {
        Operand::name(name)
    } else {
        return generic::callg(rec, insn);
    };
    let name = key.value(rec);
    let plain = dict::metadata(map).is_none();
    if !exact_str(name) || (object.is_obj() && map.ty().version.get() == 0) {
        return generic::callg(rec, insn);
    }
    let rt = access::runtime(rec);
    let lookup = if plain { dict::lookup_fast(rt, map, name) }
        else { js_runtime::own_data(rt, object, name).map(Some) };
    let Some(observed) = lookup else {
        // No data entry to resolve: an accessor's getter runs as a frame here as at any
        // other read, which the generic step would enter unrecorded.
        if insn.op == Op::JS_GET_PROP && own_getter_read(rec, insn, name)? {
            return Ok(());
        }
        return generic::callg(rec, insn);
    };
    let Some(observed) = observed else {
        // Misses at optional-field sites are often just as polymorphic as hits.
        // Never treat DICT_GET's refusal as absence: only DICT_LOOKUP distinguishes
        // an absent own key from a probe that requires a Python comparison.
        if !object.is_dict() || insn.op == Op::JS_LOAD_METHOD || js_runtime::is_builtins_dict(vm(rec), object)
        {
            return generic::callg(rec, insn);
        }
        let proto = js_runtime::object_proto(vm(rec));
        let Some(root) = Gc::<Dict>::exact(proto) else { return generic::callg(rec, insn) };
        if dict::lookup_fast(rt, root, name) != Some(None) {
            return generic::callg(rec, insn);
        }
        let receiver = access::guard_dict(rec, insn.b, map)?;
        access::guard_plain_js_dict(rec, receiver)?;
        let globals = rec.kobj(vm(rec).state(&js_runtime::JS_BUILTINS_KEY))?;
        rec.guard(IrOp::NE, receiver, globals)?;
        let actual_key = key.load(rec)?;
        let own = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, actual_key])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::EQ, own, missing)?;
        // No metadata on an exact dictionary means no prototype override.
        // The terminal Object.prototype is rooted. Its own miss must stay true
        // even if the program installs a getter while this trace is live.
        let base = rec.kobj(proto)?;
        guard_dict_presence(rec, base, root, key, false)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.set(insn.a, undefined);
        return Ok(());
    };
    let receiver = access::guard_dict(rec, insn.b, map)?;
    let key = key.load(rec)?;
    let lookup = if plain {
        access::guard_plain_js_dict(rec, receiver)?;
        helpers::DICT_GET
    } else {
        // A descriptor may change from data to accessor without changing the key.
        members::JS_OWN_DATA
    };
    let value = helpers::call(rec, lookup, &[receiver, key])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, value, missing)?;
    if insn.op == Op::JS_LOAD_METHOD {
        let callee = guard_method_callee(rec, value, observed)?;
        let second = if js_runtime::binds_receiver(observed) { receiver } else { rec.kval(Value::NO_SELF)? };
        rec.set(insn.a, callee);
        rec.set(insn.a + 2, second);
    } else {
        rec.set(insn.a, value);
    }
    Ok(())
}

/// A fixed name on a megamorphic site. The helper reads live dictionary layers
/// and returns `MISSING` before any accessor or proxy call.
fn shared_named_read(rec: &mut Recorder, insn: &Insn, name: Value) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let Some(observed) = js_runtime::named_property(access::runtime_mut(rec), object, name) else {
        return Ok(false);
    };
    if insn.op == Op::JS_LOAD_METHOD && Gc::<Function>::exact(observed).is_none() {
        return Ok(false);
    }
    let receiver = access::value_ref(rec, insn.b)?;
    let value = if let Some(read) = compact_named_read(rec, insn.b, name, observed)? {
        read
    } else {
        let key = rec.kobj(name)?;
        let value = helpers::call(rec, members::JS_NAMED_PROPERTY, &[receiver, key])?;
        rec.guard_accepted(value)?;
        value
    };
    if insn.op == Op::JS_LOAD_METHOD {
        let callee = guard_method_callee(rec, value, observed)?;
        let second = if js_runtime::binds_receiver(observed) { receiver } else { rec.kval(Value::NO_SELF)? };
        rec.set(insn.a, callee);
        rec.set(insn.a + 2, second);
    } else {
        rec.set(insn.a, value);
    }
    Ok(true)
}

fn compact_named_read(rec: &mut Recorder, slot: usize, name: Value, observed: Value) -> RecResult<Option<IrRef>> {
    let object = rec.value(slot);
    let Some(map) = Gc::<Dict>::exact(object) else { return Ok(None); };
    let Some(text) = Gc::<Str>::exact(name) else { return Ok(None); };
    if map.shape.strings() == 0 { return Ok(None); }
    let rt = access::runtime(rec);
    let Some(own) = dict::shared_string_index(rt, map, text) else { return Ok(None); };
    let root = js_runtime::object_proto(vm(rec));
    let terminal = if own.is_none() {
        if !observed.is_undefined() || js_runtime::is_builtins_dict(vm(rec), object) {
            return Ok(None);
        }
        let Some(proto) = Gc::<Dict>::exact(root) else { return Ok(None); };
        if dict::lookup_fast(rt, proto, name) != Some(None) || dict::keys_version(access::runtime_mut(rec), proto) == 0 {
            return Ok(None);
        }
        Some(proto)
    } else {
        None
    };
    let Some((indices, max_shape)) = dict::compact_named_indices(access::runtime(rec), text) else {
        return Ok(None);
    };
    let receiver = access::guard_dict(rec, slot, map)?;
    let external = map.shape.strings() & dict::DictShape::EXTERNAL_VALUES != 0;
    let value = access::projected_compact_slot(rec, receiver, indices, max_shape, own.is_some(), external)?;
    if let Some(proto) = terminal {
        let receiver = rec.get(slot)?;
        let globals = rec.kobj(vm(rec).state(&js_runtime::JS_BUILTINS_KEY))?;
        rec.guard(IrOp::NE, receiver, globals)?;
        let base = rec.kobj(root)?;
        access::guard_dict_keys(rec, base, proto)?;
        return rec.kval(Value::UNDEFINED).map(Some);
    }
    Ok(value)
}

fn disabled_named_site(rec: &Recorder, insn: &Insn) -> bool {
    rec.code().attr_sites().get(insn.c).is_some_and(|site| {
        site.state.counter == vm::quicken::DISABLED && (site.state.respecs != 0 || site.state.misses != 0)
    })
}

/// The live property IC already contains the polymorphic data/absence plan. Leave
/// untrained, getter and proxy sites to their normal lowering. Never cache its result.
fn cached_property_read(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let code = rec.code();
    let Some(site) = code.attr_sites().get(insn.c) else { return Ok(false) };
    if vm::jit_api::js_cache::get_prop_hit(access::runtime(rec), site, rec.value(insn.b)).is_none() {
        return Ok(false);
    }
    rec.kobj(code.value(access::runtime(rec)))?;
    let site = access::kptr(rec, core::ptr::from_ref(site).addr())?;
    let receiver = access::value_ref(rec, insn.b)?;
    let value = helpers::call(rec, members::JS_PROPERTY_IC, &[site, receiver])?;
    rec.guard_accepted(value)?;
    rec.set(insn.a, value);
    Ok(true)
}

/// `R[A] = R[B][sym]` on an exact plain dict: one probe of the live receiver's table
/// (`js_runtime::plain_symbol_own`), never a recorded entry position, so receivers of every
/// shape share the trace. An own miss reads `undefined` when `Object.prototype` lacks the
/// key, pinned by its keys version; otherwise the helper declines a miss.
fn plain_symbol_read(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let root = vm(rec).state(&js_runtime::JS_OBJECT_PROTO_KEY);
    let rt = access::runtime(rec);
    let key = rec.value(insn.c);
    let object = rec.value(insn.b);
    if !js_runtime::ordinary_symbol_key(rt, key) {
        return Ok(false);
    }
    let Some(own) = js_runtime::plain_symbol_own(rt, object, key, true) else { return Ok(false) };
    let root = Gc::<Dict>::exact(root)
        .filter(|&root| {
            dict::lookup_fast(rt, root, key) == Some(None)
                && (dict::metadata(root).is_none()
                    || matches!(js_runtime::descriptor_table(rt, root, None), Some((_, None))))
        });
    if own.is_none() && root.is_none() {
        return Ok(false);
    }
    let miss_ok = if let Some(root) = root {
        let version = dict::keys_version(access::runtime_mut(rec), root);
        if version == 0 {
            false
        } else {
            let constant = rec.kobj(root.value(access::runtime(rec)))?;
            access::guard_keys_version(rec, constant, Some(root), version)?;
            true
        }
    } else {
        false
    };
    if own.is_none() && !miss_ok {
        return Ok(false);
    }
    let actual = access::value_ref(rec, insn.c)?;
    super::calls::guard_identity(rec, actual, key)?;
    let receiver = access::value_ref(rec, insn.b)?;
    // An own entry is read in the trace, the receiver guarded another object than the
    // builtins namespace (whose entries may be lazy imports), as the helper declines it.
    if own.is_some()
        && let Some(map) = Gc::<Dict>::exact(object)
    {
        let builtins = vm(rec).state(&js_runtime::JS_BUILTINS_KEY);
        if object != builtins {
            if !builtins.is_unbound() {
                let builtins = rec.kval(builtins)?;
                rec.guard(IrOp::NE, receiver, builtins)?;
            }
            if let Some(value) = access::symbol_entry(rec, map, receiver, key)? {
                rec.set(insn.a, value);
                return Ok(true);
            }
        }
    }
    let miss = rec.ki64(i64::from(miss_ok))?;
    let value = helpers::call(rec, members::JS_DICT_SYMBOL, &[receiver, actual, miss])?;
    rec.guard_accepted(value)?;
    rec.set(insn.a, value);
    Ok(true)
}

/// `JS_GET_PROP`: `R[A] = R[B].name`.
fn get_prop(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if super::iter_first::consume(rec, insn)? { return Ok(()); }
    if super::split_count::js_consume(rec, insn)? { return Ok(()); }
    if super::slice_use::consume_length(rec, insn)? { return Ok(()); }
    let object = rec.value(insn.b);
    let Some((name, text)) = attr_name(rec, insn) else {
        return generic::callg(rec, insn);
    };
    if regexp_match::get_prop(rec, insn, text)? { return Ok(()); }
    if is_length(text)
        && let Some(receiver) = rec.peek(insn.b)
        && let Some(super::FreshKind::Concat { parts, len }) =
            rec.take_fresh(receiver, insn.next, Some(insn.a))
    {
        let length = rec.fuse_previous(|rec| {
            helpers::guard_unobserved_allocs(rec)?;
            let mut length = rec.ki64(0)?;
            for &source in &parts[..usize::from(len)] {
                let part = access::concat_part(rec, source)?;
                let n = if let Some(text) = join::known_text(rec, part) {
                    rec.ki64(string::utf16_len(text) as i64)?
                } else if let super::ConcatPart::Reg(slot) = source
                    && Gc::<Str>::exact(rec.value(slot)).is_some_and(|text| text.utf16_back().is_none())
                {
                    helpers::call(rec, members::JS_UTF16_LEN, &[part])?
                } else {
                    utf16::length(rec, part)?
                };
                length = rec.emit(IrOp::ADD, IrType::I64, length.0, n.0)?;
            }
            i64_to_int(rec, length)
        })?;
        rec.set(insn.a, length);
        return Ok(());
    }
    if disabled_named_site(rec, insn) && shared_named_read(rec, insn, name)? { return Ok(()); }
    if let Some((_, value)) = namespace_local_entry(rec, insn.b, object, name)? {
        rec.set(insn.a, value);
        return Ok(());
    }
    if let Some((_, value)) = function_own_entry(rec, insn.b, object, name)? {
        rec.set(insn.a, value);
        return Ok(());
    }
    if access::js_class_static(rec, insn, text, false)? { return Ok(()); }
    if class_getter_read(rec, insn, text)? { return Ok(()); }
    if access::regexp_last_index(rec, insn, name)? { return Ok(()); }
    if array_own_data(rec, insn, name)? { return Ok(()); }
    if access::native_own_entry(rec, insn, name, false)? { return Ok(()); }
    if access::native_own_data(rec, insn, name)? { return Ok(()); }
    if let Some(value) = named_site_property(rec, insn, name, text)? {
        rec.set(insn.a, value);
        return Ok(());
    }
    // The pristine receiver has no own `size`; replacing the class descriptor
    // or subsequently attaching a property table invalidates the lookup.
    if string::narrow_units(&text) == Some(b"size")
        && js_runtime::uses_python_methods(access::runtime(rec), object)
        && let Ok(objects::attrs::LoadPlan::NativeGetter { type_version, descriptor }) =
            objects::attrs::probe_load(access::runtime_mut(rec), object, name)
        && type_version != 0
        && let Some(leaf) = js_runtime::JsLeaf::size_getter(descriptor)
        && leaf.accepts(access::runtime(rec), object, Value::UNDEFINED, Value::UNDEFINED)
        && access::js_table_fits(rec, leaf, object)
        && access::guard_pristine_native(rec, insn.b, object)?
    {
        let receiver = rec.get(insn.b)?;
        access::guard_type_version(rec, receiver, type_version)?;
        let value = match access::js_absent_table(rec, leaf, (Some(insn.b), object))? {
            Some(size) => rec.kint(size.as_int())?,
            None => {
                let table = access::js_table(rec, leaf, (Some(insn.b), object))?;
                access::js_table_len(rec, table)?
            }
        };
        rec.set(insn.a, value);
        return Ok(());
    }
    if js_uses_py_attr(rec, object) && access::js_load_attr(rec, insn, object)? {
        return Ok(());
    }
    if insn.form == Op::JS_GET_PROP_CACHED && cached_property_read(rec, insn)? {
        return Ok(());
    }
    if own_getter_read(rec, insn, name)? {
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// `R[A] = R[B].name` where the exact JS dict `R[B]` holds `name` as an own accessor, or
/// inherits it from its prototype (`js_runtime::proto_holder`), and the getter is a JS
/// function of at most `this` (`js_runtime::frame_getter`): the getter (found at every
/// execution in the value word of a receiver sharing its layout's descriptors,
/// `access::shared_layout_slot`, by
/// `js_dict_getter` or `js_proto_getter` at the trained entry and descriptor layout, else
/// by `js_own_getter`) runs as an inlined frame with `R[B]` as `this`. A nested
/// function is guarded by its code, not its identity: a literal's getter is a new closure in
/// each object. One with another getter, or none, exits.
fn own_getter_read(rec: &mut Recorder, insn: &Insn, name: Value) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let Some(getter) = js_runtime::read_js_getter(access::runtime(rec), object, name) else {
        return Ok(false);
    };
    let inherited = js_runtime::own_getter(access::runtime(rec), object, name).is_none();
    // A receiver sharing its layout's descriptors keeps the getter in its own value word,
    // or a `(getter, setter)` pair: no helper finds it.
    let own_word = if inherited { None } else {
        js_runtime::shared_slot(access::runtime(rec), object, name)
            .filter(|shared| shared.word != js_runtime::SharedWord::Data)
            .zip(Gc::<Dict>::exact(object))
    };
    let bits = if own_word.is_some() {
        None
    } else if inherited {
        // No untrained form: the helper proves the receiver's miss and the holder's entry.
        let Some(bits) = vm::jit_api::js_cache::proto_getter_bits(access::runtime(rec), object, name) else {
            return Ok(false);
        };
        Some(bits)
    } else {
        vm::jit_api::js_cache::dict_getter_bits(access::runtime(rec), object, name)
    };
    let word = match own_word {
        Some((shared, map)) => {
            let at = access::shared_layout_slot(rec, insn.b, map, shared)?;
            Some(access::accessor_word_getter(rec, at, shared.word == js_runtime::SharedWord::Pair)?)
        }
        None => None,
    };
    let receiver = access::value_ref(rec, insn.b)?;
    let found = if let Some(word) = word {
        word
    } else {
        let key = rec.kobj(name)?;
        let key = rec.boxed(key)?;
        // Receivers of one key and descriptor layout share the trained entry.
        if let Some(bits) = bits {
            let bits = rec.ki64(bits.cast_signed())?;
            let helper = if inherited { members::JS_PROTO_GETTER } else { members::JS_DICT_GETTER };
            helpers::call(rec, helper, &[receiver, bits, key])?
        } else {
            helpers::call(rec, members::JS_OWN_GETTER, &[receiver, key])?
        }
    };
    let args = js_runtime::getter_args(getter, &receiver);
    let nested = getter.code().has_flags(compiler::CodeFlags::NESTED);
    let value = getter.value(access::runtime(rec));
    if nested {
        // Each object's getter is a closure of its own, which nothing has called yet.
        let function = super::calls::guard_linked_closure(rec, found, getter.code())?;
        rec.push_above_closure_frame(value, function, args, AboveResult::Write(insn.a))?;
    } else {
        // One function per evaluation of its module: its identity is the cheaper guard.
        let expected = rec.kobj(value)?;
        let expected = rec.boxed(expected)?;
        rec.guard(IrOp::EQ, found, expected)?;
        rec.push_above_frame(value, args, AboveResult::Write(insn.a))?;
    }
    Ok(true)
}

/// `JS_GET_PROP` of a constructor's own accessor (`js_runtime::class_static_accessor`, the
/// interpreter's class-getter plan) whose getter is a native declared a leaf that takes no
/// `this`: one call of its body. The class's identity and version pin the accessor object,
/// whose getter is guarded as well (the object's own `__init__` can replace it). `false`,
/// with nothing emitted, for an accessor with any other getter or none: only a leaf is known
/// to run no guest code under the frames the trace inlined.
fn class_getter_read(rec: &mut Recorder, insn: &Insn, name: Gc<Str>) -> RecResult<bool> {
    let rt = access::runtime(rec);
    let object = rec.value(insn.b);
    let Some(accessor) = js_runtime::class_static_accessor(rt, object, name) else {
        return Ok(false);
    };
    let field = objects::descr::PROPERTY_GETTER_FIELD as u32;
    let getter = js_runtime::accessor_getter(accessor);
    // An adapted getter (a JS function behind its `this` adapter) is not the held word.
    let (Some(capacity), true) = (
        access::instance_fields(rt, accessor, field),
        objects::descr::cached_getter(accessor) == Some(getter)
            && objects::descr::native_def(getter).is_some_and(|def| !def.js_receiver && def.leaf.is_some()),
    ) else {
        return Ok(false);
    };
    let Some(receiver) = access::heap_ref(rec, insn.b)? else { return Ok(false); };
    let class = Gc::<Type>::downcast(object).expect("a constructor's accessor");
    let class = access::guard_class_version(rec, receiver, object, class.version.get())?;
    access::guard_type_is(rec, class, rt.ty(objects::BuiltinType::Type))?;
    let holder = rec.kobj(accessor)?;
    let at = access::field_ref(rec, holder, capacity, field)?;
    let found = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let expected = rec.kobj(getter)?;
    let expected = rec.boxed(expected)?;
    rec.guard(IrOp::EQ, found, expected)?;
    let Some(value) = super::calls::leaf_getter(rec, getter)? else {
        return Err(Abort("class getter without a leaf body"));
    };
    rec.set(insn.a, value);
    Ok(true)
}

/// `JS_SET_PROP`: `R[B].name = R[A]`.
fn set_prop(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    if rec.code().is_field_site(insn.c) {
        // A class field definition: only a plain own store lowers (its plans never run a
        // setter); the interpreter's handler defines the field over anything intercepting.
        if js_uses_py_attr(rec, object) && access::js_store_attr(rec, insn, object)? {
            return Ok(());
        }
        return generic::callg(rec, insn);
    }
    if let Some((name, _)) = attr_name(rec, insn)
        && access::regexp_last_index(rec, insn, name)?
    {
        return Ok(());
    }
    if let Some((name, _)) = attr_name(rec, insn)
        && (access::native_own_entry(rec, insn, name, false)? || dict_set(rec, insn, Operand::name(name))?)
    {
        return Ok(());
    }
    if let Some((_, text)) = attr_name(rec, insn)
        && is_length(text)
        && let Some(items) = Gc::<List>::exact(object)
        && list_length_store(rec, insn, items)?
    {
        return Ok(());
    }
    if js_uses_py_attr(rec, object) && access::js_store_attr(rec, insn, object)? {
        return Ok(());
    }
    if let Some((name, _)) = attr_name(rec, insn)
        && js_runtime::error_store_candidate(access::runtime(rec), object, name)
    {
        // A store adding a plain own property to an error (`this.name = …` in a class
        // extending `Error`); the leaf declines before any effect otherwise.
        let receiver = rec.get(insn.b)?;
        let receiver = rec.boxed(receiver)?;
        let value = rec.get(insn.a)?;
        let value = rec.boxed(value)?;
        let key = rec.kobj(name)?;
        let done = helpers::call(rec, helpers::constructors::JS_ADD_ERROR_PROPERTY, &[receiver, key, value])?;
        rec.guard_accepted(done)?;
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// `array.length = n` on the exact array `items` (in `R[B]`) for an int `n` that is a valid
/// length, through `js_list_resize`, under guards that the array has neither element
/// descriptors nor named properties (which `ArraySetLength` would consult) nor a lock (a
/// read-only length or element). `false`, emitting nothing, otherwise.
fn list_length_store(rec: &mut Recorder, insn: &Insn, items: Gc<List>) -> RecResult<bool> {
    let value = rec.value(insn.a);
    if !value.is_int() || !(0..=i64::from(u32::MAX)).contains(&value.as_int())
        || list::js_properties(items).is_some() || list::is_js_locked(items)
    {
        return Ok(false);
    }
    let length = rec.get(insn.a)?;
    if !matches!(rec.ty(length).base(), IrType::INT | IrType::VAL) {
        return Ok(false);
    }
    let length = access::slice_typed(rec, length, IrType::INT)?;
    let receiver = rec.get(insn.b)?;
    let receiver = access::slice_typed(rec, receiver, IrType::LIST)?;
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
    let mask = access::k32(rec, list::JS_PROPERTIES | list::JS_LOCKED)?;
    let flags = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::EQ, flags, zero)?;
    let length = conv(rec, length, IrType::INT, IrType::I64)?;
    let limit = rec.ki64(i64::from(u32::MAX))?;
    rec.guard(IrOp::ULE, length, limit)?;
    helpers::call(rec, members::JS_LIST_RESIZE, &[receiver, length])?;
    Ok(true)
}

/// Guard the receiver convention: a JS function's code fixes the convention for
/// every closure; other callable representations retain their identity guards.
pub(super) fn guard_method_callee(rec: &mut Recorder, callee: IrRef, observed: Value) -> RecResult<IrRef> {
    if !callee.is_const() && let Some(function) = Gc::<Function>::exact(observed)
        && function.code().has_flags(compiler::CodeFlags::JS)
    {
        return super::calls::guard_closure_code(rec, callee, function.code());
    }
    let expected = rec.constant(observed)?;
    guard_identity(rec, callee, expected)?;
    if let Some(function) = Gc::<Function>::exact(observed) {
        let version = function.version();
        if version == 0 {
            // Unversioned functions can still have __code__ replaced. Keep the old
            // code rooted so its address cannot be reused after a change.
            let code = function.code();
            rec.kobj(code.value(access::runtime(rec)))?;
            let old = access::kptr(rec, code.as_ptr() as usize)?;
            let current = rec.emit(IrOp::FLOAD, IrType::PTR, expected.0, Field::FuncCode as u16)?;
            rec.guard(IrOp::EQ, current, old)?;
        } else {
            crate::deps::guard_version(rec, observed, expected, Field::FuncVersion, version, version)?;
        }
    }
    Ok(expected)
}

/// Guards that the instance of a class extending `Array` (`receiver`, with list `items` at
/// record time) has no own property `key` besides its elements and `length`: no own property
/// storage (the header flag clear), or a plain one without `key`, read where it lies after
/// the `cap` item words (`List::properties_slot`). False when only the interpreter can tell
/// (a storage with descriptor metadata, or `key` present).
fn guard_array_lacks(rec: &mut Recorder, receiver: IrRef, items: Gc<List>, key: Value) -> RecResult<bool> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
    let mask = access::k32(rec, objects::list::JS_PROPERTIES)?;
    let flag = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let Some(storage) = list::js_properties(items) else {
        let zero = access::k32(rec, 0)?;
        rec.guard(IrOp::EQ, flag, zero)?;
        return Ok(true);
    };
    rec.guard(IrOp::EQ, flag, mask)?;
    let loaded = array_properties(rec, receiver)?;
    access::guard_dict_lacks(rec, loaded, storage, key)
}

/// The JS-properties object of the list `receiver`, whose header flag the caller guarded set:
/// the value where it lies after the `cap` item words (`List::properties_slot`).
fn array_properties(rec: &mut Recorder, receiver: IrRef) -> RecResult<IrRef> {
    let buffer = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::ListItems as u16)?;
    let cap = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::ListCap as u16)?;
    let three = rec.ki64(3)?;
    let bytes = rec.emit(IrOp::BSHL, IrType::I64, cap.0, three.0)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, buffer.0, bytes.0)?;
    rec.emit(IrOp::XLOAD, IrType::VAL, at.0, crate::ir::ops::XLOAD_VALUE | 3)
}

/// `R[A] = R[B].name` of an own named data property of an exact array (`match.index`,
/// `match.input`, `match.groups` of an `exec` result), as
/// `vm::jit_api::js_cache::array_data_bits` trains it: the list type, its JS-properties flag,
/// then the `js_native_data` leaf on the live properties object, which checks the trained
/// entry index, the name and its data attributes (`MISSING`, guarded, otherwise). Receivers
/// built the same way (every `exec` result) share the entry.
fn array_own_data(rec: &mut Recorder, insn: &Insn, name: Value) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let Some(bits) = vm::jit_api::js_cache::array_data_bits(access::runtime_mut(rec), object, name) else {
        return Ok(false);
    };
    let receiver = rec.get(insn.b)?;
    if rec.ty(receiver) != IrType::LIST {
        return Ok(false);
    }
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
    let mask = access::k32(rec, objects::list::JS_PROPERTIES)?;
    let flag = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    rec.guard(IrOp::EQ, flag, mask)?;
    let storage = array_properties(rec, receiver)?;
    let bits = rec.ki64(bits.cast_signed())?;
    let key = rec.kobj(name)?;
    let value = helpers::call(rec, members::JS_NATIVE_DATA, &[storage, bits, key])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, value, missing)?;
    rec.set(insn.a, value);
    Ok(true)
}

/// The named member `key` (a constant name) of an instance of a class extending `Array`
/// (`object`, in `slot`): not an own property ([`guard_array_lacks`]), then the prototype
/// views of its class, which the class version guard pins
/// ([`js_runtime::view_chain_member`]), then the prototype chain they lead to
/// (`Array.prototype`, guarded by [`chain_property`]). `None` when the trace cannot follow.
fn array_subclass_property(rec: &mut Recorder, slot: usize, object: Value, key: Operand) -> RecResult<Option<Property>> {
    let name = key.value(rec);
    // Elements and `length` are own properties the views never see.
    if js_runtime::canonical_index(name).is_some() || Gc::<Str>::exact(name).is_some_and(is_length) {
        return Ok(None);
    }
    let rt = access::runtime(rec);
    let Some(items) = js_runtime::array_subclass_items(rt, object) else { return Ok(None) };
    let class = rt.type_of(object);
    let Some((member, next)) = js_runtime::view_chain_member(access::runtime_mut(rec), class, name) else {
        return Ok(None);
    };
    let receiver = rec.get(slot)?;
    access::guard_type_version(rec, receiver, class.version.get())?;
    if !guard_array_lacks(rec, receiver, items, name)? {
        return Ok(None);
    }
    match member {
        Some(value) => {
            let loaded = rec.constant(value)?;
            Ok(Some(Some((value, loaded))))
        }
        None => chain_property(rec, next, None, key, true),
    }
}

/// An array's own named properties and `[[Prototype]]` override (its JS-properties slot)
/// precede `Array.prototype`: guard that the array in `slot` has none, or, for the constant
/// property `name`, none that shadows it (a plain properties table without `name`: the
/// token list of a Markdown lexer, which carries its `links` table, still finds `push` on
/// `Array.prototype`). `true` for other receivers; `false`, emitting nothing, when the recorded
/// array has them (or `name`, or descriptor metadata).
fn guard_no_array_properties(rec: &mut Recorder, slot: usize, object: Value, name: Option<Value>) -> RecResult<bool> {
    let Some(items) = Gc::<List>::exact(object) else { return Ok(true) };
    if list::js_properties(items).is_some() {
        let Some(name) = name.filter(|name| name.is_str()) else { return Ok(false) };
        let receiver = rec.get(slot)?;
        if rec.ty(receiver) != IrType::LIST {
            return Ok(false);
        }
        return guard_array_lacks(rec, receiver, items, name);
    }
    let receiver = rec.get(slot)?;
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
    let mask = access::k32(rec, objects::list::JS_PROPERTIES)?;
    let flag = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::EQ, flag, zero)?;
    Ok(true)
}

/// A compiled JS function's own properties and `[[Prototype]]` override precede
/// `Function.prototype` (`js_runtime::function_props`): before a method load takes
/// `Function.prototype`'s member, guard that the receiver `object` (`receiver`) has none of
/// those for `name`: no `__dict__`, or one without descriptor metadata (which holds a
/// `[[Prototype]]` override) and without the key. `false`, emitting nothing, when the
/// fast path cannot apply (`length`, `name` and `prototype` are virtual own properties).
fn guard_no_own_function_state(
    rec: &mut Recorder,
    receiver: IrRef,
    object: Value,
    name: Value,
    text: Gc<Str>,
) -> RecResult<bool> {
    let Some(function) = Gc::<Function>::exact(object) else { return Ok(true) };
    if !function.code().has_flags(compiler::CodeFlags::JS) {
        return Ok(true);
    }
    let virtual_key = string::narrow_units(&text)
        .is_some_and(|text| matches!(text, b"length" | b"name" | b"prototype"));
    let rt = access::runtime(rec);
    let Some(fields) = rt.fields(object) else { return Ok(false) };
    if virtual_key || fields.is_empty() {
        return Ok(false);
    }
    let offset = objects::layout::fields_offset(rt.type_of(object).layout().basic_size as usize);
    let Ok(word) = u16::try_from((offset - abi::GcHeader::SIZE) / 8) else { return Ok(false) };
    let observed = fields.get(0);
    let storage = Gc::<Dict>::exact(observed);
    if let Some(map) = storage
        && (dict::metadata(map).is_some() || dict::find_fast(access::runtime(rec), map, name).is_none_or(|found| found.is_some()))
    {
        return Ok(false);
    }
    let at = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, word)?;
    let loaded = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    if storage.is_none() {
        let expected = rec.kval(observed)?;
        rec.guard(IrOp::EQ, loaded, expected)?;
        return Ok(true);
    }
    // Still a dict (neither unbound nor `None`), whose header the metadata guard reads.
    let map = rec.emit(IrOp::UNBOX, IrType::DICT.guarded(), loaded.0, 0)?;
    access::guard_plain_js_dict(rec, map)?;
    let key = rec.kobj(name)?;
    let actual = helpers::call(rec, helpers::DICT_LOOKUP, &[loaded, key])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::EQ, actual, missing)?;
    Ok(true)
}

/// The own native method `name` of the exact dict `object` (slot `slot`) when the dict has
/// an embedded table, descriptor metadata and no string shape: a namespace such as `Math`,
/// whose `Symbol.toStringTag` and non-enumerable methods give it metadata. Its keys version
/// pins the entry, its attributes and the metadata (as `chain_property` pins a metadata-free
/// dict's), so the load is that guard and the entry's value, as before the tag. `None`,
/// emitting nothing, for anything else (JS methods keep the layout-generic `named_site_property`).
fn versioned_own_method(rec: &mut Recorder, slot: usize, object: Value, name: Value) -> RecResult<Option<(Value, IrRef)>> {
    let Some(map) = Gc::<Dict>::exact(object) else { return Ok(None) };
    if dict::metadata(map).is_none() || !map.has_embedded_table() || map.shape.get() != 0 {
        return Ok(None);
    }
    let Some(observed) = js_runtime::own_data(access::runtime(rec), object, name) else { return Ok(None) };
    if !is_native_function(observed) {
        return Ok(None);
    }
    let receiver = access::guard_dict(rec, slot, map)?;
    Ok(access::dict_versioned_get(rec, receiver, map, name)?.map(|value| (observed, value)))
}

/// Guards that a method lookup on the generator object `generator` (whose own table
/// `guard_pristine_native` excluded) starts at `%GeneratorPrototype%`: its function has
/// no property table, so a JS generator function's `prototype` was never made (the object
/// it would be has nothing of its own). `false` for an async generator, whose lookup starts
/// elsewhere, and for a function with a table (its `prototype` may be a changed object).
fn guard_generator_default_start(rec: &mut Recorder, receiver: IrRef, generator: AnyGen) -> RecResult<bool> {
    if generator.kind() == vm::generator::GenKind::AsyncGenerator {
        return Ok(false);
    }
    let rt = access::runtime(rec);
    let function = generator.func().value(rt);
    let Some(fields) = rt.fields(function) else { return Ok(false) };
    if fields.is_empty() {
        return Ok(false);
    }
    let observed = fields.get(0);
    if observed.is_heap() {
        return Ok(false);
    }
    let offset = objects::layout::fields_offset(rt.type_of(function).layout().basic_size as usize);
    let Ok(word) = u16::try_from((offset - abi::GcHeader::SIZE) / 8) else { return Ok(false) };
    let func = rec.emit(IrOp::FLOAD, IrType::FUNC, receiver.0, Field::GenFunc as u16)?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, func.0, word)?;
    let loaded = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let expected = rec.kval(observed)?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    Ok(true)
}

/// Guards that none of the function kinds' prototypes (`%GeneratorFunction.prototype%` and
/// its siblings) has the property `name`: a generator or async function at a site recorded
/// with an ordinary function (both pass the function type's guard) then finds the same
/// `Function.prototype` member. `false` when one has it or its keys cannot be guarded.
fn guard_function_kinds_lack(rec: &mut Recorder, name: Value) -> RecResult<bool> {
    let function_proto = js_runtime::function_proto(vm(rec));
    for proto in js_runtime::function_kind_protos(vm(rec)) {
        if proto.is_unbound() {
            continue;
        }
        let rt = access::runtime(rec);
        // Each is a prototype-linked dict (`JsProtoDict`) whose link is `Function.prototype`.
        let Some(map) = Gc::<Dict>::downcast(proto).filter(|_| proto.is_obj()) else { return Ok(false) };
        if map.fields().get(js_runtime::PROTO_FIELD as usize) != function_proto
            || dict::lookup_fast(rt, map, name).is_none_or(|found| found.is_some())
        {
            return Ok(false);
        }
        let receiver = rec.kobj(proto)?;
        if !access::guard_dict_keys(rec, receiver, map)? {
            return Ok(false);
        }
        let link = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::DictPrototype as u16)?;
        let expected = rec.constant(function_proto)?;
        guard_identity(rec, link, expected)?;
    }
    Ok(true)
}

/// A compiled JS function's own data property `name` (a static such as `Buffer.from`) for a
/// property or method load on the function in `slot` (`object`): the function fixed by identity,
/// the property storage it holds loaded and compared, the storage's keys version guarded, then
/// the live entry. The value seen and the entry's ref; `None`, emitting nothing, when
/// `js_runtime::function_own_slot` declines.
fn function_own_entry(
    rec: &mut Recorder,
    slot: usize,
    object: Value,
    name: Value,
) -> RecResult<Option<(Value, IrRef)>> {
    let rt = access::runtime(rec);
    let Some((map, index, observed)) = js_runtime::function_own_slot(rt, object, name) else {
        return Ok(None);
    };
    let Some(fields) = rt.fields(object) else { return Ok(None) };
    if fields.is_empty() || Gc::<Dict>::exact(fields.get(0)) != Some(map) {
        return Ok(None);
    }
    let offset = objects::layout::fields_offset(rt.type_of(object).layout().basic_size as usize);
    let Ok(word) = u16::try_from((offset - abi::GcHeader::SIZE) / 8) else { return Ok(None) };
    let version = dict::keys_version(access::runtime_mut(rec), map);
    if version == 0 {
        // A storage no keys version covers (one holding an accessor): the entry at its
        // trained index, checked on the live receiver.
        let metadata_keys = js_runtime::function_metadata_keys(access::runtime_mut(rec), object);
        let receiver = rec.get(slot)?;
        let receiver = rec.boxed(receiver)?;
        let index = rec.ki64(((u64::from(metadata_keys) << 32) | u64::from(index)).cast_signed())?;
        let key = rec.kobj(name)?;
        let key = rec.boxed(key)?;
        let value = helpers::call(rec, members::JS_FUNCTION_DATA, &[receiver, index, key])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::NE, value, missing)?;
        return Ok(Some((observed, value)));
    }
    let receiver = rec.get(slot)?;
    let expected = rec.kobj(object)?;
    guard_identity(rec, receiver, expected)?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, word)?;
    let loaded = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let storage = rec.kval(map.value(access::runtime(rec)))?;
    rec.guard(IrOp::EQ, loaded, storage)?;
    let live = access::versioned_entry(rec, map, version, index)?;
    Ok(Some((observed, live)))
}

/// The local export `name` of the module namespace in `slot` (`object`; `ns.f` of
/// `import * as ns`), read at every execution by `js_namespace_local` at the trained keys
/// versions and entry: the value seen and the entry's ref. `None`, emitting nothing, for any
/// other receiver or export (`js_runtime::local_export_slot`).
fn namespace_local_entry(
    rec: &mut Recorder,
    slot: usize,
    object: Value,
    name: Value,
) -> RecResult<Option<(Value, IrRef)>> {
    let Some((exports, env, index)) = js_runtime::local_export_slot(access::runtime_mut(rec), object, name) else {
        return Ok(None);
    };
    let Some(observed) = js_runtime::local_export(object, exports, env, index) else { return Ok(None) };
    let receiver = rec.get(slot)?;
    let receiver = rec.boxed(receiver)?;
    let keys = rec.ki64(((u64::from(env) << 32) | u64::from(exports)).cast_signed())?;
    let index = rec.ki64(i64::from(index))?;
    let value = helpers::call(rec, members::JS_NAMESPACE_LOCAL, &[receiver, keys, index])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, value, missing)?;
    Ok(Some((observed, value)))
}

/// The own `String.prototype` property `name` a method load on a string finds first, read
/// without guards (`None` when that dict needs a slower lookup).
pub(super) fn str_proto_method(rec: &Recorder, name: Value) -> Option<Value> {
    let rt = access::runtime(rec);
    let map = js_runtime::exact_js_dict(rt, js_runtime::string_proto(vm(rec)))?;
    dict::lookup_fast(rt, map, name)?
}

/// What `JS_LOAD_METHOD` guards for the method `name` of the exact str in `slot`, emitted
/// again for a fused group that dropped that load: the receiver's kind, the
/// `String.prototype` chain and the callee's identity. The typed receiver and the method
/// found; `None` when the chain takes more than guards.
pub(super) fn guard_str_method(
    rec: &mut Recorder,
    slot: usize,
    name: Value,
) -> RecResult<Option<(IrRef, Value)>> {
    let receiver = rec.get(slot)?;
    let proto = js_runtime::string_proto(vm(rec));
    let Some(Some((observed, callee))) = chain_property(rec, proto, None, Operand::name(name), true)? else {
        return Ok(None);
    };
    guard_method_callee(rec, callee, observed)?;
    Ok(Some((receiver, observed)))
}

/// `JS_LOAD_METHOD`: `R[A] = R[B].name`, `R[A+2] = receiver | NO_SELF`.
fn load_method(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let Some((name, text)) = attr_name(rec, insn) else {
        return generic::callg(rec, insn);
    };
    if disabled_named_site(rec, insn) && shared_named_read(rec, insn, name)? { return Ok(()); }
    if (object.is_list() || object.is_str())
        && (is_length(text) || js_runtime::canonical_index(name).is_some())
    {
        // Indexed or length properties win over the prototypes; ordinary methods
        // take the fast prototype path below.
        return generic::callg(rec, insn);
    }
    if let Some((observed, callee)) = namespace_local_entry(rec, insn.b, object, name)? {
        let expected = guard_method_callee(rec, callee, observed)?;
        let second = if js_runtime::binds_receiver(observed) { rec.get(insn.b)? } else { rec.kval(Value::NO_SELF)? };
        rec.set(insn.a, expected);
        rec.set(insn.a + 2, second);
        return Ok(());
    }
    let rt = access::runtime(rec);
    if js_runtime::native_expando_receiver(rt, object) && !js_runtime::native_expando_cacheable_key(rt, object, name)
        || !access::guard_pristine_native(rec, insn.b, object)?
    {
        return generic::callg(rec, insn);
    }
    if data_view::load_method(rec, insn, object, name)? || typed::load_method(rec, insn, object, name)? {
        return Ok(());
    }
    if typed_array::is_buffer_family(object) { return generic::callg(rec, insn); }
    if access::js_class_static(rec, insn, text, true)? {
        return Ok(());
    }
    let key = Operand::name(name);
    let result = if string::narrow_units(&text) == Some(b"next".as_slice())
        && let Some((map, index, next)) = js_runtime::collection_next_slot(access::runtime(rec), object, name)
        && let version @ 1.. = dict::keys_version(access::runtime_mut(rec), map)
    {
        // guard_pristine_native above excluded own next and [[Prototype]]
        // overrides. The keys guard rules out deletion/getters, not replacement
        // of this value: guard_method_callee below checks the loaded function.
        let receiver = rec.get(insn.b)?;
        access::guard_type_is(rec, receiver, access::runtime(rec).type_of(object))?;
        let live = access::versioned_entry(rec, map, version, index)?;
        Some(Some((next, live)))
    } else if let Some(found) = versioned_own_method(rec, insn.b, object, name)? {
        Some(Some(found))
    } else if let Some(found) = function_own_entry(rec, insn.b, object, name)? {
        Some(Some(found))
    } else if object.is_dict()
        && let Some(observed) = js_runtime::own_data(access::runtime(rec), object, name)
        && Gc::<Function>::exact(observed).is_some()
        // Other properties on this receiver may be accessors. Only this name's
        // descriptor matters; named_property checks the live data slot on a hit.
        && let Some(value) = named_site_property(rec, insn, name, text)?
    {
        Some(Some((observed, value)))
    } else if primitive_obj(rec, object, &BIGINT_OBJ)
        && let Some(ty) = vm(rec).registered_type(&js_runtime::JS_BIGINT_TYPE)
    {
        // A BigInt has no own properties: the lookup starts at `BigInt.prototype` for every
        // value of the exact BigInt type (`Object(1n)` wrappers have their own type).
        let receiver = rec.get(insn.b)?;
        access::guard_type_is(rec, receiver, ty)?;
        chain_property(rec, js_runtime::bigint_proto(vm(rec)), None, key, true)?
    } else if let Some(proto) = primitive_proto(rec, object) {
        rec.get(insn.b)?;
        if guard_no_array_properties(rec, insn.b, object, Some(name))? {
            chain_property(rec, proto, None, key, true)?
        } else {
            None
        }
    } else if js_runtime::exact_property_dict(access::runtime(rec), object).is_some() {
        chain_property(rec, object, Some(insn.b), key, true)?
    } else if js_runtime::array_subclass_items(access::runtime(rec), object).is_some() {
        array_subclass_property(rec, insn.b, object, key)?
    } else if let Some(generator) = AnyGen::downcast(object) {
        let receiver = rec.get(insn.b)?;
        access::guard_type_is(rec, receiver, access::runtime(rec).type_of(object))?;
        if guard_generator_default_start(rec, receiver, generator)? {
            let proto = vm(rec).state(&js_runtime::JS_GENERATOR_PROTO_KEY);
            chain_property(rec, proto, None, key, true)?.filter(|found| found.is_some())
        } else {
            None
        }
    } else if let Some(version) = js_runtime::bare_promise_version(access::runtime(rec), object) {
        // An exact Promise without own properties, as the interpreter's site caches it
        // (`ProtoStart::Promise`): its class version pins the native layout and where the
        // prototype chain starts, and the empty own-property slot leaves the lookup to it.
        if access::guard_no_native_properties(rec, insn.b, object)? {
            let receiver = rec.get(insn.b)?;
            access::guard_type_version(rec, receiver, version)?;
            let proto = vm(rec).state(&js_runtime::JS_PROMISE_PROTO_KEY);
            chain_property(rec, proto, None, key, true)?.filter(|found| found.is_some())
        } else {
            None
        }
    } else if objects::descr::native_def(object).is_some()
        && objects::descr::native_js_properties(object).is_none()
        && !matches!(string::narrow_units(&text), Some(b"length" | b"name"))
    {
        // `nativeFn.call`, `.apply`, `.bind`: a native function without JS own properties
        // (which would hold a `[[Prototype]]` override) inherits from `Function.prototype`
        // (`js_runtime::js_load_method_slow`); its `length` and `name` are virtual own keys.
        let receiver = access::object_ref(rec, insn.b)?.ok_or(Abort("native function receiver"))?;
        access::guard_type_is(rec, receiver, access::runtime(rec).type_of(object))?;
        let props = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::NativeProperties as u16)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.guard(IrOp::EQ, props, undefined)?;
        chain_property(rec, js_runtime::function_proto(vm(rec)), None, key, true)?.filter(|found| found.is_some())
    } else if js_checks_function_proto(rec, object) && !is_native_function(object) {
        let proto = js_runtime::function_proto(vm(rec));
        // The lookup order (prototype before Python attributes) is itself type sensitive.
        let version = access::runtime(rec).type_of(object).version.get();
        if version == 0
            || !object.is_heap()
            || Gc::<Function>::exact(object).is_some_and(|function| !js_runtime::ordinary_function_kind(function))
            || !guard_function_kinds_lack(rec, name)?
        {
            None
        } else {
            let receiver = rec.get(insn.b)?;
            access::guard_type_version(rec, receiver, version)?;
            if guard_no_own_function_state(rec, receiver, object, name, text)? {
                chain_property(rec, proto, None, key, true)?.filter(|found| found.is_some())
            } else {
                None
            }
        }
    } else {
        None
    };
    if let Some(found) = result {
        let (callee, second) = if let Some((observed, callee)) = found {
            let expected = guard_method_callee(rec, callee, observed)?;
            let second = if js_runtime::binds_receiver(observed) {
                rec.get(insn.b)?
            } else {
                rec.kval(Value::NO_SELF)?
            };
            (expected, second)
        } else {
            (rec.kval(Value::UNDEFINED)?, rec.kval(Value::NO_SELF)?)
        };
        rec.set(insn.a, callee);
        rec.set(insn.a + 2, second);
        return Ok(());
    }
    if js_runtime::uses_python_methods(access::runtime(rec), object)
        && guard_async_generator_default_start(rec, insn.b, object)?
        && access::js_load_method(rec, insn, object)?
    {
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// A JS async generator object `object` (slot `slot`, without own properties, which
/// `guard_pristine_native` excluded) takes its type's methods only while its function's
/// `prototype` is the untouched default (`js_runtime::async_generator_customized`): guard
/// that the function has no property table, as [`guard_generator_default_start`] does.
/// `true`, emitting nothing, for any other receiver; `false` when it cannot be guarded.
fn guard_async_generator_default_start(rec: &mut Recorder, slot: usize, object: Value) -> RecResult<bool> {
    let rt = access::runtime(rec);
    let Some(raw) = js_runtime::raw_async_generator(rt, object) else { return Ok(true) };
    let field = js_runtime::ASYNC_GENERATOR_RAW_FIELD;
    let Some(capacity) = access::instance_fields(rt, object, field) else { return Ok(false) };
    let function = raw.func().value(rt);
    let Some(fields) = rt.fields(function) else { return Ok(false) };
    if fields.is_empty() || fields.get(0).is_heap() {
        return Ok(false);
    }
    let observed = fields.get(0);
    let offset = objects::layout::fields_offset(rt.type_of(function).layout().basic_size as usize);
    let Ok(word) = u16::try_from((offset - abi::GcHeader::SIZE) / 8) else { return Ok(false) };
    let Some(receiver) = access::heap_ref(rec, slot)? else { return Ok(false) };
    let at = access::field_ref(rec, receiver, capacity, field)?;
    let loaded = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let generator = rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), loaded.0, 0)?;
    let func = rec.emit(IrOp::FLOAD, IrType::FUNC, generator.0, Field::GenFunc as u16)?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, func.0, word)?;
    let table = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let expected = rec.kval(observed)?;
    rec.guard(IrOp::EQ, table, expected)?;
    Ok(true)
}

/// `JS_GET_ELEM`: `R[A] = R[B][R[C]]`.
fn get_elem(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let key = Operand::reg(insn.c);
    let seen = key.value(rec);
    if key.wide(rec) {
        return generic::callg(rec, insn);
    }
    if regexp_match::get_elem(rec, insn)? { return Ok(()); }
    if access::native_own_entry(rec, insn, seen, true)? { return Ok(()); }
    if !js_runtime::native_expando_receiver(access::runtime(rec), object) && seen.is_obj() && access::js_symbol(rec, insn)? {
        return Ok(());
    }
    // `o[k] = (o[k] || 0) + 1` and `?? 0`: one counter step.
    if counter::object_counter(rec, insn)? {
        return Ok(());
    }
    let result = if number(seen) && typed::number_array(&object).is_some() {
        Some(typed::get_elem(rec, insn.b, object, key)?)
    } else if let Some(text) = Gc::<Str>::exact(seen) {
        named_property(rec, insn.b, key, text)?
    } else {
        indexed_read(rec, insn.b, object, key)?
    };
    if let Some(value) = result {
        rec.set(insn.a, value);
        return Ok(());
    }
    generic::callg(rec, insn)
}

/// `JS_SET_ELEM`: `R[B][R[C]] = R[A]`.
fn set_elem(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let key = Operand::reg(insn.c);
    let seen = key.value(rec);
    if key.wide(rec) {
        return generic::callg(rec, insn);
    }
    if access::native_own_entry(rec, insn, seen, true)? { return Ok(()); }
    if !js_runtime::native_expando_receiver(access::runtime(rec), object) && seen.is_obj() && access::js_symbol(rec, insn)? {
        return Ok(());
    }
    // An instance of a class extending `Array` overwrites a present element of its dense
    // storage alike, under a guard of its class; other stores may meet its prototypes.
    let subclass = js_runtime::array_subclass_items(access::runtime(rec), object).filter(|&items| {
        !list::has_holes(items) && js_runtime::canonical_index(seen).is_some_and(|index| index < list::len(items))
    });
    if let Some(items) = Gc::<List>::exact(object).or(subclass)
        && let Some(index) = js_runtime::canonical_index(seen)
        && (index < list::len(items) || index <= MAX_LIST_INDEX)
    {
        let index_ref = index_ref(rec, key, index)?;
        let receiver = if subclass.is_some() { typed_receiver(rec, insn.b, object)? } else { rec.get(insn.b)? };
        let item = access::value_ref(rec, insn.a)?;
        // A locked array (frozen, sealed, not extensible, or a read-only element/length)
        // needs the generic attribute checks, including for a present element.
        if list::is_js_locked(items) || subclass.is_some() && items.header().aux() != 0 {
            return generic::callg(rec, insn);
        }
        if list::has_own_index(items, index) {
            let plain = items.header().aux() == 0;
            if plain {
                access::guard_dense_list(rec, receiver)?;
            }
            let len = list_len(rec, receiver)?;
            let at = list_item(rec, receiver, len, index_ref)?;
            if !plain {
                // A fill of another slot can make the list dense without changing this
                // element. Keep that continuation in the root trace, not a side trace.
                rec.emit(IrOp::LPRESENT, IrType::NIL.guarded(), receiver.0, index_ref.0)?;
            }
            rec.emit(IrOp::ASTORE, IrType::NIL, at.0, item.0)?;
            return access::item_barrier(rec, receiver, index_ref, item);
        }
        let dense = !list::has_holes(items);
        let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
        let locked = access::k32(rec, list::JS_LOCKED)?;
        let locked = rec.emit(IrOp::BAND, IrType::U32, aux.0, locked.0)?;
        let zero = access::k32(rec, 0)?;
        rec.guard(IrOp::EQ, locked, zero)?;
        guard_own_array_index(rec, items, receiver, index_ref, index)?;
        let prototype = js_runtime::array_proto(vm(rec));
        if indexed_proto_property(rec, prototype, index_ref, index, false)?.is_none() {
            return generic::callg(rec, insn);
        }
        let max = rec.ki64(MAX_LIST_INDEX as i64)?;
        rec.guard(IrOp::ULE, index_ref, max)?;
        if dense && index == list::len(items) {
            let len = list_len(rec, receiver)?;
            rec.guard(IrOp::EQ, index_ref, len)?;
            return access::append(rec, object, receiver, item);
        }
        // A hole below the length that is not the last one (whose fill the runtime records).
        if !dense && index < list::len(items) && list::hole_count(items) > 1 {
            return fill_hole(rec, receiver, index_ref, item);
        }
        helpers::call(rec, members::JS_LIST_SET, &[receiver, index_ref, item])?;
        return Ok(());
    }
    if exact_str(seen) && dict_set(rec, insn, key)? {
        return Ok(());
    }
    if number(seen) && typed::set_elem(rec, insn.b, object, key, Operand::reg(insn.a))? {
        return Ok(());
    }
    generic::callg(rec, insn)
}
