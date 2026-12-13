//! The callbacks of the array builtins (`sort` and `toSorted` comparators, `reduce`, `map`,
//! `filter`, `forEach`, `find`, `some`, `every`, `flatMap`, typed-array `sort`), classified
//! once per builtin call instead of once per element.
//!
//! A complete function body `return x OP y` over its two parameters runs as the
//! interpreter's own non-allocating operation while that needs no user code (numbers, strict
//! equality); a comparator `a - b` or `b - a` over numbers sorts them natively, and `reduce`
//! folds an array without holes in one loop while the operation stays inline. A predicate
//! body `return x OP c` (or `x.name OP c`) of its first parameter and one captured variable
//! or constant, `id => id === wanted` or `entry => entry.weight * 2`, and a projection
//! `return x.name`, `entry => entry.enabled`, run the same way for every builtin calling it,
//! without a frame. A body that returns a literal (`() => 4`) or one of its arguments
//! unchanged (`(_, i) => i`) has no effects at all ([`Pure`]): it is never called, and
//! `Array.from` and the array iteration methods decide their results for it in bulk. Any
//! other callback goes through [`RepeatedJsCall`], which reuses a validated entry frame or
//! falls back to ordinary `call_this` dispatch for an exotic callable.

use core::cell::{Cell, UnsafeCell};
use core::ops::Range;

use abi::{Ins, Op, Value};
use compiler::CellSource;
use compiler::opflags::{JS_BINOP_K_LEFT, JS_OP_ADD, JS_OP_SUB};
use objects::dict::{self, Dict};
use objects::list::{self, List, SortLess};
use objects::tuple::{self, Tuple};
use objects::{Gc, PyResult, Rt};

use super::ops_helpers::number_of;
use super::{js_compare_lt, js_to_number, js_to_string, js_truthy, vm_of};
use crate::call::RepeatedJsCall;
use crate::cell::ClosureCell;
use crate::code::Code;
use crate::function::Function;
use crate::state::VmThread;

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

/// A whole body of the first parameter `x` short enough to evaluate without a frame:
/// `return x.name` (`entry => entry.enabled`), or `return x OP y` (either order) where `x` is
/// the parameter or one property `x.name` of it and `y` a variable captured from an
/// enclosing scope or a constant: `id => id === wanted`, `item => item.id !== wanted`,
/// `entry => entry.weight * 2`.
struct Inline {
    /// `x.name` reads own data properties only; every other read enters JS.
    field: Option<Value>,
    /// The operation and its other operand, with whether that operand is on the left.
    op: Option<(u32, Other, bool)>,
    /// The last compact string shape `x` had and the inline slot of `name` in it: the items
    /// of one array are usually literals of one shape.
    slot: Cell<(u16, u32)>,
}

/// The second operand of an [`Inline`] body.
#[derive(Clone, Copy)]
enum Other {
    /// The enclosing scope's binding, rooted by the callback's closure tuple.
    Cell(Gc<ClosureCell>),
    /// A constant of the callback's code or a value it captured, which the code or the
    /// callback's closure tuple keeps alive.
    Constant(Value),
}

impl Inline {
    fn of(callback: Value) -> Option<Self> {
        let function = Gc::<Function>::exact(callback)?;
        let code = function.code();
        let param = first_param(code);
        // Cell descriptors, constants and property names need the prepared code, which
        // `Pure::of` prepares.
        if !plain_body_flags(code) || code.argcount() <= param || !code.is_prepared() {
            return None;
        }
        // `x.name` into a register other than the parameter's: the read's register and name.
        let read = |ins: Ins| {
            (ins.op() == Some(Op::JS_GET_PROP) && ins.b() == param && ins.a() != param)
                .then(|| (ins.a(), code.attr_name(ins.c())))
        };
        // `JS_BINOP_K` of `operand` (its X word `kind`): the operation and its constant.
        let constant = |op: Ins, kind: Ins, operand: usize| {
            if op.op() != Some(Op::JS_BINOP_K) || op.b() != operand {
                return None;
            }
            let flags = kind.bits();
            let k = *code.consts().get(op.c())?;
            Some((flags & !JS_BINOP_K_LEFT, Other::Constant(k), flags & JS_BINOP_K_LEFT != 0))
        };
        if let Some([enter, get, ret]) = code.short_body() {
            // `x.name`.
            let (register, name) = read(get)?;
            return (enter.op() == Some(Op::ENTER) && ret.op() == Some(Op::RETURN) && ret.a() == register)
                .then(|| Self { field: Some(name), op: None, slot: Cell::new((0, 0)) });
        }
        let (enter, field, op, other, ret) = if let Some([enter, op, kind, ret]) = code.short_body() {
            // `x OP k`.
            (enter, None, op, constant(op, kind, param)?, ret)
        } else if let Some([enter, a, b, kind, ret]) = code.short_body() {
            if let Some((register, name)) = read(a) {
                // `x.name OP k`.
                (enter, Some(name), b, constant(b, kind, register)?, ret)
            } else {
                // `x OP c` of a captured `c`.
                let (load, op) = (a, b);
                if load.op() != Some(Op::LOAD_CELL) || load.a() == param {
                    return None;
                }
                let left = Self::captured_left(op, load.a(), param)?;
                (enter, None, op, (kind.bits(), Self::cell(function, code, load)?, left), ret)
            }
        } else {
            // `x.name OP c` of a captured `c`.
            let [enter, a, b, op, kind, ret] = code.short_body()?;
            let (load, get) = if a.op() == Some(Op::LOAD_CELL) { (a, b) } else { (b, a) };
            let (register, name) = read(get)?;
            if load.op() != Some(Op::LOAD_CELL) || load.a() == param || register == load.a() {
                return None;
            }
            let left = Self::captured_left(op, load.a(), register)?;
            (enter, Some(name), op, (kind.bits(), Self::cell(function, code, load)?, left), ret)
        };
        (enter.op() == Some(Op::ENTER) && ret.op() == Some(Op::RETURN) && ret.a() == op.a())
            .then(|| Self { field, op: Some(other), slot: Cell::new((0, 0)) })
    }

    /// The own data property `key` of `x`, or `None` when it needs the interpreter (an
    /// accessor, an inherited or missing property, a lazy import, a non-dict). A compact
    /// string shape (which no descriptor or lazy import has) is read at the slot remembered
    /// for it.
    #[inline(always)]
    fn field(&self, rt: &Rt, x: Value, key: Value) -> Option<Value> {
        let map = Gc::<Dict>::exact(x)?;
        let shape = map.shape.strings();
        let (seen, index) = self.slot.get();
        if shape != 0 && shape == seen {
            // SAFETY: this shape fixes the ordinal of the live own string slot of `key`.
            return Some(unsafe { dict::inline_value_at(map, index) });
        }
        let value = super::lazy_globals::own_data(rt, x, key).filter(|value| !rt.is_lazy_import(*value))?;
        if shape != 0
            && let Some(Some(index)) = Gc::<objects::string::Str>::exact(key).and_then(|key| dict::shared_string_index(rt, map, key))
            && let Ok(index) = u32::try_from(index)
        {
            self.slot.set((shape, index));
        }
        Some(value)
    }

    /// Whether the captured register `load` is the left operand of the `JS_BINOP` `op` over it
    /// and `operand`; `None` when `op` is not that.
    fn captured_left(op: Ins, load: usize, operand: usize) -> Option<bool> {
        if op.op() != Some(Op::JS_BINOP) {
            return None;
        }
        match (op.b(), op.c()) {
            pair if pair == (load, operand) => Some(true),
            pair if pair == (operand, load) => Some(false),
            _ => None,
        }
    }

    /// What the `LOAD_CELL` `load` of `function` reads: a closure cell, or a captured value
    /// (never changing, so a constant).
    fn cell(function: Gc<Function>, code: Gc<Code>, load: Ins) -> Option<Other> {
        let closure = Gc::<Tuple>::exact(function.closure())?;
        match code.cells().get(load.d())?.source {
            CellSource::Closure(index) => {
                Some(Other::Cell(Gc::<ClosureCell>::downcast(tuple::item_at(closure, index as usize)?)?))
            }
            CellSource::Value(index) => Some(Other::Constant(tuple::item_at(closure, index as usize)?)),
            CellSource::Slot(_) | CellSource::LazySlot(_) => None,
        }
    }

    /// The body's result for the first argument `x`, or `None` when the read or the
    /// operation needs the interpreter (an accessor, an inherited or missing property, an
    /// unset binding, coercion).
    #[inline(always)]
    fn apply(&self, rt: &Rt, x: Value) -> Option<Value> {
        let x = match self.field {
            None => x,
            Some(key) => self.field(rt, x, key)?,
        };
        let Some((kind, other, other_left)) = self.op else { return Some(x) };
        let other = match other {
            Other::Cell(cell) => cell.get(),
            Other::Constant(k) => k,
        };
        if other.is_unbound() {
            return None;
        }
        let (left, right) = if other_left { (other, x) } else { (x, other) };
        crate::ops::js::fast_binop(kind, left, right)
    }
}

/// A whole body without effects, whose results need no call to know: [`Callback::call`]
/// answers it from the arguments, and a builtin calling it for every element may fill in or
/// decide its result in bulk instead.
#[derive(Clone, Copy)]
pub(super) enum Pure {
    /// `return k` of a literal (`() => 4`, `() => "x"`, `function () { return null; }`): `k`,
    /// the result of every call.
    Constant(Value),
    /// `return a` of the explicit parameter at this position (`x => x`, `(_, i) => i`).
    Argument(usize),
}

impl Pure {
    /// The class of `callback`'s body, if it is pure and no tracing function must see its
    /// calls now. The code of a JS function is prepared first, rather than at a call that may
    /// never come (a pure or inline body is never called): that makes its constants readable
    /// and every classification read its words cheaply ([`Code::short_body`]).
    ///
    /// # Errors
    /// `MemoryError` while preparing the code.
    pub(super) fn of(rt: &mut Rt, callback: Value) -> PyResult<Option<Self>> {
        if let Some(function) = Gc::<Function>::exact(callback) {
            crate::code::prepare_rt(rt, function.code())?;
        }
        Ok(Self::classify(rt, callback))
    }

    /// [`Self::of`] without preparing: `None` for code not prepared yet. A trace recorder
    /// classifies this way the callback the interpreter already classified.
    pub(super) fn classify(rt: &Rt, callback: Value) -> Option<Self> {
        let function = Gc::<Function>::exact(callback)?;
        let code = function.code();
        // The length first: most callbacks are longer.
        let (enter, ret, load) = if let Some([enter, ret]) = code.short_body() {
            (enter, ret, None)
        } else if let Some([enter, load, ret]) = code.short_body() {
            (enter, ret, Some(load))
        } else {
            return None;
        };
        // SAFETY: builtins and the recorder run on this VM thread; this read cannot re-enter it.
        if !plain_body_flags(code) || unsafe { VmThread::from_rt_ref(rt) }.local.trace.active() {
            return None;
        }
        let param = first_param(code);
        let returned = match load {
            None => (param..code.argcount()).contains(&ret.a()),
            Some(load) => {
                ret.a() == load.a()
                    && matches!(load.op(), Some(Op::LOAD_SMALLINT | Op::LOAD_NONE | Op::LOAD_BOOL | Op::LOAD_CONST))
            }
        };
        if enter.op() != Some(Op::ENTER) || ret.op() != Some(Op::RETURN) || !returned {
            return None;
        }
        let Some(load) = load else { return Some(Self::Argument(ret.a() - param)) };
        // What the `ops::moves` handlers load.
        let value = match load.op() {
            Some(Op::LOAD_SMALLINT) => Value::int(load.sd() as i64),
            Some(Op::LOAD_NONE) => Some(Value::NONE),
            Some(Op::LOAD_BOOL) => Some(Value::from_bool(load.d() != 0)),
            _ => code.consts().get(load.d()).copied(),
        };
        value.map(Self::Constant)
    }

    /// The body's result for the arguments `args`: `undefined` for a parameter not passed.
    #[inline(always)]
    pub(super) fn result(self, args: &[Value]) -> Value {
        match self {
            Self::Constant(value) => value,
            Self::Argument(index) => args.get(index).copied().unwrap_or(Value::UNDEFINED),
        }
    }
}

/// Which elements a [`Pure`] callback answers truthy for when an iteration method calls it
/// with `(value, index, object)`, the object being its receiver.
#[derive(Clone, Copy)]
pub(super) enum Truthy {
    /// All of them, or none: a literal, the receiver, or an argument not passed.
    Every(bool),
    /// All but the first: `(_, i) => i`.
    AfterFirst,
    /// Those whose value is truthy: `x => x`.
    Value,
}

impl Truthy {
    pub(super) fn of(pure: Pure) -> Self {
        match pure {
            Pure::Constant(value) => Self::Every(js_truthy(value)),
            Pure::Argument(0) => Self::Value,
            Pure::Argument(1) => Self::AfterFirst,
            // The receiver is an object.
            Pure::Argument(2) => Self::Every(true),
            Pure::Argument(_) => Self::Every(false),
        }
    }

    /// The first of the indices `0..len` in visiting order (from the back for `backwards`)
    /// whose answer is `want`. Only [`Self::Value`] reads elements, with `value`.
    ///
    /// # Errors
    /// What `value` raises.
    pub(super) fn first(
        self,
        want: bool,
        len: usize,
        backwards: bool,
        mut value: impl FnMut(usize) -> PyResult<Value>,
    ) -> PyResult<Option<usize>> {
        let at = |step: usize| if backwards { len - 1 - step } else { step };
        Ok(match self {
            Self::Every(truth) => (truth == want && len > 0).then(|| at(0)),
            // Index 0 is the only falsy one.
            Self::AfterFirst if want => (len > 1).then(|| if backwards { len - 1 } else { 1 }),
            Self::AfterFirst => (len > 0).then_some(0),
            Self::Value => {
                for step in 0..len {
                    if js_truthy(value(at(step))?) == want {
                        return Ok(Some(at(step)));
                    }
                }
                None
            }
        })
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
    inline: Option<Inline>,
    pure: Option<Pure>,
    /// Only this builtin call reaches the cache, and never from inside one of its own calls.
    repeated: UnsafeCell<RepeatedJsCall>,
}

impl Callback {
    /// Classifies the callable `value`, called with receiver `this` the way a JS method
    /// call binds it. Both stay rooted by the builtin's arguments.
    ///
    /// # Errors
    /// `MemoryError` while preparing a [`Pure`] body's code.
    pub(super) fn new(rt: &mut Rt, value: Value, this: Value) -> PyResult<Self> {
        let pure = Pure::of(rt, value)?;
        Ok(Self {
            binop: None,
            // A pure body has no operation to run inline.
            inline: if pure.is_some() { None } else { Inline::of(value) },
            pure,
            repeated: UnsafeCell::new(RepeatedJsCall::new(value, this)),
        })
    }

    /// [`Self::new`] for a callback whose first two arguments are the operands of a
    /// `return x OP y` body worth running inline: a comparator, a `reduce` function.
    ///
    /// # Errors
    /// `MemoryError` while preparing a [`Pure`] body's code.
    pub(super) fn binary(rt: &mut Rt, value: Value, this: Value) -> PyResult<Self> {
        // After `new`, which prepares the code `Binop::of` reads.
        let callback = Self::new(rt, value, this)?;
        Ok(Self { binop: Binop::of(value), ..callback })
    }

    /// A native loop can evaluate this whole callback without entering a guest
    /// frame. Keep those loops on their native fast path.
    pub(super) const fn has_binary_fast_path(&self) -> bool {
        matches!(self.binop, Some(Binop { field: None, .. }))
    }

    /// `callback(...args)`: without a call for a [`Pure`] body.
    ///
    /// # Errors
    /// What the callback raises.
    #[inline(always)]
    pub(super) fn call(&self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        if let Some(inline) = &self.inline
            && !vm_of(rt).local.trace.active()
            && let Some(result) = inline.apply(rt, args.first().copied().unwrap_or(Value::UNDEFINED))
        {
            return Ok(result);
        }
        if self.pure.is_some() {
            return self.call_pure(rt, args);
        }
        // SAFETY: only this builtin call reaches the cache, never from inside one of its own
        // calls: no other reference to it is live.
        unsafe { &mut *self.repeated.get() }.call(rt, args)
    }

    /// [`Self::call`] of a [`Pure`] body: its result, or the call a tracing function sees.
    #[inline(never)]
    fn call_pure(&self, rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
        match self.pure(rt) {
            Some(pure) => Ok(pure.result(args)),
            // SAFETY: as in `call`.
            None => unsafe { &mut *self.repeated.get() }.call(rt, args),
        }
    }

    /// The body's [`Pure`] class, unless a tracing function must see its calls (one may
    /// have started since [`Self::new`]).
    #[inline]
    pub(super) fn pure(&self, rt: &mut Rt) -> Option<Pure> {
        self.pure.filter(|_| !vm_of(rt).local.trace.active())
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

    /// Sorts `values` natively in place when the comparator is `a - b` or `b - a` over
    /// non-NaN numbers, or `a.field - b.field` / `b.field - a.field` over plain objects
    /// whose own data property `field` is a non-NaN number: that order is consistent and
    /// the body observes nothing, so a stable sort gives exactly the permutation (and no
    /// visible calls) of the general path. False, with `values` untouched, otherwise.
    pub(super) fn sort_numbers(&self, rt: &mut Rt, values: Gc<List>) -> bool {
        let Some(binop) = self.binop else {
            return false;
        };
        if binop.kind != JS_OP_SUB || binop.left == binop.right || vm_of(rt).local.trace.active() {
            return false;
        }
        let reverse = binop.left == 1;
        match binop.field {
            None => list::sort_numbers(values, reverse),
            Some(key) => Self::sort_by_numeric_field(rt, values, key, reverse),
        }
    }

    /// Extracts each element's own numeric data property `key` once using a 1-entry
    /// compact-shape slot cache, stably sorts by that key in Rust, and writes the
    /// permuted references back into `values`. Returns false without mutating `values`
    /// if any element is not a plain dict with a non-NaN numeric own property `key`.
    fn sort_by_numeric_field(rt: &Rt, values: Gc<List>, key: Value, reverse: bool) -> bool {
        if list::has_holes(values) {
            return false;
        }
        let count = list::len(values);
        if count <= 1 {
            return true;
        }
        let mut keyed: Vec<(f64, Value)> = Vec::new();
        if keyed.try_reserve_exact(count).is_err() {
            return false;
        }
        let key_str = Gc::<objects::string::Str>::exact(key);
        let mut cached_shape: u16 = 0;
        let mut cached_slot: u32 = 0;
        {
            // SAFETY: no managed allocation or user code runs during this scan.
            let slice = unsafe { list::items_slice(&values) };
            for &item in slice {
                let Some(map) = Gc::<Dict>::exact(item) else {
                    return false;
                };
                let shape = map.shape.strings();
                let raw = if shape != 0 && shape == cached_shape {
                    // SAFETY: `cached_shape` fixes the ordinal of the live own string slot of `key`.
                    unsafe { dict::inline_value_at(map, cached_slot) }
                } else {
                    let Some(val) = super::lazy_globals::own_data(rt, item, key)
                        .filter(|v| !rt.is_lazy_import(*v))
                    else {
                        return false;
                    };
                    if shape != 0
                        && let Some(Some(idx)) = key_str.and_then(|s| dict::shared_string_index(rt, map, s))
                        && let Ok(idx) = u32::try_from(idx)
                    {
                        cached_shape = shape;
                        cached_slot = idx;
                    }
                    val
                };
                let Some(num) = number_of(raw) else {
                    return false;
                };
                if num.is_nan() {
                    return false;
                }
                keyed.push((num, item));
            }
        }
        if reverse {
            keyed.sort_by(|a, b| b.0.partial_cmp(&a.0).expect("NaN excluded"));
        } else {
            keyed.sort_by(|a, b| a.0.partial_cmp(&b.0).expect("NaN excluded"));
        }
        for (i, (_, item)) in keyed.into_iter().enumerate() {
            // SAFETY: `i < count == len(values)` and no code ran to resize `values`.
            unsafe { list::set_item_unchecked(rt, values, i, item) };
        }
        true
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
