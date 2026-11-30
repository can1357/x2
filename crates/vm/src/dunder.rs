//! Python special methods as frames of the running driver (objects-api.md §16.4, vm.md §3.1).
//!
//! When the next protocol step of an instruction is a plain Python special method (an exact
//! function with the method's fast arity, found in its type's slot by `slots::python_slot`),
//! the instruction pushes that function as a frame of the current driver instead of calling
//! it through a nested driver. The frame returns into the instruction's **continuation**,
//! which runs the native post-step from `objects` and finishes the instruction in the
//! caller's context:
//!
//! - a `PY` frame, no continuation: `NEG`/`POS`/`INVERT` (`__neg__`…), `WITH_EXIT`
//!   (`__exit__`); the result as is;
//! - `CONT_DISCARD`: `STORE_ATTR`/`DELETE_ATTR` (`__setattr__`/`__delattr__`); dropped;
//! - `CONT_OPERATOR`: binary and in-place operators, value-producing rich comparisons;
//!   `number::operand_resume`, `compare::compare_resume`;
//! - `CONT_TRUTH`: `BR_TRUE`, `BR_FALSE`, `NOT`, `BOOL` (`__bool__`, else `__len__`);
//!   `number::bool_result`, `container::length_result(..)? != 0`; keeps the tested value;
//! - `CONT_CONTAINS`: `CMP_IN`, `CMP_NOT_IN`, `BR_CMP_*` with `in`/`not in` (`__contains__`);
//!   `compare::contains_result`;
//! - `CONT_COMPARE_BRANCH`: `BR_CMP_*` with a rich comparison; `compare::compare_resume_bool`;
//! - `CONT_ITER`: `GET_ITER` (`__iter__`); `container::iter_result`; keeps the iterable;
//! - `CONT_NEXT`: `ITER_NEXT` (`__next__`); the item, and a `StopIteration` leaving the frame
//!   ends the loop ([`crate::unwind`]);
//! - `CONT_MAP`, `CONT_FILTER`: `ITER_NEXT` of an exact `map`/`filter` (its Python function,
//!   [`start_iter_call`]); the item (`map`: the result; `filter`: the kept item when the
//!   result is true, else the `ITER_NEXT` again), and a `StopIteration` leaving the frame
//!   ends the loop as for `CONT_NEXT`;
//! - `CONT_WITH_ENTER`: `WITH_ENTER` (`__enter__`); the kept `__exit__` and the result;
//! - `CONT_GETATTR`, `CONT_METHOD_ATTR`: `LOAD_ATTR`, `LOAD_METHOD` (`__getattr__`); the value
//!   (with no receiver for `LOAD_METHOD`). They keep the object and the name: an
//!   `AttributeError` leaving the frame gets them as `name`/`obj` ([`crate::unwind`]), as
//!   CPython's `set_attribute_error_context` gives them on a failed `PyObject_GetAttr`.
//!
//! **State.** A continuation's state is in its frame: the id and its data in
//! `FrameInfo.flags` (see the bit layout below), the destination in `FrameInfo.ret_dst`, and up
//! to [`frame::MAX_SAVED_SLOTS`] values in the stack words just below the frame's header
//! ([`frame::cont_saved_slots`]), which the collector reports with the frame. Everything else
//! the continuation needs it re-reads from the instruction, whose last word is the return PC
//! minus one: the jump displacement of `BR_TRUE`/`BR_FALSE` (D), of `BR_CMP_*` and
//! `ITER_NEXT` (the X word), and the comparison flags of `BR_CMP_*` (C). A `WIDE` prefix is
//! recorded in the flags, so the prefix word is found without decoding backwards.
//!
//! **Flags.** Bits 0–3: the continuation id (15 extends it to bits 0–7: `frame::cont_id`). Truth continuations (`CONT_TRUTH`,
//! `CONT_CONTAINS`, `CONT_COMPARE_BRANCH`): bits 12–13 what the instruction does with the truth
//! (write a bool, jump if true, jump if false, jump by the `BR_CMP` flags), bit 14 negate the
//! written bool, bit 15 the instruction is `WIDE`. `CONT_TRUTH` bit 4: the method is `__len__`.
//! `CONT_OPERATOR` and `CONT_COMPARE_BRANCH`: bits 4–6 the protocol stage, bit 7 compare,
//! bit 8 in place, bits 9–13 (comparisons: 9–11) the operator's index.
//!
//! **Errors and frames.** An exception raised inside the method unwinds through its frame like
//! through any Python frame: the traceback has the caller's line and the method's frame, as
//! with a nested call; only `CONT_NEXT`, `CONT_MAP` and `CONT_FILTER` take part in unwinding
//! (`StopIteration` is the end of the loop). A post-step error (`T.__bool__() must return a
//! bool, not int`) is raised with the caller innermost at the instruction, so the traceback
//! ends at the caller's line, as in CPython, whose method frame has returned by then.
//! `sys._getframe` from the method sees the method's frame and then the caller, at the
//! instruction. The frame counts against the recursion limit like any Python frame.
//!
//! **Generators.** A generator function never has a fast arity, so a method frame never runs
//! resumable code and cannot yield; its caller, even when it is a generator, cannot suspend
//! while the method's frame is above it (a `YIELD` needs its own frame innermost), so no
//! generator is ever suspended below a continuation frame.
//!
//! **What stays nested.** `__hash__`/`__eq__` reached from native dict and set code (lookups,
//! `list.index`, `in` on a list), `len()`/`abs()`/`hash()`/`iter()`/`next()` and every other
//! builtin calling a special method, `__len__` of a `GET_LEN` pattern, `async with`,
//! `__getattribute__` overrides, methods that are not plain functions (staticmethods, bound
//! callables, `functools` wrappers, `*args` signatures, generator functions), and the
//! further steps of a protocol after its first Python step (the reflected method after
//! `NotImplemented`, the truth of a non-bool comparison result).

use abi::{
    BranchSense, CmpFlags, CmpOp, Ctl, FrameInfo, FrameRet, Kind, ObjKind, St, Thread, Value, Wide,
};
use compiler::CodeFlags;
use objects::compare::{self, RichOp};
use objects::descr::BoundMethod;
use objects::number::{self, OperandCall, OperandStage, OperatorForm};
use objects::tuple::{self, Tuple};
use objects::{
    BinOp, BuiltinType, Exc, Gc, Name, PyResult, Rt, Slot, TypeFlags, UnaryOp, attribute,
    container, family_of, lookup_to_abi, slots, to_abi,
};

use crate::exc;
use crate::frame::{
    self, AfterCall, CONT_COMPARE_BRANCH, CONT_CONTAINS, CONT_FILTER, CONT_GETATTR, CONT_ID_MASK,
    CONT_ITER, CONT_MAP, CONT_METHOD_ATTR, CONT_NEXT, CONT_OPERATOR, CONT_TRUTH, CONT_WITH_ENTER,
    MAX_SAVED_SLOTS,
};
use crate::function::Function;
use crate::operand::Operands;
use crate::registry::TypeKey;
use crate::slow::{slow, slow_opt};
use crate::state::VmThread;
use crate::traceback::exception_field;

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

/// Flags bit 7 of a `CONT_OPERATOR` frame: the operator is a comparison (else a binary
/// operator, whose step's result other than `NotImplemented` is the instruction's value).
pub const COMPARE_BIT: u16 = 1 << 7;
/// Flags bit 8: the binary operator is in place.
const INPLACE_BIT: u16 = 1 << 8;
/// Flags bit 4 of `CONT_TRUTH`: the method is `__len__`, not `__bool__`.
const TRUTH_LEN: u16 = 1 << 4;
/// Flags bits 12–13 of a truth continuation: what the instruction does with the truth.
const USE_MASK: u16 = 3 << 12;
/// Write the truth as a bool to `R[ret_dst]` (negated with [`NEGATE`]).
const USE_WRITE: u16 = 0;
/// Jump by the instruction's D when the truth holds (`BR_TRUE`).
const USE_IF_TRUE: u16 = 1 << 12;
/// Jump by the instruction's D when the truth does not hold (`BR_FALSE`).
const USE_IF_FALSE: u16 = 2 << 12;
/// Jump by the instruction's X word as its `CmpFlags` (C) decide (`BR_CMP_*`).
const USE_COMPARE: u16 = 3 << 12;
/// Flags bit 14: negate the written bool (`NOT`, `not in`).
const NEGATE: u16 = 1 << 14;
/// Flags bit 15: the instruction has a `WIDE` prefix.
const WIDE: u16 = 1 << 15;
/// For a branch or iterator continuation only, bit 14 distinguishes `WIDE32` from `WIDE`.
const WIDE32: u16 = NEGATE;

/// `FrameInfo.flags` of a `CONT_OPERATOR` frame (bits 4–13; see the module docs).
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
                OperatorForm::InPlace => INPLACE_BIT,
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
            COMPARE_BIT | (index << 9)
        }
    };
    CONT_OPERATOR | (stage << 4) | rest
}

/// The inverse of [`encode`] (the id and the truth bits are ignored).
fn decode(flags: u16) -> Option<(Operator, OperandStage)> {
    let stage = *STAGES.get(usize::from((flags >> 4) & 7))?;
    let operator = if flags & COMPARE_BIT != 0 {
        Operator::Compare(*RICH_OPS.get(usize::from((flags >> 9) & 7))?)
    } else {
        let form = if flags & INPLACE_BIT != 0 {
            OperatorForm::InPlace
        } else {
            OperatorForm::Binary
        };
        Operator::Binary(*BinOp::ALL.get(usize::from((flags >> 9) & 31))?, form)
    };
    Some((operator, stage))
}

/// The [`WIDE`] flag of an instruction decoded by `O`.
const fn wide_bit<O: Operands>() -> u16 {
    if O::WIDE { WIDE } else { 0 }
}

/// Width flags of an instruction with an X-word displacement.
#[inline]
fn jump_width(o: impl Operands) -> u16 {
    match o.prefix_words() {
        0 => 0,
        1 => WIDE,
        _ => WIDE | WIDE32,
    }
}

/// Width of a prefix encoded with [`jump_width`].
const fn jump_prefix(flags: u16) -> usize {
    if flags & WIDE == 0 { 0 } else if flags & WIDE32 == 0 { 1 } else { 2 }
}

/// The runtime, for probes that read type slots only.
///
/// # Safety
/// `st.th` is the running runtime and nothing mutates it while the reference is used.
#[inline(always)]
const unsafe fn probe<'a>(st: &St) -> &'a Rt {
    // SAFETY: caller contract.
    unsafe { Rt::from_thread_ref(st.th) }
}

/// The exact Python function in `slot` of `value`'s type taking exactly `arity` arguments.
///
/// This is `slots::python_slot` plus the fast arity (objects-api.md §16.4): then
/// `type(value).<slot>(value, …)` is exactly a frame of that function with `value` first.
pub fn python_method(rt: &Rt, value: Value, slot: Slot, arity: usize) -> Option<Gc<Function>> {
    let plan = slots::python_slot(rt, rt.type_of(value), slot)?;
    let function = Gc::<Function>::exact(plan.function)?;
    (usize::from(function.positional_arity()) == arity).then_some(function)
}

/// The first protocol call of `operator` on `(a, b)` when it is a plain Python special method
/// of arity 2 (only classes can hold one, so builtin operand pairs skip the plan).
fn python_step(
    rt: &Rt,
    operator: Operator,
    a: Value,
    b: Value,
) -> Option<(Gc<Function>, OperandCall)> {
    let heap = |value| rt.type_of(value).flags.get().contains(TypeFlags::HEAP_TYPE);
    if !heap(a) && !heap(b) {
        return None;
    }
    let call = match operator {
        Operator::Binary(op, form) => number::operand_call(rt, op, form, a, b, None),
        Operator::Compare(op) => compare::compare_call(rt, a, b, op, None),
    }?;
    let method = Gc::<Function>::exact(call.method)?;
    (usize::from(method.positional_arity()) == 2).then_some((method, call))
}

/// The first protocol step of `operator` on `(a, b)` exactly as [`start`] would push it.
///
/// This is for the JIT recorder, which inlines the step as the interpreter's `CONT_OPERATOR`
/// frame: `None` when the operation runs natively.
pub fn operator_step(rt: &Rt, operator: Operator, a: Value, b: Value) -> Option<OperatorStep> {
    let (method, call) = python_step(rt, operator, a, b)?;
    Some(OperatorStep {
        method,
        receiver: call.receiver,
        other: call.other,
        flags: encode(operator, call.stage),
    })
}

/// The first protocol step of `a <operator> b` that can do something, when it is a native
/// special method: a method descriptor or slot wrapper whose receiver check passes, with its
/// definition, for compiled code that calls the definition's typed entry or leaf body
/// directly. The step is the interpreter's own (the subclass-first reflected call, the
/// in-place method, the forward call, the reflected call), fixed by the operands' types;
/// steps of `int`, `float` and `complex` whose other operand is no number of theirs are
/// passed over, as they return `NotImplemented` at once (`1 + box` reaches `box.__radd__`).
/// `None` for a Python method (see [`operator_step`]), no candidate, or another kind of
/// callable. Pure.
pub fn native_operator_step(rt: &Rt, operator: Operator, a: Value, b: Value) -> Option<NativeOperatorStep> {
    let mut after = None;
    let call = loop {
        let call = match operator {
            Operator::Binary(op, form) => number::operand_call(rt, op, form, a, b, after),
            Operator::Compare(op) => compare::compare_call(rt, a, b, op, after),
        }?;
        if !number_declines(rt, call.receiver, call.other) {
            break call;
        }
        after = Some(call.stage);
    };
    let objects::descr::NativeEntry::Unbound { def, owner } = objects::descr::native_entry(call.method)? else {
        return None;
    };
    let fits = def.any_receiver || objects::descr::receiver_fits(rt.type_of(call.receiver), owner);
    fits.then_some(NativeOperatorStep {
        method: call.method,
        def,
        receiver: call.receiver,
        other: call.other,
    })
}

/// Whether `receiver`'s special method certainly returns `NotImplemented` for `other` without
/// doing anything: `receiver` is an exact `bool`, `int`, `float` or `complex`, whose number
/// and comparison methods take only instances of those, and `other` is none of them.
fn number_declines(rt: &Rt, receiver: Value, other: Value) -> bool {
    let builtins = [BuiltinType::Bool, BuiltinType::Int, BuiltinType::Float, BuiltinType::Complex];
    let exact = rt.type_of(receiver);
    if !builtins.iter().any(|&builtin| exact == rt.ty(builtin)) {
        return false;
    }
    let other = rt.type_of(other);
    ![BuiltinType::Int, BuiltinType::Float, BuiltinType::Complex]
        .iter()
        .any(|&number| objects::mro::is_subtype(other, rt.ty(number)))
}

/// A native special method call that starts an operator ([`native_operator_step`]):
/// `method(receiver, other)`, whose result is the instruction's unless it is
/// `NotImplemented` (then the protocol goes on with the next candidate).
#[derive(Clone, Copy, Debug)]
pub struct NativeOperatorStep {
    /// The slot entry (a method descriptor or slot wrapper).
    pub method: Value,
    /// Its definition.
    pub def: &'static objects::MethodDef,
    /// Its receiver.
    pub receiver: Value,
    /// Its argument.
    pub other: Value,
}

/// A Python special method call that starts an operator ([`operator_step`]).
#[derive(Clone, Copy, Debug)]
pub struct OperatorStep {
    /// The special method (exact, arity 2).
    pub method: Gc<Function>,
    /// Its first argument.
    pub receiver: Value,
    /// Its second argument.
    pub other: Value,
    /// The `FrameInfo` flags of its `CONT_OPERATOR` frame (whose saved words are `a`, `b`).
    pub flags: u16,
}

/// Starts `a <op> b` with its first protocol step as a `CONT_OPERATOR` frame, when that step
/// is a plain Python special method.
///
/// Returns the control of the pushed frame, or `None` when the operation must run natively.
/// The rest of the protocol resumes in [`resume`].
///
/// # Safety
/// Handler-body contract, in the generic variant (D8): the instruction writes its result to
/// `ret_dst` and is complete when the frame returns (every X word fetched).
pub unsafe fn start(
    st: &mut St,
    o: impl Operands,
    operator: Operator,
    a: Value,
    b: Value,
    ret_dst: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let (method, call) = python_step(unsafe { probe(st) }, operator, a, b)?;
    let flags = encode(operator, call.stage);
    // SAFETY: exact arity 2; caller contract.
    Some(unsafe {
        frame::enter_cont(
            st,
            o,
            method,
            &[call.receiver, call.other],
            &[a, b],
            flags,
            ret_dst,
        )
    })
}

/// What a truth-testing instruction does with the truth of its operand.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TruthUse {
    /// `R[dst] = truth` (`BOOL`), or its negation (`NOT`).
    Write {
        /// The destination register.
        dst: usize,
        /// Whether to write the negation.
        negate: bool,
    },
    /// Jump by the instruction's D when the truth is `sense` (`BR_TRUE`, `BR_FALSE`).
    Branch(BranchSense),
}

impl TruthUse {
    /// The flag bits and the destination of this use for an instruction decoded by `O`.
    const fn encode<O: Operands>(self) -> (u16, usize) {
        match self {
            Self::Write { dst, negate } => (USE_WRITE | if negate { NEGATE } else { 0 }, dst),
            Self::Branch(BranchSense::IfTrue) => (USE_IF_TRUE | wide_bit::<O>(), 0),
            Self::Branch(BranchSense::IfFalse) => (USE_IF_FALSE | wide_bit::<O>(), 0),
        }
    }
}

/// Starts the truth test of `value` with its Python `__bool__` (or, without one, `__len__`)
/// as a `CONT_TRUTH` frame; `None` when the test must run natively (`number::truthy`).
///
/// # Safety
/// As [`start`]; `then` is the instruction's use of the truth.
pub unsafe fn start_truth<O: Operands>(
    st: &mut St,
    o: O,
    value: Value,
    then: TruthUse,
) -> Option<Ctl> {
    // `number::truthy` asks the type's slots of heap objects only.
    if value.kind() != Kind::Obj {
        return None;
    }
    // SAFETY: caller contract.
    let rt = unsafe { probe(st) };
    let (method, len) = if rt.type_of(value).slot(Slot::Bool).is_some() {
        (python_method(rt, value, Slot::Bool, 1)?, 0)
    } else {
        (python_method(rt, value, Slot::Len, 1)?, TRUTH_LEN)
    };
    let (use_bits, dst) = then.encode::<O>();
    let flags = CONT_TRUTH | len | use_bits;
    // SAFETY: exact arity 1; caller contract.
    Some(unsafe { frame::enter_cont(st, o, method, &[value], &[value], flags, dst) })
}

/// Starts `BR_CMP_*` on `x <op> y` with its first Python step as a frame.
///
/// The step is a rich comparison's special method (`CONT_COMPARE_BRANCH`), or
/// `y.__contains__(x)` for `in`/`not in` (`CONT_CONTAINS`). `None` when the comparison must
/// run natively.
///
/// # Safety
/// As [`start`], for a `BR_CMP_*` instruction whose X word is fetched; `flags` is its C.
pub unsafe fn start_compare_branch<O: Operands>(
    st: &mut St,
    o: O,
    x: Value,
    y: Value,
    flags: CmpFlags,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let rt = unsafe { probe(st) };
    let use_bits = USE_COMPARE | jump_width(o);
    if let CmpOp::In | CmpOp::NotIn = flags.op() {
        let method = python_method(rt, y, Slot::Contains, 2)?;
        // SAFETY: exact arity 2; caller contract.
        return Some(unsafe {
            frame::enter_cont(st, o, method, &[y, x], &[], CONT_CONTAINS | use_bits, 0)
        });
    }
    let rich = rich_op(flags.op())?;
    let (method, call) = python_step(rt, Operator::Compare(rich), x, y)?;
    let encoded = encode(Operator::Compare(rich), call.stage) & !CONT_ID_MASK;
    // SAFETY: exact arity 2; caller contract.
    Some(unsafe {
        frame::enter_cont(
            st,
            o,
            method,
            &[call.receiver, call.other],
            &[x, y],
            CONT_COMPARE_BRANCH | encoded | use_bits,
            0,
        )
    })
}

/// Starts `item in container` (`not in` with `negate`) with the container's Python
/// `__contains__` as a `CONT_CONTAINS` frame writing the bool to `R[dst]`; `None` when the
/// test must run natively (`container::contains`).
///
/// # Safety
/// As [`start`].
pub unsafe fn start_contains(
    st: &mut St,
    o: impl Operands,
    item: Value,
    container: Value,
    negate: bool,
    dst: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let method = python_method(unsafe { probe(st) }, container, Slot::Contains, 2)?;
    let flags = CONT_CONTAINS | USE_WRITE | if negate { NEGATE } else { 0 };
    // SAFETY: exact arity 2; caller contract.
    Some(unsafe { frame::enter_cont(st, o, method, &[container, item], &[], flags, dst) })
}

/// Starts `-value`, `+value` or `~value` with its Python special method as a frame writing
/// its result to `R[dst]` (a unary method has no post-step); `None` when the operator must
/// run natively (`number::unary_op`).
///
/// # Safety
/// As [`start`].
pub unsafe fn start_unary(
    st: &mut St,
    o: impl Operands,
    op: UnaryOp,
    value: Value,
    dst: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let method = python_method(unsafe { probe(st) }, value, op.slot(), 1)?;
    // SAFETY: exact arity 1; caller contract.
    Some(unsafe { frame::enter_py_above(st, o, method, &[value], AfterCall::Write(dst)) })
}

/// Starts `iter(iterable)` for `GET_ITER` with its Python `__iter__` as a `CONT_ITER` frame;
/// `None` when it must run natively (`container::iter`, generator functions included).
///
/// # Safety
/// As [`start`].
pub unsafe fn start_iter(
    st: &mut St,
    o: impl Operands,
    iterable: Value,
    dst: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let method = python_method(unsafe { probe(st) }, iterable, Slot::Iter, 1)?;
    // SAFETY: exact arity 1; caller contract.
    Some(unsafe { frame::enter_cont(st, o, method, &[iterable], &[iterable], CONT_ITER, dst) })
}

/// Starts `ITER_NEXT` on `iterator` with its Python `__next__` as a `CONT_NEXT` frame.
///
/// The item goes to `R[dst]` and the loop takes its back edge; a `StopIteration` leaving the
/// frame falls through to the loop's exit. `None` when it must run natively.
///
/// # Safety
/// As [`start`], for an `ITER_NEXT` whose X word is fetched.
pub unsafe fn start_next<O: Operands>(
    st: &mut St,
    o: O,
    iterator: Value,
    dst: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let method = python_method(unsafe { probe(st) }, iterator, Slot::Next, 1)?;
    let flags = CONT_NEXT | jump_width(o);
    // SAFETY: exact arity 1; caller contract.
    Some(unsafe { frame::enter_cont(st, o, method, &[iterator], &[], flags, dst) })
}

pub mod iter_rows;

/// Registry identity of the builtin `map` type (registered by `builtins`).
pub static MAP_TYPE: TypeKey = TypeKey::new("map");
/// Registry identity of the builtin `filter` type (registered by `builtins`).
pub static FILTER_TYPE: TypeKey = TypeKey::new("filter");

/// A `map` object's field holding the tuple of its source iterators.
pub const MAP_SOURCES_FIELD: usize = 0;
/// A `map` object's field holding its callable.
pub const MAP_FUNCTION_FIELD: usize = 1;
/// A `filter` object's field holding its source iterator.
pub const FILTER_SOURCE_FIELD: usize = 0;
/// A `filter` object's field holding its predicate.
pub const FILTER_PREDICATE_FIELD: usize = 1;

/// A step of a `map`/`filter` loop whose function runs as a frame of the loop's driver
/// ([`iter_call`], [`start_iter_call`]).
#[derive(Clone, Copy, Debug)]
pub struct IterCall {
    /// The function: an exact Python function of fast arity 1.
    pub function: Gc<Function>,
    /// The source iterator the step advances before the call.
    pub source: Value,
    /// A `filter` (`CONT_FILTER`) rather than a `map` (`CONT_MAP`).
    pub filter: bool,
}

/// Only these two iterator types have a continuation-frame step.
pub(crate) fn iteration_may_call(vm: &VmThread, iterator: Value) -> bool {
    vm.is_registered_exact(iterator, &MAP_TYPE) || vm.is_registered_exact(iterator, &FILTER_TYPE)
}

/// The [`IterCall`] of `ITER_NEXT_NATIVE` on `iterator`.
///
/// That is an exact `map` over one iterator or an exact `filter`, whose function is an exact Python function of fast arity 1 and whose
/// source is an exact list or tuple iterator, a range, dict or set iterator (steps that run
/// no Python). `None` for anything else, which steps natively (`map_next`, `filter_next`).
/// Reads only.
pub fn iter_call(vm: &VmThread, iterator: Value) -> Option<IterCall> {
    let filter = if vm.is_registered_exact(iterator, &MAP_TYPE) {
        false
    } else if vm.is_registered_exact(iterator, &FILTER_TYPE) {
        true
    } else {
        return None;
    };
    let rt = &vm.rt;
    let fields = rt.fields(iterator)?;
    let (source, function) = if filter {
        (
            fields.get(FILTER_SOURCE_FIELD),
            fields.get(FILTER_PREDICATE_FIELD),
        )
    } else {
        let sources = Gc::<Tuple>::exact(fields.get(MAP_SOURCES_FIELD))?;
        let [source] = tuple::as_slice(&sources) else {
            return None;
        };
        (*source, fields.get(MAP_FUNCTION_FIELD))
    };
    let function = Gc::<Function>::exact(function).filter(|f| f.positional_arity() == 1)?;
    let native = rt.is_exact(source, BuiltinType::ListIterator)
        || rt.is_exact(source, BuiltinType::TupleIterator)
        || matches!(
            family_of(source),
            Some(ObjKind::RangeIter | ObjKind::DictIter | ObjKind::SetIter)
        );
    native.then_some(IterCall {
        function,
        source,
        filter,
    })
}

/// Starts the call of the [`IterCall`] step `call` on `item`, the item its source produced.
///
/// It starts the function as a `CONT_MAP` frame, or a `CONT_FILTER` frame keeping `item` in its saved
/// word, whose continuation finishes the `ITER_NEXT` with `R[dst]` its item.
///
/// # Safety
/// As [`start`], for an `ITER_NEXT` whose X word is fetched; `call` came from [`iter_call`].
pub unsafe fn start_iter_call<O: Operands>(
    st: &mut St,
    o: O,
    call: IterCall,
    item: Value,
    dst: usize,
) -> Ctl {
    let kept = [item];
    let (id, saved): (u16, &[Value]) = if call.filter {
        (CONT_FILTER, &kept)
    } else {
        (CONT_MAP, &[])
    };
    // SAFETY: exact arity 1; caller contract.
    unsafe {
        frame::enter_cont(
            st,
            o,
            call.function,
            &kept,
            saved,
            id | jump_width(o),
            dst,
        )
    }
}

/// The item of a `map`/`filter` step: to `R[dst]`, then the `ITER_NEXT`'s back edge, counted
/// on the loop header's hot counter as the instruction's own branch counts it (`branch!`).
///
/// # Safety
/// As [`resume`]; `ret` is just past an `ITER_NEXT`.
unsafe fn iter_call_item(st: &mut St, ret: FrameRet, dst: usize, item: Value) -> Ctl {
    // SAFETY: `ITER_NEXT`'s last word is its X word (the back edge); `dst` is its A.
    let displacement = unsafe {
        st.w(dst, item);
        (*ret.pc().sub(1)).x_displacement()
    };
    abi::branch_barrier();
    // SAFETY: the verifier checked the target.
    unsafe { st.jump(displacement) };
    // SAFETY: the running frame's `KBASE`; the jump landed on an instruction start.
    let hot = displacement < 0 && unsafe { crate::hot::tick_loop(st.kbase, st.pc) };
    // SAFETY: `st.th` is the running thread.
    if hot || unsafe { (*st.th).pending_poll() } != 0 {
        // SAFETY: the caller is published at the instruction (`frame::return_cont`).
        let done = unsafe { crate::hot::service(st.th, st.pc) };
        if Value::from_bits(done).is_err() {
            return Ctl::Raise;
        }
    }
    Ctl::Next
}

/// The PC a `CONT` frame that returns or unwinds publishes for its caller (`th.pc`).
///
/// That is the caller's instruction, `ret - 1` (its last word, which the position,
/// exception and live-top tables treat as the instruction), except where that word is a jump
/// displacement (`BR_CMP_*`, `ITER_NEXT`): those publish the instruction's start, so the
/// collector, which decodes the innermost frame's published PC as an instruction (its
/// call-window check), never decodes a displacement.
pub const fn caller_pc(ret: FrameRet, flags: u16) -> *const abi::Ins {
    let jump_word = match frame::cont_id(flags) {
        CONT_NEXT | CONT_MAP | CONT_FILTER => true,
        CONT_CONTAINS | CONT_COMPARE_BRANCH => flags & USE_MASK == USE_COMPARE,
        _ => false,
    };
    let back = if jump_word { 2 + jump_prefix(flags) } else { 1 };
    ret.pc().wrapping_sub(back)
}

/// Starts `object.name` with the Python `__getattr__` fallback of `object`'s type.
///
/// Runs `__getattribute__` natively (`attribute::getattribute_opt`) and, on a miss, pushes
/// the fallback as a frame whose result is the value. `method` is the `LOAD_METHOD` form (the
/// value goes to `R[dst]` with no receiver in `R[dst + 2]`). `None` when the type has no such
/// fallback.
///
/// # Safety
/// As [`start`]; `name` is a `str`.
pub unsafe fn start_getattr(
    st: &mut St,
    o: impl Operands,
    object: Value,
    name: Value,
    dst: usize,
    method: bool,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let fallback = python_method(unsafe { probe(st) }, object, Slot::GetAttr, 2)?;
    // SAFETY: caller contract.
    Some(unsafe { getattr_frame(st, o, fallback, object, name, dst, method) })
}

/// The body of [`start_getattr`] once the fallback is known. Like CPython's
/// `slot_tp_getattr_hook`, the fallback found before `__getattribute__` ran is the one called.
///
/// # Safety
/// As [`start_getattr`].
unsafe fn getattr_frame(
    st: &mut St,
    o: impl Operands,
    fallback: Gc<Function>,
    object: Value,
    name: Value,
    dst: usize,
    method: bool,
) -> Ctl {
    if let Some(value) = slow_opt!(st, o, getattribute(st.th, object, name)) {
        // SAFETY: verified destination window (H2: written on success only).
        unsafe {
            st.w(dst, value);
            if method {
                st.w(dst + 2, Value::NO_SELF);
            }
        }
        return Ctl::Next;
    }
    // The object and the name are kept for the `AttributeError` the fallback may raise.
    let kind = if method {
        CONT_METHOD_ATTR
    } else {
        CONT_GETATTR
    };
    // SAFETY: exact arity 2; two saved words for either kind; caller contract.
    unsafe { frame::enter_cont(st, o, fallback, &[object, name], &[object, name], kind, dst) }
}

/// Starts `object.name = value` (`Some`) or `del object.name` (`None`) with the Python
/// `__setattr__`/`__delattr__` of `object`'s type as a frame whose result is dropped; `None`
/// when the store must run natively.
///
/// # Safety
/// As [`start`]; `name` is a `str`.
pub unsafe fn start_setattr(
    st: &mut St,
    o: impl Operands,
    object: Value,
    name: Value,
    value: Option<Value>,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    let rt = unsafe { probe(st) };
    if let Some(value) = value {
        let method = python_method(rt, object, Slot::SetAttr, 3)?;
        // SAFETY: exact arity 3; caller contract.
        Some(unsafe {
            frame::enter_py_above(st, o, method, &[object, name, value], AfterCall::Discard)
        })
    } else {
        let method = python_method(rt, object, Slot::DelAttr, 2)?;
        // SAFETY: exact arity 2; caller contract.
        Some(unsafe { frame::enter_py_above(st, o, method, &[object, name], AfterCall::Discard) })
    }
}

/// Starts `WITH_ENTER` on `manager` when its type's `__enter__` is a plain Python method.
///
/// Binds `__exit__` natively, then pushes `__enter__` as a `CONT_WITH_ENTER` frame that keeps
/// the bound exit; on return `R[dst]` is the exit and `R[dst + 1]` the result. `None` when the
/// protocol must run natively.
///
/// # Safety
/// As [`start`], for `WITH_ENTER` (two-slot output window at `dst`).
pub unsafe fn start_with_enter(
    st: &mut St,
    o: impl Operands,
    manager: Value,
    dst: usize,
) -> Option<Ctl> {
    // SAFETY: caller contract.
    python_method(unsafe { probe(st) }, manager, Slot::Enter, 1)?;
    // SAFETY: caller contract.
    Some(unsafe { with_enter_frame(st, o, manager, dst) })
}

/// The body of [`start_with_enter`]. `__exit__` is bound first (as CPython's `LOAD_SPECIAL`
/// order and `exc::enter_with` do); binding can run Python, so `__enter__` is probed again
/// afterwards and called natively when it is no longer a plain method.
///
/// # Safety
/// As [`start_with_enter`].
unsafe fn with_enter_frame(st: &mut St, o: impl Operands, manager: Value, dst: usize) -> Ctl {
    let exit = slow!(st, o, bind_exit(st.th, manager));
    // SAFETY: caller contract.
    if let Some(enter) = python_method(unsafe { probe(st) }, manager, Slot::Enter, 1) {
        // SAFETY: exact arity 1; the kept exit is one saved word; caller contract.
        return unsafe {
            frame::enter_cont(st, o, enter, &[manager], &[exit], CONT_WITH_ENTER, dst)
        };
    }
    let entered = slow!(st, o, call_enter(st.th, manager));
    // SAFETY: verified output window, written after success.
    unsafe {
        st.w(dst, exit);
        st.w(dst + 1, entered);
    }
    Ctl::Next
}

/// How a frame of a bound plain Python `__exit__` takes `WITH_EXIT`'s four arguments
/// `(receiver, type, exception, traceback)` ([`exit_params`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitParams {
    /// Positional arity 4: one parameter each.
    Exact,
    /// The first `n` (0 to 4) positional parameters, the rest packed into its `*args` tuple
    /// (`def __exit__(self, *exc)`).
    Packed(usize),
}

/// How `WITH_EXIT` binds a frame of `function` (a bound `__exit__`'s), or `None` when the
/// call runs natively: positional arity 4, or at most four positional parameters, a `*args`
/// and nothing else (no keyword-only parameters, no `**kwargs`, not resumable, not
/// JavaScript), whose binding then needs no defaults and no binder.
pub fn exit_params(function: Gc<Function>) -> Option<ExitParams> {
    const BLOCKING: u32 = CodeFlags::GENERATOR.bits()
        | CodeFlags::COROUTINE.bits()
        | CodeFlags::ASYNC_GENERATOR.bits()
        | CodeFlags::JS.bits()
        | CodeFlags::VARKEYWORDS.bits();
    if usize::from(function.positional_arity()) == 4 {
        return Some(ExitParams::Exact);
    }
    let code = function.code();
    let positional = code.argcount();
    let packs = code.has_flags(CodeFlags::VARARGS)
        && code.flags() & BLOCKING == 0
        && code.kwonly() == 0
        && code.param_base() == 0
        && positional <= 4
        && code.param_count() == positional + 1;
    packs.then_some(ExitParams::Packed(positional))
}

/// Starts `WITH_EXIT` when `exit` is a bound plain Python method [`exit_params`] binds.
///
/// Pushes it with `(receiver, type, exception, traceback)` (three `None`s without an
/// exception; the arguments past a packing function's positional parameters in its `*args`
/// tuple) as a frame writing its raw result to `R[dst]`. `None` when the call must run
/// natively.
///
/// # Safety
/// As [`start`].
pub unsafe fn start_with_exit(
    st: &mut St,
    o: impl Operands,
    exit: Value,
    exception: Value,
    dst: usize,
) -> Option<Ctl> {
    let bound = Gc::<BoundMethod>::downcast(exit)?;
    let function = Gc::<Function>::exact(bound.function())?;
    let params = exit_params(function)?;
    let receiver = bound.receiver();
    if exception.is_none() && params == ExitParams::Exact {
        let args = [receiver, Value::NONE, Value::NONE, Value::NONE];
        // SAFETY: exact arity 4; caller contract.
        let pushed =
            unsafe { frame::enter_py_above(st, o, function, &args, AfterCall::Write(dst)) };
        return Some(pushed);
    }
    // SAFETY: caller contract.
    Some(unsafe { with_exit_frame(st, o, function, params, receiver, exception, dst) })
}

/// [`start_with_exit`] with an exception or a packing `__exit__`: reads the traceback (as
/// `exc::exit_with` does) and packs the `*args` tuple, then pushes the frame.
///
/// # Safety
/// As [`start_with_exit`].
unsafe fn with_exit_frame(
    st: &mut St,
    o: impl Operands,
    function: Gc<Function>,
    params: ExitParams,
    receiver: Value,
    exception: Value,
    dst: usize,
) -> Ctl {
    let args = if exception.is_none() {
        [receiver, Value::NONE, Value::NONE, Value::NONE]
    } else {
        let traceback = slow!(st, o, exit_traceback(st.th, exception));
        // SAFETY: caller contract.
        let rt = unsafe { probe(st) };
        let class = rt.type_of(exception).value(rt);
        [receiver, class, exception, traceback]
    };
    let positional = match params {
        ExitParams::Exact => 4,
        ExitParams::Packed(positional) => positional,
    };
    let mut bound = [Value::NONE; 5];
    bound[..positional].copy_from_slice(&args[..positional]);
    let mut count = positional;
    if let ExitParams::Packed(_) = params {
        // The packed values stay reachable while the tuple is made: the receiver through the
        // bound exit in `R[B]`, the class and the traceback through the exception in `R[C]`
        // (the collector never moves an object).
        let rest = &args[positional..];
        bound[count] = slow!(st, o, pack_exit_rest(st.th, rest.as_ptr(), rest.len()));
        count += 1;
    }
    // SAFETY: the values bind the function's parameters in order ([`exit_params`]); caller
    // contract.
    unsafe { frame::enter_py_above(st, o, function, &bound[..count], AfterCall::Write(dst)) }
}

/// The continuation of a returning `CONT` frame other than `CONT_INIT` and `CONT_DISCARD`:
/// runs the kind's post-step on the method's `result` and finishes the instruction (the table
/// in the module docs).
///
/// Returns `Ctl::Next` with `st.pc` at the next instruction (or a branch target), or
/// `Ctl::Raise` when the post-step raised.
///
/// # Safety
/// Called by `frame::return_cont` only: the frame is popped and uncounted, `st` is the
/// caller's (base, `KBASE`) with the caller published innermost at the instruction (`th.base`,
/// `th.pc = ret - 1`); `saved` holds the frame's saved words ([`frame::cont_saved_slots`]).
pub unsafe fn resume(
    st: &mut St,
    ret: FrameRet,
    info: FrameInfo,
    saved: [Value; MAX_SAVED_SLOTS],
    result: Value,
) -> Ctl {
    let flags = info.flags();
    let dst = info.ret_dst();
    let [a, b] = saved;
    st.pc = ret.pc();
    let id = frame::cont_id(flags);
    if let CONT_TRUTH | CONT_CONTAINS | CONT_COMPARE_BRANCH = id {
        // SAFETY: caller contract: the caller is published; the reference ends before any
        // other borrow of the thread.
        let rt = unsafe { Rt::from_thread(st.th) };
        let truth = match id {
            CONT_TRUTH if flags & TRUTH_LEN != 0 => {
                container::length_result(rt, result).map(|length| length != 0)
            }
            CONT_TRUTH => number::bool_result(rt, a, result),
            CONT_CONTAINS => compare::contains_result(rt, result),
            _ => {
                let Some((Operator::Compare(op), stage)) = decode(flags) else {
                    unreachable!("a compare-branch frame encodes a comparison");
                };
                compare::compare_resume_bool(rt, a, b, op, stage, result)
            }
        };
        let Ok(truth) = truth else {
            return Ctl::Raise;
        };
        // SAFETY: caller contract.
        return unsafe { use_truth(st, ret, flags, dst, truth) };
    }
    match id {
        CONT_NEXT => {
            // SAFETY: `ITER_NEXT`'s last word is its X word (the back edge); `dst` is its A.
            let displacement = unsafe {
                st.w(dst, result);
                (*ret.pc().sub(1)).x_displacement()
            };
            // SAFETY: caller contract; the verifier checked the target.
            unsafe { take_branch(st, displacement) }
        }
        CONT_MAP | CONT_FILTER => {
            // SAFETY: as above.
            let rt = unsafe { Rt::from_thread(st.th) };
            let (item, accepted) = if id == CONT_MAP {
                (result, Ok(true))
            } else {
                (a, number::truthy(rt, result))
            };
            match accepted {
                // SAFETY: caller contract.
                Ok(true) => unsafe { iter_call_item(st, ret, dst, item) },
                Ok(false) => {
                    // The source's next item: the `ITER_NEXT` runs again.
                    st.pc = caller_pc(ret, flags);
                    Ctl::Next
                }
                // As the native step's `container::next`: a `StopIteration` ends the loop.
                Err(_) if rt.catch(Exc::StopIteration) => Ctl::Next,
                Err(_) => Ctl::Raise,
            }
        }
        CONT_WITH_ENTER => {
            // SAFETY: `WITH_ENTER`'s verified two-slot output window.
            unsafe {
                st.w(dst, a);
                st.w(dst + 1, result);
            }
            Ctl::Next
        }
        CONT_GETATTR => {
            // SAFETY: `LOAD_ATTR`'s verified destination.
            unsafe { st.w(dst, result) };
            Ctl::Next
        }
        CONT_METHOD_ATTR => {
            // SAFETY: `LOAD_METHOD`'s verified method window.
            unsafe {
                st.w(dst, result);
                st.w(dst + 2, Value::NO_SELF);
            }
            Ctl::Next
        }
        _ => {
            // SAFETY: as above.
            let rt = unsafe { Rt::from_thread(st.th) };
            let finished = if id == CONT_ITER {
                container::iter_result(rt, a, result)
            } else {
                debug_assert_eq!(id, CONT_OPERATOR, "the remaining continuation");
                operator_resume(rt, flags, a, b, result)
            };
            let Ok(value) = finished else {
                return Ctl::Raise;
            };
            // SAFETY: the instruction's verified destination.
            unsafe { st.w(dst, value) };
            Ctl::Next
        }
    }
}

/// The protocol of a `CONT_OPERATOR` frame from the stage that ran, given that step's
/// `result`. Runs natively (a further Python step is called through the call hook).
fn operator_resume(rt: &mut Rt, flags: u16, a: Value, b: Value, result: Value) -> PyResult<Value> {
    let (operator, stage) = decode(flags).expect("written by `encode`");
    match operator {
        Operator::Binary(op, form) => number::operand_resume(rt, op, form, a, b, stage, result),
        Operator::Compare(op) => compare::compare_resume(rt, a, b, op, stage, result),
    }
}

/// Finishes a truth-testing instruction with `truth`: writes the bool, or takes the branch
/// re-read from the instruction ending just before `ret`.
///
/// # Safety
/// As [`resume`], with `st.pc == ret.pc()`.
unsafe fn use_truth(st: &mut St, ret: FrameRet, flags: u16, dst: usize, truth: bool) -> Ctl {
    let wide = flags & WIDE != 0;
    match flags & USE_MASK {
        USE_WRITE => {
            // SAFETY: the instruction's verified destination.
            unsafe { st.w(dst, Value::from_bool(truth ^ (flags & NEGATE != 0))) };
            Ctl::Next
        }
        USE_COMPARE => {
            // SAFETY: `BR_CMP_* A, B, C + X`: the X word is the last word, the core word is
            // before it, and a prefix (recorded in the flags) before that.
            let (displacement, c) = unsafe {
                let core = ret.pc().sub(2);
                let prefix = jump_prefix(flags);
                let c = if prefix == 0 {
                    (*core).c()
                } else {
                    // C is a flags byte; WIDE32 only extends the constant in B.
                    (*core).c() | ((*core.sub(prefix)).c() << 8)
                };
                ((*ret.pc().sub(1)).x_displacement(), c)
            };
            let cmp = CmpFlags::from_u8(c as u8).expect("a verified comparison-flags byte");
            if cmp.branches_on(truth ^ (cmp.op() == CmpOp::NotIn)) {
                // SAFETY: caller contract; the verifier checked the target.
                unsafe { take_branch(st, displacement) }
            } else {
                Ctl::Next
            }
        }
        sense => {
            // SAFETY: `BR_TRUE`/`BR_FALSE A, sD` have no X word: the core word is the last
            // word, and a prefix (recorded in the flags) before it.
            let displacement = unsafe {
                let core = ret.pc().sub(1);
                if wide {
                    Wide::new(*core.sub(1), *core).sd()
                } else {
                    (*core).sd()
                }
            };
            if truth == (sense == USE_IF_TRUE) {
                // SAFETY: caller contract; the verifier checked the target.
                unsafe { take_branch(st, displacement) }
            } else {
                Ctl::Next
            }
        }
    }
}

/// The taken side of a continuation's branch: the jump and, when it goes backwards, the D5
/// poll as `poll_after!` runs it in the generic variant (the instruction is published).
///
/// # Safety
/// As [`resume`], with `st.pc` just past the instruction; the target is an instruction start.
unsafe fn take_branch(st: &mut St, displacement: isize) -> Ctl {
    // SAFETY: caller contract.
    unsafe { st.jump(displacement) };
    // SAFETY: `st.th` is the running thread.
    if displacement < 0 && unsafe { (*st.th).pending_poll() } != 0 {
        // SAFETY: published by the caller; nothing else borrows the state.
        let vm = unsafe { VmThread::from_thread(st.th) };
        // The branch is complete: what the service runs (and collects) sees the frame at the
        // target, as after `hot::service`; a raise is located at the branch again.
        let branch = vm.rt.th.pc;
        vm.rt.th.pc = st.pc;
        if vm.service_eval_breaker().is_err() {
            vm.rt.th.pc = branch;
            return Ctl::Raise;
        }
    }
    Ctl::Next
}

/// `__getattribute__` alone, for [`start_getattr`]: the value, or `MISSING` for a miss.
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published (`slow!`).
#[cold]
#[inline(never)]
unsafe extern "C" fn getattribute(th: *mut Thread, object: Value, name: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    lookup_to_abi(attribute::getattribute_opt(rt, object, name))
}

/// The bound `__exit__` of `manager` (CPython's error when it has none), for
/// [`start_with_enter`].
///
/// # Safety
/// As [`getattribute`].
#[cold]
#[inline(never)]
unsafe extern "C" fn bind_exit(th: *mut Thread, manager: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    // A plain Python `__exit__` in the type's slot is what the special lookup finds, and an
    // exact function's `__get__` binds it: bind it without the lookup and the `__get__` call.
    if let Some(plan) = slots::python_slot(rt, rt.type_of(manager), Slot::Exit) {
        return to_abi(objects::descr::new_bound_method(rt, plan.function, manager));
    }
    to_abi(exc::special_context(rt, manager, Slot::Exit))
}

/// Binds and calls `manager.__enter__()` natively, for [`start_with_enter`] when `__enter__`
/// changed while `__exit__` was bound.
///
/// # Safety
/// As [`getattribute`].
#[cold]
#[inline(never)]
unsafe extern "C" fn call_enter(th: *mut Thread, manager: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let entered = exc::special_context(rt, manager, Slot::Enter)
        .and_then(|enter| objects::call::call(rt, enter, &[], Value::NONE));
    to_abi(entered)
}

/// The `__traceback__` of `exception`, for [`start_with_exit`].
///
/// # Safety
/// As [`getattribute`].
#[cold]
#[inline(never)]
unsafe extern "C" fn exit_traceback(th: *mut Thread, exception: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(exception_field(rt, exception, Name::Traceback))
}

/// The `*args` tuple of a packing `__exit__` ([`ExitParams::Packed`]): the `len` values at
/// `values` (the shared empty tuple for none).
///
/// # Safety
/// As [`getattribute`]; `values` points to `len` rooted values.
#[cold]
#[inline(never)]
unsafe extern "C" fn pack_exit_rest(th: *mut Thread, values: *const Value, len: usize) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: caller contract.
    let values = unsafe { core::slice::from_raw_parts(values, len) };
    to_abi(tuple::from_slice(rt, values))
}
