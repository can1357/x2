//! Unary operators, rich comparisons and mask-based fused compare branches.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use abi::{CmpFlags, CmpOp, CmpOrdering, Ctl, St, Thread, Value};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Gc, PyResult, RichOp, Rt, UnaryOp, compare, container, int, number, set, to_abi};

use super::super::control::{quick_truth, truth};
use crate::dunder::{self, Operator, TruthUse, rich_op};
use crate::operand::Operands;
use crate::slow::{branch, generic, slow, truth_to_abi};

#[inline(always)]
fn immediate_unary(op: UnaryOp, value: Value) -> Option<Value> {
    if value.is_int_or_bool() {
        return match op {
            UnaryOp::Pos => Value::int(value.as_int()),
            UnaryOp::Neg => value.int_neg(),
            // `~bool` is deprecated: the slow path issues the warning.
            UnaryOp::Invert if value.is_bool() => None,
            UnaryOp::Invert => Value::int(!value.as_int()),
            UnaryOp::Abs => unreachable!("ABS is a builtin, not a unary opcode"),
        };
    }
    if value.is_float() {
        return match op {
            UnaryOp::Pos => Some(value),
            UnaryOp::Neg => Some(Value::from_f64(-value.as_f64())),
            _ => None,
        };
    }
    None
}

#[inline(always)]
unsafe fn unary(st: &mut St, o: impl Operands, op: UnaryOp) -> Ctl {
    // SAFETY: D is a verified register.
    let value = unsafe { st.r(o.d()) };
    let result = if let Some(result) = immediate_unary(op, value) {
        result
    } else {
        generic!(st, o);
        // A plain Python `__neg__`/`__pos__`/`__invert__` runs as a frame of this driver.
        // SAFETY: handler-body contract; the instruction has no X word.
        if let Some(ctl) = unsafe { dunder::start_unary(st, o, op, value, o.a()) } {
            return ctl;
        }
        slow!(st, o, unary_slow(st.th, value, op as u32))
    };
    // SAFETY: A is verified; the result is only written on success.
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

macro_rules! unary_handlers {
    ($(($name:ident, $op:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), " A, D`: applies the unary operator to R[D].")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: handler-body contract.
            unsafe { unary(st, o, UnaryOp::$op) }
        }
    )*};
}
unary_handlers! { (POS, Pos), (NEG, Neg), (INVERT, Invert) }

#[inline(always)]
unsafe fn boolean<const NEGATE: bool>(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D is a verified register.
    let value = unsafe { st.r(o.d()) };
    let result = if let Some(result) = quick_truth(value) {
        result
    } else {
        generic!(st, o);
        // A plain Python `__bool__`/`__len__` runs as a frame of this driver.
        let then = TruthUse::Write {
            dst: o.a(),
            negate: NEGATE,
        };
        // SAFETY: handler-body contract; the instruction has no X word.
        if let Some(ctl) = unsafe { dunder::start_truth(st, o, value, then) } {
            return ctl;
        }
        slow!(st, o, truth(st.th, value)) == Value::TRUE
    };
    // SAFETY: A is verified and truth testing succeeded.
    unsafe { st.w(o.a(), Value::from_bool(result ^ NEGATE)) };
    Ctl::Next
}

/// `BOOL A, D`: the exact bool representing R[D]'s truth.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BOOL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { boolean::<false>(st, o) }
}

/// `NOT A, D`: the negation of R[D]'s truth, as an exact bool.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn NOT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { boolean::<true>(st, o) }
}

/// An immediate comparison outcome; immediate integers convert exactly in mixed pairs.
#[inline(always)]
const fn ordering(x: Value, y: Value) -> Option<CmpOrdering> {
    if x.is_int_or_bool() && y.is_int_or_bool() {
        return Some(CmpOrdering::from_ordering(x.int_cmp(y)));
    }
    if (x.is_float() || x.is_int_or_bool()) && (y.is_float() || y.is_int_or_bool()) {
        let x = if x.is_float() {
            x.as_f64()
        } else {
            x.as_int() as f64
        };
        let y = if y.is_float() {
            y.as_f64()
        } else {
            y.as_int() as f64
        };
        return Some(CmpOrdering::of_f64(x, y));
    }
    None
}

#[inline(always)]
unsafe fn comparison(st: &mut St, o: impl Operands, op: CmpOp) -> Ctl {
    // SAFETY: both inputs are verified registers and read before the output (H1).
    let (x, y) = unsafe { (st.r(o.b()), st.r(o.c())) };
    // SAFETY: handler-body contract; this instruction has no X word.
    unsafe { compare_operands(st, o, op, x, y) }
}

/// `CMP_K A, B, C + X`: a Python comparison with one constant, in source order.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CMP_K(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verifier checked X, R[B] and K[C]; fetch X before a slow path
    // or continuation publishes the caller.
    unsafe {
        let flags = CmpFlags::from_u8(st.fetch().bits() as u8).unwrap_unchecked();
        let (x, y) = flags.operands(st.r(o.b()), st.k(o.c()));
        compare_operands(st, o, flags.op(), x, y)
    }
}

#[inline(always)]
unsafe fn compare_operands(st: &mut St, o: impl Operands, op: CmpOp, x: Value, y: Value) -> Ctl {
    let quick = if op == CmpOp::Is || op == CmpOp::IsNot {
        Some(Value::from_bool((x == y) ^ (op == CmpOp::IsNot)))
    } else if op.is_ordering() {
        // The numeric outcome first, in its own branch: merged with the equality probes into
        // one `Option<bool>` it costs every int comparison a join and a re-test.
        if let Some(outcome) = ordering(x, y) {
            Some(Value::from_bool(op.accepts(outcome)))
        } else {
            // SAFETY: the running thread owns the runtime for this leaf probe.
            unsafe { quick_equality(st, op, x, y) }.map(Value::from_bool)
        }
    } else {
        // SAFETY: handler-body contract.
        unsafe { quick_membership(st, x, y) }
            .map(|found| Value::from_bool(found ^ (op == CmpOp::NotIn)))
    };
    let result = if let Some(result) = quick {
        result
    } else {
        // The probes below call out (D8): the fast variant is the leaf above.
        generic!(st, o);
        let probed = if op == CmpOp::In || op == CmpOp::NotIn {
            // SAFETY: handler-body contract.
            unsafe { membership(st, x, y) }.map(|found| found ^ (op == CmpOp::NotIn))
        } else {
            string_equality(op, x, y).or_else(|| int_order(op, x, y))
        };
        if let Some(outcome) = probed {
            // SAFETY: A is verified.
            unsafe { st.w(o.a(), Value::from_bool(outcome)) };
            return Ctl::Next;
        }
        // A plain Python `__contains__` runs as a frame of this driver.
        if op == CmpOp::In || op == CmpOp::NotIn {
            let negate = op == CmpOp::NotIn;
            // SAFETY: both operands were read and any X word was fetched.
            if let Some(ctl) = unsafe { dunder::start_contains(st, o, x, y, negate, o.a()) } {
                return ctl;
            }
        }
        // A plain Python rich-comparison method runs as a frame of this driver.
        if let Some(rich) = rich_op(op) {
            // SAFETY: both operands were read and any X word was fetched.
            let pushed = unsafe { dunder::start(st, o, Operator::Compare(rich), x, y, o.a()) };
            if let Some(ctl) = pushed {
                return ctl;
            }
        }
        slow!(st, o, compare_value(st.th, x, y, op as u32))
    };
    // SAFETY: A is verified; a raising comparison never reaches this write (H2).
    unsafe { st.w(o.a(), result) };
    Ctl::Next
}

macro_rules! rich_handlers {
    ($(($name:ident, $id:ident, $slow:ident, $rich:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), " A, B, C`: keeps the rich-comparison result.")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: handler-body contract.
            unsafe { comparison(st, o, CmpOp::$id) }
        }

        fn $slow(rt: &mut Rt, x: Value, y: Value) -> PyResult<Value> {
            compare::rich_compare(rt, x, y, RichOp::$rich)
        }
    )*};
}
rich_handlers! {
    (CMP_EQ, Eq, equal, Eq), (CMP_NE, Ne, not_equal, Ne),
    (CMP_LT, Lt, less, Lt), (CMP_LE, Le, less_equal, Le),
    (CMP_GT, Gt, greater, Gt), (CMP_GE, Ge, greater_equal, Ge),
}

macro_rules! special_handlers {
    ($(($name:ident, $id:ident)),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), " A, B, C`: compares identity or membership.")]
        ///
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $name(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: handler-body contract.
            unsafe { comparison(st, o, CmpOp::$id) }
        }
    )*};
}
special_handlers! { (CMP_IS, Is), (CMP_IS_NOT, IsNot), (CMP_IN, In), (CMP_NOT_IN, NotIn) }

/// Leaf equality settled by identity, or equality of exact strings (after [`ordering`]
/// declined the pair).
///
/// # Safety
/// `st.th` is the running runtime.
#[inline(always)]
unsafe fn quick_equality(st: &St, op: CmpOp, x: Value, y: Value) -> Option<bool> {
    let op = match op {
        CmpOp::Eq => RichOp::Eq,
        CmpOp::Ne => RichOp::Ne,
        _ => return None,
    };
    // Two exact strings first (json's `char == '"'`): `identity_equality` declines that pair
    // anyway, after classifying both operands.
    if let (Some(left), Some(right)) = (Gc::<Str>::exact(x), Gc::<Str>::exact(y)) {
        let equal = if left == right {
            true
        } else if string::len(left) != string::len(right) {
            false
        } else {
            match (string::cached_hash(left), string::cached_hash(right)) {
                (Some(a), Some(b)) if a != b => false,
                // Short contents compare inline, without a call.
                _ => string::eq_short(left, right)?,
            }
        };
        return Some(equal ^ (op == RichOp::Ne));
    }
    // SAFETY: caller contract; the probe reads the effective slots without calling Python.
    compare::identity_equality(unsafe { Rt::from_thread_ref(st.th) }, x, y, op)
}

/// `x == y` / `x != y` on two exact strings, by content (`string::eq`); `None` for any other
/// comparison or operand types.
#[inline(always)]
fn string_equality(op: CmpOp, x: Value, y: Value) -> Option<bool> {
    if op != CmpOp::Eq && op != CmpOp::Ne {
        return None;
    }
    let equal = string::eq(Gc::<Str>::exact(x)?, Gc::<Str>::exact(y)?);
    Some(equal ^ (op == CmpOp::Ne))
}

/// `x op y` (an ordering `op`) on two exact ints that fit `i128` (`int::exact_order`), with
/// no allocation; `None` for anything else.
#[inline(always)]
fn int_order(op: CmpOp, x: Value, y: Value) -> Option<bool> {
    int::exact_order(x, y).map(|order| op.accepts(CmpOrdering::from_ordering(order)))
}

/// `item in container` settled by the leaf probes of an exact `set`, `frozenset` (first slot)
/// or `dict` (first few slots) with an immediate-int or cached-hash `str` key, with no call
/// (`set::probe_first`, `dict::probe_first`). `None`: a longer collision chain or another
/// operand kind; [`membership`] decides.
///
/// # Safety
/// `st.th` is the running runtime.
#[inline(always)]
unsafe fn quick_membership(st: &St, item: Value, container: Value) -> Option<bool> {
    // SAFETY: caller contract; the probes neither allocate nor run Python.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    if let Some(map) = Gc::<Dict>::exact(container) {
        return dict::probe_first(rt, map, item).map(|found| found.is_some());
    }
    set::probe_first(rt, container, item)
}

/// `item in container` without Python or allocation: an exact `set`, `frozenset` or `dict`
/// probed with an immediate number or exact `str` (`set::lookup_fast`, `dict::lookup_fast`),
/// or an exact `str` searched for an exact `str` (`string::contains_str`).
/// `None` is a guard miss: the generic protocol decides.
///
/// # Safety
/// `st.th` is the running runtime.
#[inline(always)]
unsafe fn membership(st: &St, item: Value, container: Value) -> Option<bool> {
    // SAFETY: caller contract; the probes neither allocate nor run Python.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    if let Some(map) = Gc::<Dict>::exact(container) {
        return dict::lookup_fast(rt, map, item).map(|found| found.is_some());
    }
    if let Some(text) = Gc::<Str>::exact(container) {
        return Gc::<Str>::exact(item).map(|needle| string::contains_str(text, needle));
    }
    set::lookup_fast(rt, container, item)
}

#[inline(always)]
unsafe fn branch_compare<const CONSTANT: bool>(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A and B are verified operands; the X word exists. It is stepped over here and
    // read only on the taken side, so the displacement is not live across the leaf probes
    // (a spill on the int path otherwise).
    let (x, y) = unsafe {
        let _ = st.fetch();
        (
            st.r(o.a()),
            if CONSTANT { st.k(o.b()) } else { st.r(o.b()) },
        )
    };
    // SAFETY: the verifier checked C is a comparison-flags byte.
    let flags = unsafe { CmpFlags::from_u8(o.c() as u8).unwrap_unchecked() };
    let (x, y) = if CONSTANT { flags.operands(x, y) } else { (x, y) };
    let op = flags.op();
    let taken = if op == CmpOp::Is || op == CmpOp::IsNot {
        flags.branches_on((x == y) ^ (op == CmpOp::IsNot))
    } else if op.is_ordering()
        && let Some(outcome) = ordering(x, y)
    {
        flags.taken(outcome)
    } else {
        // Off the identity and immediate-number paths: cold, so that the leaf probes' register
        // pressure spills here rather than on a loop condition's int compare (count_loop).
        core::hint::cold_path();
        let quick = if op.is_ordering() {
            // SAFETY: handler-body contract.
            unsafe { quick_equality(st, op, x, y) }
        } else {
            // SAFETY: handler-body contract.
            unsafe { quick_membership(st, x, y) }.map(|found| found ^ (op == CmpOp::NotIn))
        };
        let probed = if quick.is_some() {
            quick
        } else {
            // Everything below calls out (D8): the fast variant is the leaf above, so a loop
            // condition costs no stack frame.
            generic!(st, o);
            if op == CmpOp::In || op == CmpOp::NotIn {
                // SAFETY: handler-body contract.
                unsafe { membership(st, x, y) }.map(|found| found ^ (op == CmpOp::NotIn))
            } else if op.is_ordering() {
                string_equality(op, x, y).or_else(|| int_order(op, x, y))
            } else {
                None
            }
        };
        if let Some(outcome) = probed {
            flags.branches_on(outcome)
        } else {
            // A plain Python comparison method or `__contains__` runs as a frame of this
            // driver.
            // SAFETY: handler-body contract; the X word is fetched.
            if let Some(ctl) = unsafe { dunder::start_compare_branch(st, o, x, y, flags) } {
                return ctl;
            }
            flags.branches_on(slow!(st, o, compare_truth(st.th, x, y, op as u32)) == Value::TRUE)
        }
    };
    if taken {
        // SAFETY: `pc` is one word past the X word stepped over above; no path moves it.
        let jump = unsafe { (*st.pc.sub(1)).x_displacement() };
        branch!(st, o, jump);
    }
    Ctl::Next
}

/// `BR_CMP_VV A, B, C + X`: mask-test the comparison of R[A] and R[B], then branch.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BR_CMP_VV(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { branch_compare::<false>(st, o) }
}

/// `BR_CMP_VK A, B, C + X`: mask-test the comparison of R[A] and K[B], then branch.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn BR_CMP_VK(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { branch_compare::<true>(st, o) }
}

fn identity(_rt: &mut Rt, x: Value, y: Value) -> PyResult<Value> {
    Ok(Value::from_bool(x == y))
}
fn different_identity(_rt: &mut Rt, x: Value, y: Value) -> PyResult<Value> {
    Ok(Value::from_bool(x != y))
}
fn contains(rt: &mut Rt, x: Value, y: Value) -> PyResult<Value> {
    container::contains(rt, y, x).map(Value::from_bool)
}
fn not_contains(rt: &mut Rt, x: Value, y: Value) -> PyResult<Value> {
    container::contains(rt, y, x).map(|found| Value::from_bool(!found))
}

/// Slow comparison dispatch in ABI id order, without a switch on the comparison id.
type Comparison = fn(&mut Rt, Value, Value) -> PyResult<Value>;

const COMPARISONS: [Comparison; 10] = [
    equal,
    not_equal,
    less,
    less_equal,
    greater,
    greater_equal,
    identity,
    different_identity,
    contains,
    not_contains,
];

/// Runs the number protocol for a unary operator that failed its immediate fast path.
///
/// # Safety
/// The running frame is published and `op` is a `UnaryOp` discriminant.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn unary_slow(th: *mut Thread, value: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let op = [UnaryOp::Neg, UnaryOp::Pos, UnaryOp::Invert, UnaryOp::Abs][op as usize];
    to_abi(number::unary_op(rt, op, value))
}

/// Runs one rich, identity or membership comparison without coercing a rich result.
///
/// # Safety
/// The running frame is published and `op` is a `CmpOp` discriminant.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn compare_value(th: *mut Thread, x: Value, y: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    to_abi(COMPARISONS[op as usize](rt, x, y))
}

/// Truth-tests a rich result; unlike container equality, expressions have no identity shortcut.
///
/// # Safety
/// As `compare_value`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn compare_truth(th: *mut Thread, x: Value, y: Value, op: u32) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let result = COMPARISONS[op as usize](rt, x, y).and_then(|value| number::truthy(rt, value));
    truth_to_abi(result)
}
