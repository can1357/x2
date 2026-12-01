//! The number protocol: binary, in-place, ternary and unary arithmetic with the full
//! `__op__` / `__rop__` / `__iop__` dispatch, truthiness, `__index__` and integer
//! conversion.
//!
//! **Fast dispatch.** When both operands are exact builtin numbers (immediate `int` /
//! `bool`, big `int`, `float`) the whole operation is `numeric::binary` /
//! `numeric::unary` / `numeric::pow_mod`; `str + str`, `list + list` and `tuple + tuple` go
//! straight to their `concat`, and `list += list|tuple` to `list::extend`.
//!
//! **Generic dispatch** (CPython's `binary_op1`, Python's documented rules): if `type(b)`
//! is a proper subclass of `type(a)` that provides a different `__rop__`, try `b.__rop__(a)`
//! first; then `a.__op__(b)`; then, if the types differ and it was not tried yet,
//! `b.__rop__(a)`. `NotImplemented` moves on to the next candidate.
//!
//! **Sequences.** The `__add__` / `__mul__` / `__rmul__` / `__iadd__` / `__imul__` (and
//! only those; `str.__mod__` is a real number method) of builtin sequences
//! (`str`, `bytes`, `bytearray`, `list`, `tuple`) are CPython's `sq_concat` / `sq_repeat`
//! wrappers, not number methods: they raise instead of returning `NotImplemented`. The
//! number stage therefore skips a slot whose value is still the builtin sequence's own
//! method, and calls it only after both number candidates declined, exactly where CPython
//! falls back to the sequence slots. That keeps `[] + X()` reaching `X.__radd__` and still
//! produces `can only concatenate list (not "int") to list`.
//!
//! Per-type entry points used here: `numeric::{binary, unary, pow_mod}`,
//! `string::concat`, `list::{concat, extend}`, `tuple::concat`, `int::to_exact`,
//! `int::to_i64`, `int::to_f64`, `int::is_negative`, `float::to_int`, `float::value_of`, and
//! the `len`-style length check from [`crate::container`].

use core::hint::cold_path;

use abi::{Kind, Value};

use crate::bytes;
use crate::call::call_method_value;
use crate::container::length_result;
use crate::descr::NativeFunction;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult, Raised};
use crate::format as formatting;
use crate::layout::Gc;
use crate::list::{self, List};
use crate::mro;
use crate::names::Slot;
use crate::numeric;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::{Type, TypeFlags};
use crate::typeops;
use crate::warnings;
use crate::{float, int};

/// The int `0`.
const ZERO: Value = small_int(0);
/// The int `1`.
const ONE: Value = small_int(1);

/// An immediate int known at compile time to be in range.
const fn small_int(value: i64) -> Value {
    match Value::int(value) {
        Some(int) => int,
        None => panic!("constant outside the immediate int range"),
    }
}

/// A binary operator, in the order of the `ADD`…`OR` opcode family, plus `divmod()`.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum BinOp {
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `@`
    MatMul,
    /// `/`
    TrueDiv,
    /// `//`
    FloorDiv,
    /// `%`
    Mod,
    /// `**` (two-argument `pow`)
    Pow,
    /// `<<`
    LShift,
    /// `>>`
    RShift,
    /// `&`
    And,
    /// `^`
    Xor,
    /// `|`
    Or,
    /// `divmod(a, b)`
    DivMod,
}

impl BinOp {
    /// The operators of the `ADD`…`OR` opcode family, in opcode order (`ADDVV + i` is
    /// `ALL[i]`); `DivMod` comes last.
    pub const ALL: [Self; 14] = [
        Self::Add,
        Self::Sub,
        Self::Mul,
        Self::MatMul,
        Self::TrueDiv,
        Self::FloorDiv,
        Self::Mod,
        Self::Pow,
        Self::LShift,
        Self::RShift,
        Self::And,
        Self::Xor,
        Self::Or,
        Self::DivMod,
    ];

    /// The forward special method, `__add__`.
    pub const fn slot(self) -> Slot {
        match self {
            Self::Add => Slot::Add,
            Self::Sub => Slot::Sub,
            Self::Mul => Slot::Mul,
            Self::MatMul => Slot::MatMul,
            Self::TrueDiv => Slot::TrueDiv,
            Self::FloorDiv => Slot::FloorDiv,
            Self::Mod => Slot::Mod,
            Self::Pow => Slot::Pow,
            Self::LShift => Slot::LShift,
            Self::RShift => Slot::RShift,
            Self::And => Slot::And,
            Self::Xor => Slot::Xor,
            Self::Or => Slot::Or,
            Self::DivMod => Slot::DivMod,
        }
    }

    /// The reflected special method, `__radd__`.
    pub const fn reflected_slot(self) -> Slot {
        match self {
            Self::Add => Slot::RAdd,
            Self::Sub => Slot::RSub,
            Self::Mul => Slot::RMul,
            Self::MatMul => Slot::RMatMul,
            Self::TrueDiv => Slot::RTrueDiv,
            Self::FloorDiv => Slot::RFloorDiv,
            Self::Mod => Slot::RMod,
            Self::Pow => Slot::RPow,
            Self::LShift => Slot::RLShift,
            Self::RShift => Slot::RRShift,
            Self::And => Slot::RAnd,
            Self::Xor => Slot::RXor,
            Self::Or => Slot::ROr,
            Self::DivMod => Slot::RDivMod,
        }
    }

    /// The in-place special method, `__iadd__`; `divmod` has none.
    pub const fn inplace_slot(self) -> Option<Slot> {
        Some(match self {
            Self::Add => Slot::IAdd,
            Self::Sub => Slot::ISub,
            Self::Mul => Slot::IMul,
            Self::MatMul => Slot::IMatMul,
            Self::TrueDiv => Slot::ITrueDiv,
            Self::FloorDiv => Slot::IFloorDiv,
            Self::Mod => Slot::IMod,
            Self::Pow => Slot::IPow,
            Self::LShift => Slot::ILShift,
            Self::RShift => Slot::IRShift,
            Self::And => Slot::IAnd,
            Self::Xor => Slot::IXor,
            Self::Or => Slot::IOr,
            Self::DivMod => return None,
        })
    }

    /// The operator as CPython's "unsupported operand type(s)" message spells it.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::MatMul => "@",
            Self::TrueDiv => "/",
            Self::FloorDiv => "//",
            Self::Mod => "%",
            Self::Pow => "** or pow()",
            Self::LShift => "<<",
            Self::RShift => ">>",
            Self::And => "&",
            Self::Xor => "^",
            Self::Or => "|",
            Self::DivMod => "divmod()",
        }
    }

    /// The augmented-assignment spelling for the same message, `+=`.
    pub const fn inplace_symbol(self) -> &'static str {
        match self {
            Self::Add => "+=",
            Self::Sub => "-=",
            Self::Mul => "*=",
            Self::MatMul => "@=",
            Self::TrueDiv => "/=",
            Self::FloorDiv => "//=",
            Self::Mod => "%=",
            Self::Pow => "**=",
            Self::LShift => "<<=",
            Self::RShift => ">>=",
            Self::And => "&=",
            Self::Xor => "^=",
            Self::Or => "|=",
            Self::DivMod => "divmod()",
        }
    }
}

/// A unary operator.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum UnaryOp {
    /// `-x`
    Neg,
    /// `+x`
    Pos,
    /// `~x`
    Invert,
    /// `abs(x)`
    Abs,
}

impl UnaryOp {
    /// The special method.
    pub const fn slot(self) -> Slot {
        match self {
            Self::Neg => Slot::Neg,
            Self::Pos => Slot::Pos,
            Self::Invert => Slot::Invert,
            Self::Abs => Slot::Abs,
        }
    }

    /// The operator as CPython's "bad operand type" message spells it.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Neg => "unary -",
            Self::Pos => "unary +",
            Self::Invert => "unary ~",
            Self::Abs => "abs()",
        }
    }
}

/// True for exact builtin numbers: immediate `int` and `bool`, big `int`, `float` (never
/// `complex`, which is a heap object reached through its slots).
#[inline(always)]
pub const fn is_exact_number(value: Value) -> bool {
    value.is_int_or_bool() || value.is_float() || value.is_bigint()
}

/// `a op b`.
pub fn binary_op(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    if is_exact_number(a) && is_exact_number(b) {
        return numeric::binary(rt, op, a, b);
    }
    if op == BinOp::Add
        && let Some(result) = concat_exact(rt, a, b)
    {
        return result;
    }
    if op == BinOp::Mul
        && b.is_int()
        && let Some(list) = Gc::<List>::exact(a)
        && let Ok(repeats) = isize::try_from(b.as_int())
    {
        return list::repeat(rt, list, repeats);
    }
    // `str % x` runs `str.__mod__` unless x's type is a proper str subclass, whose
    // `__rmod__` would get priority.
    if op == BinOp::Mod
        && let Some(template) = Gc::<Str>::exact(a)
        && (b.is_str() || !rt.has_type_flags(b, TypeFlags::STR_SUBCLASS))
    {
        return formatting::percent_str(rt, template, b);
    }
    let result = binary_number(rt, op, a, b)?;
    if !result.is_not_implemented() {
        return Ok(result);
    }
    // SAFETY: no certificate is claimed.
    unsafe { operator_fallback::<false>(rt, op, OperatorForm::Binary, a, b) }
}

/// `a op= b`: `__iop__`, then the binary protocol, then the sequence in-place methods.
/// Returns the value to store back into the target.
pub fn inplace_op(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    // SAFETY: no certificate is claimed.
    unsafe { inplace_op_impl::<false>(rt, op, a, b) }
}

/// [`inplace_op`] from the bytecode slow path of the in-place operators: the byte sequences'
/// `+=` and the native sequence in-place methods (`bytearray.__iadd__`, `__imul__`) get the
/// call-window certificate, so a resize collects obsolete views from the driver floor up
/// ([`crate::buffer::ExportCounter::held_from_frame`]).
///
/// # Safety
/// The published frame roots `a` and `b`, and the caller holds nothing else.
pub unsafe fn inplace_op_from_frame(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    // SAFETY: caller contract.
    unsafe { inplace_op_impl::<true>(rt, op, a, b) }
}

/// # Safety
/// When `FROM_FRAME`, as for [`inplace_op_from_frame`].
#[inline(always)]
unsafe fn inplace_op_impl<const FROM_FRAME: bool>(
    rt: &mut Rt,
    op: BinOp,
    a: Value,
    b: Value,
) -> PyResult<Value> {
    if is_exact_number(a) && is_exact_number(b) {
        if !numeric::supports(op, a, b) {
            // The in-place form names its own operator (`<<=`, `@=`).
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "unsupported operand type(s) for {}: '{}' and '{}'",
                    op.inplace_symbol(),
                    rt.type_name(a),
                    rt.type_name(b)
                ),
            ));
        }
        return numeric::binary(rt, op, a, b);
    }
    if op == BinOp::Add
        && let Some(target) = Gc::<List>::exact(a)
        && (b.is_list() || b.is_tuple())
    {
        list::extend(rt, target, b)?;
        return Ok(a);
    }
    if op == BinOp::Add
        // SAFETY: caller contract when `FROM_FRAME`.
        && let Some(result) = unsafe { bytes::inplace_concat_exact(rt, a, b, FROM_FRAME) }
    {
        return result;
    }
    let result = inplace_number(rt, op, a, b)?;
    if !result.is_not_implemented() {
        return Ok(result);
    }
    // SAFETY: caller contract when `FROM_FRAME`.
    unsafe { operator_fallback::<FROM_FRAME>(rt, op, OperatorForm::InPlace, a, b) }
}

/// What follows a declined number protocol: the sequence methods, then the
/// "unsupported operand type(s)" `TypeError`. `FROM_FRAME` as for [`inplace_op_from_frame`].
///
/// # Safety
/// When `FROM_FRAME`, as for [`inplace_op_from_frame`].
unsafe fn operator_fallback<const FROM_FRAME: bool>(
    rt: &mut Rt,
    op: BinOp,
    form: OperatorForm,
    a: Value,
    b: Value,
) -> PyResult<Value> {
    // SAFETY: caller contract when `FROM_FRAME`.
    if let Some(result) = unsafe { sequence_fallback::<FROM_FRAME>(rt, op, a, b, form) } {
        return result;
    }
    let symbol = match form {
        OperatorForm::Binary => op.symbol(),
        OperatorForm::InPlace => op.inplace_symbol(),
    };
    Err(unsupported(rt, symbol, a, b))
}

/// The in-place number protocol without the sequence fallback or final `TypeError`.
fn inplace_number(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    run_operands(rt, op, OperatorForm::InPlace, a, b, None, None)
}

/// Where the operator protocol stands: the step whose call just ran, so the protocol can
/// resume after it (the vm runs Python special methods as frames; objects-api §16.4).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OperandStage {
    /// `a.__iop__(b)` (in-place operators only).
    InPlace,
    /// `b.__rop__(a)` ahead of the forward call: `type(b)` is a proper subclass of `type(a)`
    /// that provides its own reflected method.
    Priority,
    /// `a.__op__(b)` when no priority call ran.
    Forward,
    /// `a.__op__(b)` after the priority call declined.
    ForwardAfterPriority,
    /// `b.__rop__(a)` after the forward call.
    Reflected,
}

/// One call of the operator protocol: `method(receiver, other)`.
#[derive(Clone, Copy, Debug)]
pub struct OperandCall {
    /// The unbound special method (a slot entry), called like [`call_method_value`].
    pub method: Value,
    /// Its receiver.
    pub receiver: Value,
    /// The other operand.
    pub other: Value,
    /// Which step this is; pass it to the resume function with the call's result.
    pub stage: OperandStage,
}

/// Whether an operator is the binary or the augmented-assignment form.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OperatorForm {
    /// `a + b`: forward and reflected methods; sequence `sq_concat`/`sq_repeat`.
    Binary,
    /// `a += b`: `__iadd__` first, then the binary protocol; `sq_inplace_*` first.
    InPlace,
}

/// The next number-protocol call of `a op b` after the step `after`.
///
/// The next number-protocol call of `a op b` (CPython's `binary_op1`, preceded by the
/// in-place method for [`OperatorForm::InPlace`]) after the step `after` (`None`: from the
/// start); `None` when no candidate is left.
///
/// Pure; slots are looked up when asked, as CPython's slot wrappers look up the special methods at call time. The vm calls this only
/// after its own exact-builtin fast paths, which [`binary_op`] and [`inplace_op`] also take.
pub fn operand_call(
    rt: &Rt,
    op: BinOp,
    form: OperatorForm,
    a: Value,
    b: Value,
    after: Option<OperandStage>,
) -> Option<OperandCall> {
    let (ta, tb) = (rt.type_of(a), rt.type_of(b));
    let reflected = || {
        if ta == tb {
            None
        } else {
            number_slot(tb, op.reflected_slot())
        }
    };
    let priority = || {
        reflected()
            .filter(|&method| {
                mro::is_subtype(tb, ta) && number_slot(ta, op.reflected_slot()) != Some(method)
            })
            .map(|method| OperandCall {
                method,
                receiver: b,
                other: a,
                stage: OperandStage::Priority,
            })
    };
    let forward = |stage| {
        number_slot(ta, op.slot()).map(|method| OperandCall {
            method,
            receiver: a,
            other: b,
            stage,
        })
    };
    let last = || {
        reflected().map(|method| OperandCall {
            method,
            receiver: b,
            other: a,
            stage: OperandStage::Reflected,
        })
    };
    let binary = || {
        priority()
            .or_else(|| forward(OperandStage::Forward))
            .or_else(last)
    };
    match after {
        None => {
            if form == OperatorForm::InPlace
                && let Some(slot) = op.inplace_slot()
                && let Some(method) = number_slot(ta, slot)
            {
                return Some(OperandCall {
                    method,
                    receiver: a,
                    other: b,
                    stage: OperandStage::InPlace,
                });
            }
            binary()
        }
        Some(OperandStage::InPlace) => binary(),
        // The priority call was the reflected candidate, so it is not tried again.
        Some(OperandStage::Priority) => forward(OperandStage::ForwardAfterPriority),
        Some(OperandStage::Forward) => last(),
        Some(OperandStage::ForwardAfterPriority | OperandStage::Reflected) => None,
    }
}

/// Continues the operator protocol of `a op b` after a call returned `result`.
///
/// Continues `a op b` after the call of step `stage` returned `result`: the result itself
/// unless it is `NotImplemented`, else the remaining candidates (run natively), the sequence
/// methods and the "unsupported operand type(s)" `TypeError`.
///
/// For [`OperatorForm::InPlace`], the returned value is what to store back.
pub fn operand_resume(
    rt: &mut Rt,
    op: BinOp,
    form: OperatorForm,
    a: Value,
    b: Value,
    stage: OperandStage,
    result: Value,
) -> PyResult<Value> {
    if !result.is_not_implemented() {
        return Ok(result);
    }
    let result = run_operands(rt, op, form, a, b, None, Some(stage))?;
    if !result.is_not_implemented() {
        return Ok(result);
    }
    // SAFETY: no certificate is claimed.
    unsafe { operator_fallback::<false>(rt, op, form, a, b) }
}

/// Runs the number protocol natively after the step `after`: the first result that is not
/// `NotImplemented`, or `NotImplemented` when every candidate declined. `extra` (the
/// three-argument `pow` modulus) follows the other operand in every call.
fn run_operands(
    rt: &mut Rt,
    op: BinOp,
    form: OperatorForm,
    a: Value,
    b: Value,
    extra: Option<Value>,
    mut after: Option<OperandStage>,
) -> PyResult<Value> {
    while let Some(call) = operand_call(rt, op, form, a, b, after) {
        let result = call_operand(rt, call.method, call.receiver, call.other, extra)?;
        if !result.is_not_implemented() {
            return Ok(result);
        }
        after = Some(call.stage);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

/// `pow(a, b, modulus)`; a `Value::NONE` modulus is the two-argument form. The three-argument
/// form tries `a.__pow__(b, modulus)`, then `b.__rpow__(a, modulus)` (Python 3.14).
pub fn power(rt: &mut Rt, a: Value, b: Value, modulus: Value) -> PyResult<Value> {
    if modulus.is_none() {
        return binary_op(rt, BinOp::Pow, a, b);
    }
    if is_exact_number(a) && is_exact_number(b) && is_exact_number(modulus) {
        return numeric::pow_mod(rt, a, b, modulus);
    }
    let result = run_operands(
        rt,
        BinOp::Pow,
        OperatorForm::Binary,
        a,
        b,
        Some(modulus),
        None,
    )?;
    if !result.is_not_implemented() {
        return Ok(result);
    }
    let names = (rt.type_name(a), rt.type_name(b), rt.type_name(modulus));
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "unsupported operand type(s) for ** or pow(): '{}', '{}', '{}'",
            names.0, names.1, names.2
        ),
    ))
}

/// `-a`, `+a`, `~a`, `abs(a)`.
pub fn unary_op(rt: &mut Rt, op: UnaryOp, a: Value) -> PyResult<Value> {
    if is_exact_number(a) {
        return numeric::unary(rt, op, a);
    }
    if let Some(method) = rt.type_of(a).slot(op.slot()) {
        return call_method_value(rt, method, a, &[], Value::NONE);
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "bad operand type for {}: '{}'",
            op.symbol(),
            rt.type_name(a)
        ),
    ))
}

/// Validates what `receiver.__bool__()` returned: exactly a `bool`.
pub fn bool_result(rt: &mut Rt, receiver: Value, result: Value) -> PyResult<bool> {
    if result.is_bool() {
        return Ok(result.as_bool());
    }
    Err(typeops::bad_result(
        rt, receiver, "__bool__", "a bool", result,
    ))
}

/// `bool(value)`: `__bool__`, else `__len__`, else true.
pub fn truthy(rt: &mut Rt, value: Value) -> PyResult<bool> {
    match value.kind() {
        Kind::Bool => return Ok(value.as_bool()),
        Kind::None => return Ok(false),
        Kind::Int => return Ok(value.as_int() != 0),
        Kind::Float => return Ok(value.as_f64() != 0.0),
        Kind::BigInt | Kind::Func => return Ok(true),
        Kind::Str => return Ok(Gc::<Str>::exact(value).is_some_and(|s| string::len(s) != 0)),
        Kind::List => return Ok(Gc::<List>::exact(value).is_some_and(|l| list::len(l) != 0)),
        Kind::Tuple => return Ok(Gc::<Tuple>::exact(value).is_some_and(|t| tuple::len(t) != 0)),
        Kind::Dict => return Ok(Gc::<Dict>::exact(value).is_some_and(|d| dict::len(d) != 0)),
        Kind::Special if value.is_undefined() => return Ok(false),
        Kind::Special if value.is_not_implemented() => {
            return Err(rt.raise(
                Exc::TypeError,
                "NotImplemented should not be used in a boolean context",
            ));
        }
        Kind::Special => return Ok(true),
        Kind::Obj => {}
    }
    let ty = rt.type_of(value);
    if let Some(method) = ty.slot(Slot::Bool) {
        if method.is_none() {
            // `__bool__ = None` blocks the protocol (CPython's `slot_nb_bool`).
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "'{}' cannot be interpreted as a boolean",
                    rt.type_name(value)
                ),
            ));
        }
        let result = call_method_value(rt, method, value, &[], Value::NONE)?;
        return bool_result(rt, value, result);
    }
    if let Some(method) = ty.slot(Slot::Len) {
        let length = call_method_value(rt, method, value, &[], Value::NONE)?;
        return Ok(length_result(rt, length)? != 0);
    }
    Ok(true)
}

/// Converts a value using `operator.index`.
///
/// `operator.index(value)` as an exact `int` (immediate or big): ints pass through, `bool`
/// and int subclasses are converted by value (an `__index__` overridden on an int subclass is
/// not consulted, as in CPython), anything else goes through `__index__`.
pub fn index(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if let Some(exact) = exact_int(rt, value)? {
        return Ok(exact);
    }
    let Some(method) = rt.type_of(value).slot(Slot::Index) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "'{}' object cannot be interpreted as an integer",
                rt.type_name(value)
            ),
        ));
    };
    let result = call_method_value(rt, method, value, &[], Value::NONE)?;
    if let Some(exact) = exact_int(rt, result)? {
        warnings::int_subclass_result(rt, value, "__index__", result)?;
        return Ok(exact);
    }
    Err(typeops::bad_result(
        rt,
        value,
        "__index__",
        "an int",
        result,
    ))
}

/// Converts an index to a machine integer.
///
/// `PyNumber_AsSsize_t`: [`index`] as a machine integer. Out of range, raises `overflow`
/// with CPython's "cannot fit 'X' into an index-sized integer" (`X` is the type of `value`
/// itself, not of its `__index__` result), or clamps to `isize::MIN` / `isize::MAX` when
/// `overflow` is `None` (slice bounds).
pub fn index_isize(rt: &mut Rt, value: Value, overflow: Option<Exc>) -> PyResult<isize> {
    let exact = index(rt, value)?;
    if let Some(fits) = int::to_isize(exact) {
        return Ok(fits);
    }
    cold_path();
    match overflow {
        Some(exc) => Err(rt.raise(
            exc,
            format_args!(
                "cannot fit '{}' into an index-sized integer",
                rt.type_name(value)
            ),
        )),
        None if int::is_negative(exact) => Ok(isize::MIN),
        None => Ok(isize::MAX),
    }
}

/// Converts a non-text value to an integer.
///
/// `int(value)` for a non-text argument (`PyNumber_Long`). Exact ints, `bool` and exact
/// floats convert directly; every other value, int and float subclasses included, goes
/// through its type's `__int__` (so an override wins; `int.__int__` / `float.__int__` are
/// inherited otherwise), then `__index__`. `__trunc__` is not consulted (3.14). Text and
/// bytes parsing belongs to `int.__new__`.
pub fn to_int(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_int() || value.is_bigint() {
        return Ok(value);
    }
    if value.is_bool() {
        return Ok(if value.as_bool() { ONE } else { ZERO });
    }
    if value.is_float() {
        return float::to_int(rt, value.as_f64());
    }
    let ty = rt.type_of(value);
    if let Some(method) = ty.slot(Slot::Int) {
        let result = call_method_value(rt, method, value, &[], Value::NONE)?;
        if let Some(exact) = exact_int(rt, result)? {
            warnings::int_subclass_result(rt, value, "__int__", result)?;
            return Ok(exact);
        }
        return Err(typeops::bad_result(rt, value, "__int__", "an int", result));
    }
    if ty.slot(Slot::Index).is_some() {
        return index(rt, value);
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "int() argument must be a string, a bytes-like object or a real number, not '{}'",
            rt.type_name(value)
        ),
    ))
}

/// Converts a non-text value to a float.
///
/// `float(value)` for a non-text argument (`PyNumber_Float`), as an exact float. Exact
/// floats pass through and exact ints convert directly; every other value, float and int
/// subclasses included, goes through its type's `__float__` (an override wins), then
/// `__index__`. Text parsing belongs to `float.__new__`.
pub fn to_float(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if value.is_float() {
        return Ok(value);
    }
    if value.is_int_or_bool() || value.is_bigint() {
        return exact_int_to_f64(rt, value).map(Value::from_f64);
    }
    let ty = rt.type_of(value);
    if let Some(method) = ty.slot(Slot::Float) {
        return float_result(rt, value, method).map(Value::from_f64);
    }
    if ty.slot(Slot::Index).is_some() {
        let exact = index(rt, value)?;
        return exact_int_to_f64(rt, exact).map(Value::from_f64);
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "float() argument must be a string or a real number, not '{}'",
            rt.type_name(value)
        ),
    ))
}

/// Converts a real number to a machine float.
///
/// `PyFloat_AsDouble`: the machine float of a real number, as `math` functions and
/// `complex()` read their arguments. Unlike [`to_float`], a float subclass instance gives
/// its stored value without consulting an overridden `__float__`; anything else goes through
/// `__float__`, then `__index__`.
pub fn as_f64(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if value.is_float() {
        return Ok(value.as_f64());
    }
    if value.is_int_or_bool() || value.is_bigint() {
        return exact_int_to_f64(rt, value);
    }
    if rt.has_type_flags(value, TypeFlags::FLOAT_SUBCLASS) {
        return Ok(float::value_of(rt, value));
    }
    let ty = rt.type_of(value);
    if let Some(method) = ty.slot(Slot::Float) {
        return float_result(rt, value, method);
    }
    if ty.slot(Slot::Index).is_some() {
        let exact = index(rt, value)?;
        return exact_int_to_f64(rt, exact);
    }
    Err(rt.raise(
        Exc::TypeError,
        format_args!("must be real number, not {}", rt.type_name(value)),
    ))
}

/// Calls `value`'s `__float__` and checks the result: an exact float, or a float subclass
/// instance whose stored value is used.
fn float_result(rt: &mut Rt, value: Value, method: Value) -> PyResult<f64> {
    let result = call_method_value(rt, method, value, &[], Value::NONE)?;
    if result.is_float() {
        return Ok(result.as_f64());
    }
    if rt.has_type_flags(result, TypeFlags::FLOAT_SUBCLASS) {
        warnings::float_subclass_result(rt, value, result)?;
        return Ok(float::value_of(rt, result));
    }
    Err(typeops::bad_result(
        rt,
        value,
        "__float__",
        "a float",
        result,
    ))
}

/// An exact int (or bool) as a float; `OverflowError` beyond the float range.
fn exact_int_to_f64(rt: &mut Rt, value: Value) -> PyResult<f64> {
    if value.is_int_or_bool() {
        return Ok(value.as_int() as f64);
    }
    int::to_f64(rt, value)
}

/// `value` as an exact int if it is any kind of int; `None` for everything else.
fn exact_int(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    if value.is_int() || value.is_bigint() {
        return Ok(Some(value));
    }
    if value.is_bool() {
        return Ok(Some(if value.as_bool() { ONE } else { ZERO }));
    }
    if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return int::to_exact(rt, value).map(Some);
    }
    Ok(None)
}

/// `str + str`, `list + list`, `tuple + tuple` on exact operands.
fn concat_exact(rt: &mut Rt, a: Value, b: Value) -> Option<PyResult<Value>> {
    if let (Some(x), Some(y)) = (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) {
        return Some(string::concat(rt, x, y));
    }
    if let (Some(x), Some(y)) = (Gc::<List>::exact(a), Gc::<List>::exact(b)) {
        return Some(list::concat(rt, x, y));
    }
    if let (Some(x), Some(y)) = (Gc::<Tuple>::exact(a), Gc::<Tuple>::exact(b)) {
        return Some(tuple::concat(rt, x, y));
    }
    bytes::concat_exact(rt, a, b)
}

/// The number stage of a binary operation; `NotImplemented` when every candidate declined.
fn binary_number(rt: &mut Rt, op: BinOp, a: Value, b: Value) -> PyResult<Value> {
    run_operands(rt, op, OperatorForm::Binary, a, b, None, None)
}

/// Calls `method(self_, other)` or `method(self_, other, extra)`.
fn call_operand(
    rt: &mut Rt,
    method: Value,
    self_: Value,
    other: Value,
    extra: Option<Value>,
) -> PyResult<Value> {
    match extra {
        None => call_method_value(rt, method, self_, &[other], Value::NONE),
        Some(third) => call_method_value(rt, method, self_, &[other, third], Value::NONE),
    }
}

/// CPython's fallback to the sequence slots after the number stage declined: `None` when the
/// operands are not builtin sequences (or the operator has no sequence form).
///
/// # Safety
/// When `FROM_FRAME`, as for [`inplace_op_from_frame`].
unsafe fn sequence_fallback<const FROM_FRAME: bool>(
    rt: &mut Rt,
    op: BinOp,
    a: Value,
    b: Value,
    stage: OperatorForm,
) -> Option<PyResult<Value>> {
    let ta = rt.type_of(a);
    let (inplace, binary) = match op {
        BinOp::Add => (Slot::IAdd, Slot::Add),
        BinOp::Mul => (Slot::IMul, Slot::Mul),
        _ => return None,
    };
    let left = match stage {
        OperatorForm::InPlace => sequence_method(ta, inplace),
        OperatorForm::Binary => None,
    }
    .or_else(|| sequence_method(ta, binary));
    if let Some(method) = left {
        return Some(if op == BinOp::Mul {
            // SAFETY: caller contract when `FROM_FRAME`.
            unsafe { repeat_slot::<FROM_FRAME>(rt, method, a, b) }
        } else if FROM_FRAME {
            // SAFETY: caller contract: the frame roots both operands.
            unsafe { crate::descr::call_slot_from_frame(rt, method, a, &[b]) }
        } else {
            call_method_value(rt, method, a, &[b], Value::NONE)
        });
    }
    if op == BinOp::Mul {
        let tb = rt.type_of(b);
        if let Some(method) = sequence_method(tb, Slot::Mul) {
            // SAFETY: caller contract when `FROM_FRAME`.
            return Some(unsafe { repeat_slot::<FROM_FRAME>(rt, method, b, a) });
        }
    }
    None
}

/// CPython's `sequence_repeat` for the operator forms of `*` and `*=`: `count` must support
/// `__index__` (else `can't multiply sequence by non-int of type 'X'`), is converted once
/// with `OverflowError` on overflow, and the sequence's repeat method receives the exact int.
/// Calling the method directly (`[].__mul__('x')`) reports the method's own error instead.
///
/// # Safety
/// When `FROM_FRAME`, as for [`inplace_op_from_frame`].
unsafe fn repeat_slot<const FROM_FRAME: bool>(
    rt: &mut Rt,
    method: Value,
    sequence: Value,
    count: Value,
) -> PyResult<Value> {
    let indexable = count.is_int_or_bool()
        || count.is_bigint()
        || rt.type_of(count).slot(Slot::Index).is_some();
    if !indexable {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "can't multiply sequence by non-int of type '{}'",
                rt.type_name(count)
            ),
        ));
    }
    let times = index_isize(rt, count, Some(Exc::OverflowError))?;
    let times = int::from_i64(rt, times as i64)?;
    if FROM_FRAME && !times.is_heap() {
        // SAFETY: caller contract: the frame roots the sequence; the count is immediate.
        return unsafe { crate::descr::call_slot_from_frame(rt, method, sequence, &[times]) };
    }
    call_method_value(rt, method, sequence, &[times], Value::NONE)
}

/// A declared native sequence wrapper inherited from its defining receiver type.
fn native_sequence_descriptor(ty: Gc<Type>, method: Value) -> bool {
    let Some(function) = Gc::<NativeFunction>::downcast(method) else {
        return false;
    };
    if !function.def().sequence_slot {
        return false;
    }
    function
        .owner()
        .is_some_and(|owner| ty == owner || mro::is_subtype(ty, owner))
}

/// The concrete `sq_concat/sq_repeat/sq_inplace`_* wrapper, when the current dunder is one.
fn sequence_method(ty: Gc<Type>, slot: Slot) -> Option<Value> {
    if !matches!(
        slot,
        Slot::Add | Slot::Mul | Slot::RMul | Slot::IAdd | Slot::IMul
    ) {
        return None;
    }
    let method = ty.slot(slot)?;
    native_sequence_descriptor(ty, method).then_some(method)
}

/// Whether a native or inherited concat wrapper currently occupies the type's add slot.
pub fn has_sequence_concat(ty: Gc<Type>) -> bool {
    sequence_method(ty, Slot::Add).is_some()
}

/// Numeric slot inheritance groups forward/reflected operations. A Python override of
/// either multiply method activates the inherited wrapper in `nb_multiply` as well.
fn number_slot(ty: Gc<Type>, slot: Slot) -> Option<Value> {
    let bit = slot as u32;
    if bit < 128 && ty.c_number_absent.get() & (1_u128 << bit) != 0 {
        return None;
    }
    let method = ty.slot(slot)?;
    if !matches!(
        slot,
        Slot::Add | Slot::Mul | Slot::RMul | Slot::IAdd | Slot::IMul
    ) || !native_sequence_descriptor(ty, method)
    {
        return Some(method);
    }
    let paired = match slot {
        Slot::Add => ty.slot(Slot::RAdd),
        Slot::Mul => ty.slot(Slot::RMul),
        Slot::RMul => ty.slot(Slot::Mul),
        _ => None,
    };
    if paired.is_some_and(|paired| !native_sequence_descriptor(ty, paired)) {
        Some(method)
    } else {
        None
    }
}

/// CPython's sequence check, distinct from the pattern-matching SEQUENCE flag.
fn sequence_check(rt: &Rt, value: Value) -> bool {
    !rt.has_type_flags(value, TypeFlags::DICT_SUBCLASS)
        && !rt.is_exact(value, BuiltinType::MappingProxy)
        && crate::container::sequence_item(rt.type_of(value))
}

/// The abstract concat/repeat protocol preserves user exceptions and detects only a final
/// `NotImplemented` result; it must not infer that result by catching `TypeError`.
fn abstract_sequence(
    rt: &mut Rt,
    op: BinOp,
    a: Value,
    b: Value,
    stage: OperatorForm,
) -> PyResult<Value> {
    let ty = rt.type_of(a);
    // A C type's own `sq_concat`/`sq_repeat` (and in-place forms) come first, as in
    // CPython, even when its `__add__`/`__mul__` is a number slot (numpy's arrays).
    if ty.has_flags(TypeFlags::C_SEQUENCE)
        && let Some(hook) = rt.shared.get().c_sequence_hook
    {
        let operation = match (op == BinOp::Add, stage == OperatorForm::InPlace) {
            (true, false) => SequenceOp::Concat,
            (true, true) => SequenceOp::InPlaceConcat,
            (false, false) => SequenceOp::Repeat,
            (false, true) => SequenceOp::InPlaceRepeat,
        };
        if let Some(result) = hook(rt, operation, a, b) {
            return result;
        }
    }
    let (inplace, forward) = if op == BinOp::Add {
        (Slot::IAdd, Slot::Add)
    } else {
        (Slot::IMul, Slot::Mul)
    };
    let method = if stage == OperatorForm::InPlace {
        sequence_method(ty, inplace)
    } else {
        None
    }
    .or_else(|| sequence_method(ty, forward));
    if let Some(method) = method {
        return call_method_value(rt, method, a, &[b], Value::NONE);
    }
    if sequence_check(rt, a) && (op == BinOp::Mul || sequence_check(rt, b)) {
        let result = if stage == OperatorForm::InPlace {
            inplace_number(rt, op, a, b)?
        } else {
            binary_number(rt, op, a, b)?
        };
        if !result.is_not_implemented() {
            return Ok(result);
        }
    }
    let operation = if op == BinOp::Add {
        "concatenated"
    } else {
        "repeated"
    };
    Err(rt.raise(
        Exc::TypeError,
        format_args!("'{}' object can't be {operation}", rt.type_name(a)),
    ))
}

/// A C sequence slot [`CSequenceHook`] runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SequenceOp {
    /// `sq_concat(a, b)`.
    Concat,
    /// `sq_repeat(a, count)`.
    Repeat,
    /// `sq_inplace_concat(a, b)`.
    InPlaceConcat,
    /// `sq_inplace_repeat(a, count)`.
    InPlaceRepeat,
}

/// The C API's sequence slots of types with [`TypeFlags::C_SEQUENCE`].
///
/// Runs `op` on `a` with `b` (an exact `int` count for the repeats) through the slot of
/// `a`'s type (an in-place operation falls back to the plain slot when only that exists,
/// as `PySequence_InPlaceConcat` does), or returns `None` when the type has no such slot
/// and the generic protocol continues. Installed with [`Rt::set_c_sequence_hook`].
pub type CSequenceHook = fn(&mut Rt, SequenceOp, Value, Value) -> Option<PyResult<Value>>;

/// `PySequence_Concat`: concrete sequence concatenation first, then the checked numeric fallback.
pub fn sequence_concat(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    abstract_sequence(rt, BinOp::Add, a, b, OperatorForm::Binary)
}

/// `PySequence_InPlaceConcat`, preserving exceptions raised by user arithmetic methods.
pub fn sequence_inplace_concat(rt: &mut Rt, a: Value, b: Value) -> PyResult<Value> {
    abstract_sequence(rt, BinOp::Add, a, b, OperatorForm::InPlace)
}

/// `PySequence_Repeat` with a count already converted to a signed index-sized integer.
pub fn sequence_repeat(rt: &mut Rt, value: Value, count: isize) -> PyResult<Value> {
    let count = int::from_i64(rt, count as i64)?;
    abstract_sequence(rt, BinOp::Mul, value, count, OperatorForm::Binary)
}

/// `PySequence_InPlaceRepeat` with a count already converted to a signed index-sized integer.
pub fn sequence_inplace_repeat(rt: &mut Rt, value: Value, count: isize) -> PyResult<Value> {
    let count = int::from_i64(rt, count as i64)?;
    abstract_sequence(rt, BinOp::Mul, value, count, OperatorForm::InPlace)
}

/// The "unsupported operand type(s)" `TypeError`.
fn unsupported(rt: &mut Rt, symbol: &str, a: Value, b: Value) -> Raised {
    let names = (rt.type_name(a), rt.type_name(b));
    rt.raise(
        Exc::TypeError,
        format_args!(
            "unsupported operand type(s) for {symbol}: '{}' and '{}'",
            names.0, names.1
        ),
    )
}
