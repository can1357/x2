//! Rich comparison and equality.
//!
//! [`rich_compare`] is the `a op b` expression: its result may be any object.
//! [`compare_bool`] is what containers and branches need (CPython's
//! `PyObject_RichCompareBool`): for `==` / `!=` it first treats identical operands as equal,
//! which is how `x in [x]` holds even when `x == x` does not.
//!
//! **Fast dispatch:** int/int and float/float inline; other exact-number pairs through
//! `numeric::compare`; exact `str` pairs through `string::eq` / `string::compare`; exact
//! `list`, `tuple` pairs through their `compare`, and exact `dict` pairs (`==`, `!=`)
//! through `dict::eq`; `==` / `!=` that [`identity_equality`] settles (`x == None`,
//! instances without `__eq__`): every method the protocol would call is known to decline,
//! so the identity fallback answers without calling them.
//!
//! **Generic dispatch** (CPython's `do_richcompare`): if `type(b)` is a proper subclass of
//! `type(a)` and defines the reflected method, try it first; then `a.__op__(b)`; then the
//! reflected `b.__rop__(a)` (also for equal types); `NotImplemented` moves on. When all
//! decline, `==` / `!=` fall back to identity and orderings raise `TypeError`.
//!
//! **Depth.** Container comparisons recurse through this module; every recursive entry
//! checks the native stack (`RecursionError` "… in comparison").

use core::cmp::Ordering;

use abi::{CmpOp, Kind, Value};

use crate::bytes;
use crate::call::call_method_value;
use crate::dict::{self, Dict};
use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::list::{self, List};
use crate::mro;
use crate::names::Slot;
use crate::number::{OperandCall, OperandStage, is_exact_number, truthy};
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::{int, numeric};
use crate::string::{self, Str};
use crate::tuple::{self, Tuple};
use crate::typeobj::TypeFlags;

/// One of the six rich comparisons.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum RichOp {
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `==`
    Eq,
    /// `!=`
    Ne,
    /// `>`
    Gt,
    /// `>=`
    Ge,
}

impl RichOp {
    /// The comparison a reflected call performs: `a < b` is `b > a`.
    pub const fn swapped(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
        }
    }

    /// The special method.
    pub const fn slot(self) -> Slot {
        match self {
            Self::Lt => Slot::Lt,
            Self::Le => Slot::Le,
            Self::Eq => Slot::Eq,
            Self::Ne => Slot::Ne,
            Self::Gt => Slot::Gt,
            Self::Ge => Slot::Ge,
        }
    }

    /// The operator as written, for error messages.
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }

    /// The rich comparison of a `CMP_*` / `BR_CMP_*` id; `None` for `is`, `in` and their
    /// negations.
    pub const fn from_cmp(op: CmpOp) -> Option<Self> {
        match op {
            CmpOp::Eq => Some(Self::Eq),
            CmpOp::Ne => Some(Self::Ne),
            CmpOp::Lt => Some(Self::Lt),
            CmpOp::Le => Some(Self::Le),
            CmpOp::Gt => Some(Self::Gt),
            CmpOp::Ge => Some(Self::Ge),
            CmpOp::Is | CmpOp::IsNot | CmpOp::In | CmpOp::NotIn => None,
        }
    }

    /// Whether the comparison holds for operands ordered as `ordering`.
    pub const fn holds(self, ordering: Ordering) -> bool {
        match self {
            Self::Lt => ordering.is_lt(),
            Self::Le => ordering.is_le(),
            Self::Eq => ordering.is_eq(),
            Self::Ne => ordering.is_ne(),
            Self::Gt => ordering.is_gt(),
            Self::Ge => ordering.is_ge(),
        }
    }

    /// Whether the comparison holds for two floats (false for every ordering involving NaN,
    /// true for `!=`).
    pub fn holds_f64(self, a: f64, b: f64) -> bool {
        a.partial_cmp(&b)
            .map_or(self == Self::Ne, |ordering| self.holds(ordering))
    }
}

/// How the `__eq__` (and `__ne__`) of an operand's type answers an operand of another type,
/// for [`identity_equality`].
#[derive(Clone, Copy)]
enum Equality {
    /// `object`'s defaults (or `None` itself): `True` for the same object, else
    /// `NotImplemented`; `__ne__` inverts `type(self).__eq__`. Carries the type's flags, which
    /// tell whether the builtin method of the other operand accepts this one.
    Identity(TypeFlags),
    /// An exact `int`, `bool` or `float`: `NotImplemented` unless the other operand is an
    /// `int` or `float` (subclass instances included).
    Number,
    /// An exact `str`: `NotImplemented` unless the other operand is a `str`.
    Str,
}

/// [`Equality`] of `value` for `==` (`ne` false) or `!=`; `None` when its type may answer
/// otherwise (its own `__eq__` or `__ne__`, or a type this does not model).
#[inline(always)]
fn equality(rt: &Rt, value: Value, ne: bool) -> Option<Equality> {
    if value.is_none() || value.is_undefined() {
        // `NoneType.__eq__` / `__ne__` (and `UndefinedType`'s) answer the singleton itself and
        // decline anything else; the types are immutable.
        return Some(Equality::Identity(TypeFlags::NONE));
    }
    if value.is_int_or_bool() || value.is_float() || value.is_kind(Kind::BigInt) {
        return Some(Equality::Number);
    }
    if value.is_kind(Kind::Str) {
        return Some(Equality::Str);
    }
    let ty = rt.type_of(value);
    // SAFETY: a live receiver belongs to a bootstrapped runtime. Keep the VM probe a leaf.
    let object = unsafe { rt.ty_unchecked(BuiltinType::Object) };
    let defaults = ty.slot(Slot::Eq) == object.slot(Slot::Eq)
        && (!ne || ty.slot(Slot::Ne) == object.slot(Slot::Ne));
    defaults.then(|| Equality::Identity(ty.flags()))
}

/// `a == b` or `a != b` settled with no call, or `None` when a method may have to answer.
///
/// `Some` when every method the protocol would call is known to return `NotImplemented` (or
/// `True` for the same object), so the result is the identity fallback, `a is b`
/// (`a is not b`).
///
/// That holds when each operand's type keeps `object`'s `__eq__` (and, for `!=`, `__ne__`,
/// since inherited `object.__ne__` calls the receiver's `__eq__`) or is `None`, or is an
/// exact `int`, `float` or `str` whose method declines the other operand (CPython's
/// `long_richcompare`, `float_richcompare` and `PyUnicode_RichCompare` answer only their
/// own families; `class X(int): __eq__ = object.__eq__` still makes `5 == X(5)` true). The
/// methods have no side effects, so skipping them is invisible. `None` for other operators,
/// or when some method may answer.
#[inline(always)]
pub fn identity_equality(rt: &Rt, a: Value, b: Value, op: RichOp) -> Option<bool> {
    use Equality::{Identity, Number, Str};
    const NUMBERS: TypeFlags = TypeFlags::INT_SUBCLASS.union(TypeFlags::FLOAT_SUBCLASS);
    let ne = match op {
        RichOp::Eq => false,
        RichOp::Ne => true,
        _ => return None,
    };
    let declines = match (equality(rt, a, ne)?, equality(rt, b, ne)?) {
        (Identity(_), Identity(_)) | (Number, Str) | (Str, Number) => true,
        (Identity(flags), Number) | (Number, Identity(flags)) => !flags.intersects(NUMBERS),
        (Identity(flags), Str) | (Str, Identity(flags)) => {
            !flags.intersects(TypeFlags::STR_SUBCLASS)
        }
        (Number, Number) | (Str, Str) => false,
    };
    declines.then_some((a == b) != ne)
}

/// Numeric leaves usable by an expression, a branch or a container comparison. Dedicated
/// tags are sufficient: an int subclass with a Python comparison always has the Obj tag.
#[inline]
pub(crate) fn fast_numeric(a: Value, b: Value, op: RichOp) -> Option<bool> {
    if a.is_int_or_bool() && b.is_int_or_bool() {
        return Some(op.holds(a.int_cmp(b)));
    }
    if a.is_float() && b.is_float() {
        return Some(op.holds_f64(a.as_f64(), b.as_f64()));
    }
    if a.is_bigint() || b.is_bigint() {
        if matches!(op, RichOp::Eq | RichOp::Ne) && a.is_bigint() && b.is_bigint() {
            return Some(int::exact_bigint_eq(a, b) == (op == RichOp::Eq));
        }
        return int::exact_order(a, b).map(|order| op.holds(order));
    }
    None
}

/// `a op b`: the comparison's result object.
pub fn rich_compare(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<Value> {
    if let Some(holds) = fast_numeric(a, b, op) {
        return Ok(Value::from_bool(holds));
    }
    rich_compare_slow(rt, a, b, op)
}

fn rich_compare_slow(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<Value> {
    if let Some(result) = identity_equality(rt, a, b, op) {
        return Ok(Value::from_bool(result));
    }
    if is_exact_number(a) && is_exact_number(b) {
        return Ok(Value::from_bool(numeric::compare_slow(a, b, op)));
    }
    if let (Some(x), Some(y)) = (Gc::<Str>::exact(a), Gc::<Str>::exact(b)) {
        let holds = match op {
            RichOp::Eq => string::eq(x, y),
            RichOp::Ne => !string::eq(x, y),
            _ => op.holds(string::compare(x, y)),
        };
        return Ok(Value::from_bool(holds));
    }
    if let (Some(x), Some(y)) = (Gc::<List>::exact(a), Gc::<List>::exact(b)) {
        rt.check_native_stack(" in comparison")?;
        return list::compare(rt, x, y, op);
    }
    if let (Some(x), Some(y)) = (Gc::<Tuple>::exact(a), Gc::<Tuple>::exact(b)) {
        rt.check_native_stack(" in comparison")?;
        return tuple::compare(rt, x, y, op);
    }
    if let (Some(x), Some(y)) = (Gc::<Dict>::exact(a), Gc::<Dict>::exact(b))
        && matches!(op, RichOp::Eq | RichOp::Ne)
    {
        rt.check_native_stack(" in comparison")?;
        let equal = dict::eq(rt, x, y)?;
        return Ok(Value::from_bool(equal == (op == RichOp::Eq)));
    }
    if let Some(holds) = bytes::compare_exact(rt, a, b, op) {
        return Ok(Value::from_bool(holds));
    }
    generic_compare(rt, a, b, op)
}

/// `a op b` as a truth value, with the identity shortcut for `==` and `!=`.
///
/// Inlined so that immediate int and float pairs (`rich_compare`'s own first leaves) are
/// answered at the call site, without the out-of-line call and result boxing.
#[inline]
pub fn compare_bool(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<bool> {
    if a == b {
        match op {
            RichOp::Eq => return Ok(true),
            RichOp::Ne => return Ok(false),
            _ => {}
        }
    }
    if let Some(holds) = fast_numeric(a, b, op) {
        return Ok(holds);
    }
    let result = rich_compare_slow(rt, a, b, op)?;
    if result.is_bool() {
        return Ok(result.as_bool());
    }
    truthy(rt, result)
}

/// `a < b` as `list.sort` compares keys that all had one type at the pre-sort check
/// (CPython's `unsafe_object_compare`).
///
/// For a class, `type(a)`'s own `__lt__` runs first, with no reflected operand; if it returns
/// `NotImplemented`, the whole protocol runs (so that `__lt__` runs a second time, as in
/// CPython). Builtin types answer through [`compare_bool`], which they cannot tell apart.
pub(crate) fn own_type_less(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    let ty = rt.type_of(a);
    if !ty.has_flags(TypeFlags::HEAP_TYPE) {
        return compare_bool(rt, a, b, RichOp::Lt);
    }
    let Some(method) = ty.slot(RichOp::Lt.slot()) else {
        return compare_bool(rt, a, b, RichOp::Lt);
    };
    rt.check_native_stack(" in comparison")?;
    let result = call_method_value(rt, method, a, &[b], Value::NONE)?;
    if result.is_not_implemented() {
        return compare_bool(rt, a, b, RichOp::Lt);
    }
    if result.is_bool() {
        return Ok(result.as_bool());
    }
    truthy(rt, result)
}

/// `a == b` as containers and lookups use it: identity first, then `__eq__`.
#[inline]
pub fn eq(rt: &mut Rt, a: Value, b: Value) -> PyResult<bool> {
    compare_bool(rt, a, b, RichOp::Eq)
}

/// The special-method protocol of a comparison.
fn generic_compare(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<Value> {
    rt.check_native_stack(" in comparison")?;
    let result = run_compare(rt, a, b, op, None)?;
    if !result.is_not_implemented() {
        return Ok(result);
    }
    compare_fallback(rt, a, b, op)
}

/// The next special-method call of `a op b` after the step `after`.
///
/// The next special-method call of `a op b` (CPython's `do_richcompare`) after the step
/// `after` (`None`: from the start): the reflected method first when `type(b)` is a proper
/// subclass of `type(a)` that has one, the forward method, then the reflected method.
///
/// `None` when no candidate is left. Pure. The vm calls this only after its own fast paths,
/// which [`rich_compare`] also takes.
pub fn compare_call(
    rt: &Rt,
    a: Value,
    b: Value,
    op: RichOp,
    after: Option<OperandStage>,
) -> Option<OperandCall> {
    let (ta, tb) = (rt.type_of(a), rt.type_of(b));
    let reflected = |stage| {
        tb.slot(op.swapped().slot()).map(|method| OperandCall {
            method,
            receiver: b,
            other: a,
            stage,
        })
    };
    let forward = |stage| {
        ta.slot(op.slot()).map(|method| OperandCall {
            method,
            receiver: a,
            other: b,
            stage,
        })
    };
    match after {
        None | Some(OperandStage::InPlace) => {
            if ta != tb
                && mro::is_subtype(tb, ta)
                && let Some(call) = reflected(OperandStage::Priority)
            {
                return Some(call);
            }
            forward(OperandStage::Forward).or_else(|| reflected(OperandStage::Reflected))
        }
        Some(OperandStage::Priority) => forward(OperandStage::ForwardAfterPriority),
        Some(OperandStage::Forward) => reflected(OperandStage::Reflected),
        Some(OperandStage::ForwardAfterPriority | OperandStage::Reflected) => None,
    }
}

/// Continues the comparison protocol of `a op b` after a call returned `result`.
///
/// Continues `a op b` after the call of step `stage` returned `result`: the result itself
/// unless it is `NotImplemented`, else the remaining candidates (run natively), then the
/// identity fallback of `==`/`!=` or the "not supported between instances" `TypeError`.
pub fn compare_resume(
    rt: &mut Rt,
    a: Value,
    b: Value,
    op: RichOp,
    stage: OperandStage,
    result: Value,
) -> PyResult<Value> {
    if !result.is_not_implemented() {
        return Ok(result);
    }
    let result = run_compare(rt, a, b, op, Some(stage))?;
    if !result.is_not_implemented() {
        return Ok(result);
    }
    compare_fallback(rt, a, b, op)
}

/// [`compare_resume`] for a comparison that feeds a branch (`if a < b:`), as a truth value.
///
/// The comparison's result is converted as CPython's `COMPARE_OP` with the bool flag does
/// (`PyObject_IsTrue`, no identity shortcut); a `__bool__` of the result may run Python.
pub fn compare_resume_bool(
    rt: &mut Rt,
    a: Value,
    b: Value,
    op: RichOp,
    stage: OperandStage,
    result: Value,
) -> PyResult<bool> {
    let value = compare_resume(rt, a, b, op, stage, result)?;
    if value.is_bool() {
        return Ok(value.as_bool());
    }
    truthy(rt, value)
}

/// The post-step of `x in container` after a Python `__contains__` returned `result`.
///
/// The truth value of `result` (CPython's `slot_sq_contains` applies `PyObject_IsTrue`);
/// `not in` negates it. A `__bool__` of the result may run Python.
pub fn contains_result(rt: &mut Rt, result: Value) -> PyResult<bool> {
    if result.is_bool() {
        return Ok(result.as_bool());
    }
    truthy(rt, result)
}

/// Runs the comparison candidates natively after the step `after`: the first result that is
/// not `NotImplemented`, or `NotImplemented`.
fn run_compare(
    rt: &mut Rt,
    a: Value,
    b: Value,
    op: RichOp,
    mut after: Option<OperandStage>,
) -> PyResult<Value> {
    while let Some(call) = compare_call(rt, a, b, op, after) {
        let result = call_method_value(rt, call.method, call.receiver, &[call.other], Value::NONE)?;
        if !result.is_not_implemented() {
            return Ok(result);
        }
        after = Some(call.stage);
    }
    Ok(Value::NOT_IMPLEMENTED)
}

/// What a comparison every candidate declined yields: identity for `==` and `!=`, else the
/// "not supported between instances" `TypeError`.
fn compare_fallback(rt: &mut Rt, a: Value, b: Value, op: RichOp) -> PyResult<Value> {
    match op {
        RichOp::Eq => Ok(Value::from_bool(a == b)),
        RichOp::Ne => Ok(Value::from_bool(a != b)),
        _ => {
            let names = (rt.type_name(a), rt.type_name(b));
            Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "'{}' not supported between instances of '{}' and '{}'",
                    op.symbol(),
                    names.0,
                    names.1
                ),
            ))
        }
    }
}
