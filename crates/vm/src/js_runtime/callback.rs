//! The callbacks of the array builtins (`sort` and `toSorted` comparators, `reduce`, `map`,
//! `filter`, `forEach`, `find`, `some`, `every`, `flatMap`, typed-array `sort`), classified
//! once per builtin call instead of once per element.
//!
//! A complete function body `return x OP y` over its two parameters runs as the
//! interpreter's own non-allocating operation while that needs no user code (numbers, strict
//! equality); a comparator `a - b` or `b - a` over numbers sorts them natively, and `reduce`
//! folds an array without holes in one loop while the operation stays inline. A predicate
//! body `return x OP c` (or `x.name OP c`) of its first parameter and one captured variable,
//! `id => id === wanted`, runs the same way for every builtin calling it. A callback
//! goes through [`RepeatedJsCall`], which reuses a validated entry frame or falls back to
//! ordinary `call_this` dispatch for an exotic callable.

use core::cell::RefCell;
use core::ops::Range;

use abi::{Op, Value};
use compiler::CellSource;
use compiler::opflags::{JS_OP_ADD, JS_OP_SUB};
use objects::list::{self, List, SortLess};
use objects::tuple::{self, Tuple};
use objects::{Gc, PyResult, Rt};

use super::ops_helpers::number_of;
use super::{js_compare_lt, js_to_number, js_to_string, vm_of};
use crate::call::RepeatedJsCall;
use crate::cell::ClosureCell;
use crate::code::Code;
use crate::function::Function;

/// The code flags a callback body evaluated natively may carry: a synchronous,
/// non-generator JS function whose receiver the body never reads.
fn plain_body_flags(code: Gc<Code>) -> bool {
    use compiler::CodeFlags as F;
    let allowed = F::OPTIMIZED
        | F::NEWLOCALS
        | F::JS
        | F::NESTED
        | F::JS_FUNCTION_METADATA
        | F::JS_THIS
        | F::METHOD
        | F::JS_CONSTRUCTABLE
        // A GC-root claim about the frame, not about what the body computes.
        | F::JS_LIVE_LOCALS;
    code.has_flags(F::JS | F::OPTIMIZED) && code.flags() & !allowed.bits() == 0 && code.kwonly() == 0
}

/// The register of a callback's first explicit parameter (after a receiver slot).
fn first_param(code: Gc<Code>) -> usize {
    use compiler::CodeFlags as F;
    usize::from(code.has_flags(F::JS_THIS) || code.has_flags(F::METHOD))
}

/// A whole body `return x OP c` or `return c OP x`, where `x` is the first parameter or
/// one property `x.name` of it and `c` a variable captured from an enclosing scope:
/// `id => id === wanted`, `item => item.id !== wanted`.
#[derive(Clone, Copy)]
struct Captured {
    kind: u32,
    /// The enclosing scope's binding, rooted by the callback's closure tuple.
    cell: Gc<ClosureCell>,
    /// Whether the captured variable is the left operand.
    captured_left: bool,
    /// `x.name` reads own data properties only; every other read enters JS.
    field: Option<Value>,
}

impl Captured {
    fn of(callback: Value) -> Option<Self> {
        let function = Gc::<Function>::exact(callback)?;
        let code = function.code();
        let param = first_param(code);
        // Cell descriptors and property names need the prepared code; the first call
        // prepares it.
        if !plain_body_flags(code) || code.argcount() <= param || !code.is_prepared() {
            return None;
        }
        let (enter, load, operand, field, op, kind, ret) =
            if let Some([enter, load, op, kind, ret]) = code.short_body() {
                (enter, load, param, None, op, kind, ret)
            } else {
                let [enter, a, b, op, kind, ret] = code.short_body()?;
                let (load, read) = if a.op() == Some(Op::LOAD_CELL) { (a, b) } else { (b, a) };
                if read.op() != Some(Op::JS_GET_PROP) || read.b() != param || read.a() == param
                    || read.a() == load.a()
                {
                    return None;
                }
                (enter, load, read.a(), Some(code.attr_name(read.c())), op, kind, ret)
            };
        if enter.op() != Some(Op::ENTER)
            || load.op() != Some(Op::LOAD_CELL)
            || op.op() != Some(Op::JS_BINOP)
            || ret.op() != Some(Op::RETURN)
            || ret.a() != op.a()
            || load.a() == param
        {
            return None;
        }
        let captured_left = if (op.b(), op.c()) == (load.a(), operand) {
            true
        } else if (op.b(), op.c()) == (operand, load.a()) {
            false
        } else {
            return None;
        };
        let CellSource::Closure(index) = code.cells().get(load.d())?.source else { return None };
        let closure = Gc::<Tuple>::exact(function.closure())?;
        let cell = Gc::<ClosureCell>::downcast(tuple::item_at(closure, index as usize)?)?;
        Some(Self { kind: kind.bits(), cell, captured_left, field })
    }

    /// The body's result for the first argument `x`, or `None` when the read or the
    /// operation needs the interpreter (an accessor, an inherited or missing property, an
    /// unset binding, coercion).
    #[inline(always)]
    fn apply(self, rt: &Rt, x: Value) -> Option<Value> {
        let captured = self.cell.get();
        if captured.is_unbound() {
            return None;
        }
        let x = match self.field {
            None => x,
            Some(key) => super::lazy_globals::own_data(rt, x, key).filter(|value| !rt.is_lazy_import(*value))?,
        };
        let (left, right) = if self.captured_left { (captured, x) } else { (x, captured) };
        crate::ops::js::fast_binop(self.kind, left, right)
    }
}

/// A body `return x OP y`: the `JS_BINOP` kind and the parameter (0 or 1) of each operand.
#[derive(Clone, Copy)]
struct Binop {
    kind: u32,
    left: u8,
    right: u8,
    /// `a.field - b.field` compares own numeric data only; every other read enters JS.
    field: Option<Value>,
}

impl Binop {
    /// The operation of `callback`'s whole body, if it is one `JS_BINOP` of its two explicit
    /// parameters returned at once by a synchronous, non-generator JS function (a receiver,
    /// which such a body never reads, is allowed).
    fn of(callback: Value) -> Option<Self> {
        let function = Gc::<Function>::exact(callback)?;
        let code = function.code();
        let first = first_param(code);
        if !plain_body_flags(code) || code.argcount() != first + 2 {
            return None;
        }
        let (enter, op, kind, ret, left, right, field) = if let Some([enter, op, kind, ret]) = code.short_body() {
            (enter, op, kind, ret, op.b(), op.c(), None)
        } else {
            let [enter, x, y, op, kind, ret] = code.short_body()?;
            if !code.is_prepared() || kind.bits() != JS_OP_SUB
                || x.op() != Some(Op::JS_GET_PROP) || y.op() != Some(Op::JS_GET_PROP)
                || x.a() == y.b() || x.a() == y.a() || op.b() != x.a() || op.c() != y.a()
            {
                return None;
            }
            let field = code.attr_name(x.c());
            if field != code.attr_name(y.c()) { return None; }
            (enter, op, kind, ret, x.b(), y.b(), Some(field))
        };
        if enter.op() != Some(Op::ENTER)
            || op.op() != Some(Op::JS_BINOP)
            || ret.op() != Some(Op::RETURN)
            || ret.a() != op.a()
        {
            return None;
        }
        let (left, right) = (left.checked_sub(first)?, right.checked_sub(first)?);
        if left > 1 || right > 1 {
            return None;
        }
        Some(Self { kind: kind.bits(), left: left as u8, right: right as u8, field })
    }

    /// The operands for the parameters `(a, b)`.
    #[inline(always)]
    fn operands(self, a: Value, b: Value) -> (Value, Value) {
        let x = if self.left == 0 { a } else { b };
        let y = if self.right == 0 { a } else { b };
        (x, y)
    }

    /// The body's result for the parameters `(a, b)`, or `None` when the operation needs
    /// the interpreter (coercion, strings, BigInt).
    #[inline(always)]
    fn apply(self, a: Value, b: Value) -> Option<Value> {
        let (x, y) = self.operands(a, b);
        crate::ops::js::fast_binop(self.kind, x, y)
    }

    /// The body applied to an accumulator, from `acc`, and each of `items` in turn (from
    /// the last one for `REVERSE`) while [`Self::apply`] has a result: the last result and
    /// how many items it took.
    #[inline(always)]
    fn fold<const REVERSE: bool>(self, mut acc: Value, items: &[Value]) -> (Value, usize) {
        let at = |taken: usize| if REVERSE { items[items.len() - 1 - taken] } else { items[taken] };
        let mut taken = 0;
        if self.kind == JS_OP_ADD && self.left != self.right && acc.is_int() {
            // `+` of two immediate ints whose sum is one too, without boxing each sum.
            let mut total = acc.as_int();
            while taken < items.len() && at(taken).is_int() {
                // Two 47-bit operands cannot overflow an `i64`.
                let next = total + at(taken).as_int();
                if !(Value::INT_MIN..=Value::INT_MAX).contains(&next) {
                    break;
                }
                total = next;
                taken += 1;
            }
            acc = Value::int(total).expect("sum kept in the immediate range");
        }
        while taken < items.len() {
            let Some(next) = self.apply(acc, at(taken)) else { break };
            acc = next;
            taken += 1;
        }
        (acc, taken)
    }
}

/// A builtin's callback with its receiver (`thisArg`), classified once.
pub(super) struct Callback {
    binop: Option<Binop>,
    captured: Option<Captured>,
    /// Only this builtin call reaches the cache, and never from inside one of its own calls.
    repeated: RefCell<RepeatedJsCall>,
}

impl Callback {
    /// Classifies the callable `value`, called with receiver `this` the way a JS method
    /// call binds it. Both stay rooted by the builtin's arguments.
    pub(super) fn new(value: Value, this: Value) -> Self {
        Self {
            binop: None,
            captured: Captured::of(value),
            repeated: RefCell::new(RepeatedJsCall::new(value, this)),
        }
    }

    /// [`Self::new`] for a callback whose first two arguments are the operands of a
    /// `return x OP y` body worth running inline: a comparator, a `reduce` function.
    pub(super) fn binary(value: Value, this: Value) -> Self {
        Self { binop: Binop::of(value), ..Self::new(value, this) }
    }

    /// A native loop can evaluate this whole callback without entering a guest
    /// frame. Keep those loops on their native fast path.
    pub(super) const fn has_binary_fast_path(&self) -> bool {
        matches!(self.binop, Some(Binop { field: None, .. }))
    }

    /// `callback(...args)`.
    ///
    /// # Errors
    /// What the callback raises.
    #[inline]
    pub(super) fn call(&self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        if let Some(captured) = self.captured
            && !vm_of(rt).local.trace.active()
            && let Some(result) = captured.apply(rt, args.first().copied().unwrap_or(Value::UNDEFINED))
        {
            return Ok(result);
        }
        self.repeated.borrow_mut().call(rt, args)
    }

    /// The body's operation on `(a, b)` when it runs inline: never while a tracing function
    /// (`sys.settrace`) must see the callback's lines.
    #[inline(always)]
    fn binop(&self, rt: &mut Rt) -> Option<Binop> {
        self.binop.filter(|op| op.field.is_none() && !vm_of(rt).local.trace.active())
    }

    /// `callback(acc, value, index, array)` for `reduce`/`reduceRight`.
    ///
    /// # Errors
    /// What the callback raises.
    #[inline]
    pub(super) fn reduce(&self, rt: &mut Rt, acc: Value, value: Value, index: Value, array: Value) -> PyResult<Value> {
        if let Some(binop) = self.binop(rt)
            && let Some(result) = binop.apply(acc, value)
        {
            return Ok(result);
        }
        self.call(rt, &[acc, value, index, array])
    }

    /// `ToNumber(callback(x, y))`: a comparator's order.
    ///
    /// # Errors
    /// What the callback or the conversion of its result raises.
    #[inline]
    pub(super) fn compare(&self, rt: &mut Rt, x: Value, y: Value) -> PyResult<f64> {
        let result = match self.binop(rt).and_then(|binop| binop.apply(x, y)) {
            Some(result) => result,
            None => self.call(rt, &[x, y])?,
        };
        if let Some(n) = number_of(result) { Ok(n) } else { js_to_number(rt, result) }
    }

    /// `ToNumber(callback(x, y)) < 0`: `x` sorts before `y` (`NaN` is `+0`).
    ///
    /// # Errors
    /// What the callback or the conversion of its result raises.
    #[inline]
    fn negative(&self, rt: &mut Rt, x: Value, y: Value) -> PyResult<bool> {
        if let Some(binop @ Binop { field: Some(key), .. }) = self.binop
            && !vm_of(rt).local.trace.active()
        {
            let (a, b) = binop.operands(x, y);
            // Speculative reads have no effects. A getter, inherited field, proxy,
            // coercion or NaN repeats neither a visible Get nor a conversion.
            if let Some(a) = super::lazy_globals::own_data(rt, a, key).and_then(number_of)
                && let Some(b) = super::lazy_globals::own_data(rt, b, key).and_then(number_of)
                && let Some(order) = a.partial_cmp(&b)
            {
                return Ok(order.is_lt());
            }
        }
        if let Some(binop) = self.binop(rt)
            && binop.kind == JS_OP_SUB
        {
            // `a - b < 0` is `a < b` for any two numbers: a difference of distinct finite
            // doubles is never zero, an infinite one keeps its sign, and NaN is neither.
            let (a, b) = binop.operands(x, y);
            if a.is_int() && b.is_int() {
                return Ok(a.as_int() < b.as_int());
            }
            if let (Some(a), Some(b)) = (number_of(a), number_of(b)) {
                return Ok(a < b);
            }
        }
        Ok(self.compare(rt, x, y)? < 0.0)
    }

    /// Sorts `values` natively in place when the comparator is `a - b` or `b - a` and
    /// every value is a number other than NaN: that order is consistent and the body
    /// observes nothing, so a stable sort gives exactly the permutation (and no visible
    /// calls) of the general path. False, with `values` untouched, otherwise.
    pub(super) fn sort_numbers(&self, rt: &mut Rt, values: Gc<List>) -> bool {
        self.binop(rt)
            .filter(|binop| binop.kind == JS_OP_SUB && binop.left != binop.right)
            .is_some_and(|binop| list::sort_numbers(values, binop.left == 1))
    }

    /// `reduce`'s steps over `items[indices]` from its front (its back for `reverse`),
    /// for as long as the body's operation runs inline: returns the accumulator after them
    /// and leaves in `indices` the ones not visited, the first of which needs a call.
    /// Nothing runs or allocates meanwhile, so `items` cannot change under the loop; an
    /// array with holes, or shorter than `indices`, is left to the caller entirely.
    pub(super) fn fold(
        &self,
        rt: &mut Rt,
        items: Gc<List>,
        indices: &mut Range<usize>,
        reverse: bool,
        acc: Value,
    ) -> Value {
        let Some(binop) = self.binop(rt) else { return acc };
        if list::has_holes(items) || indices.end > list::len(items) {
            return acc;
        }
        // SAFETY: the fold only applies inline number and equality operations.
        let run = &unsafe { list::items_slice(&items) }[indices.clone()];
        let (acc, taken) = if reverse { binop.fold::<true>(acc, run) } else { binop.fold::<false>(acc, run) };
        if reverse {
            indices.end -= taken;
        } else {
            indices.start += taken;
        }
        acc
    }
}

/// `Array.prototype.sort`'s strict order of present, non-`undefined` elements, as
/// `objects::list::timsort_by` compares them, with V8's run and merge policy.
pub(super) enum JsOrder<'a> {
    /// No comparator: the string order of the keys, strings converted once before sorting
    /// and objects converted at each comparison (their `toString` is observable).
    Strings,
    /// A comparator: `x` before `y` when `comparator(x, y) < 0`.
    Compare(&'a Callback),
}

impl SortLess for JsOrder<'_> {
    /// V8's timsort: with `NaN` read as `+0` (`SortCompare`) every decision is `order < 0`,
    /// so an inconsistent comparator gives node's permutation too.
    const CLASSIC: bool = true;

    #[inline]
    fn less(&self, rt: &mut Rt, x: Value, y: Value) -> PyResult<bool> {
        match self {
            Self::Strings => {
                let x = if x.is_str() { x } else { js_to_string(rt, x)? };
                let y = if y.is_str() { y } else { js_to_string(rt, y)? };
                Ok(js_compare_lt(rt, x, y)? == Some(true))
            }
            Self::Compare(callback) => callback.negative(rt, x, y),
        }
    }
}
