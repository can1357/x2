//! Builtins that answer a callback whose body is [`Pure`] without calling it, in the
//! interpreter and in traces: the iteration methods of arrays and typed arrays, `reduce`,
//! `flatMap` and `Array.from`.
//!
//! A trace recording such a call asks [`pure_call`] for a plan, guards what the plan
//! assumes, and calls [`run_pure_call`] (no call at all for an array's `forEach`). The plan
//! fixes the callback's class by its code, which the trace guards; the helper declines with
//! `UNBOUND`, before any effect, where the trace leaves a condition to it.

use abi::Value;
use objects::list::List;
use objects::{Gc, MethodDef, PyResult, Rt};

use super::buffers;
use super::callback::Pure;
use super::selfhosted::arrays::Window;
use super::{globals, int_value, protos, type_error};

/// The operation of a builtin answering a pure callback.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
#[expect(missing_docs, reason = "each variant is the method it names")]
pub enum PureOp { Find, FindIndex, FindLast, FindLastIndex, Some, Every, ForEach, Map, Filter, Reduce, ReduceRight, FlatMap }

impl PureOp {
    const ALL: [Self; 12] = [
        Self::Find, Self::FindIndex, Self::FindLast, Self::FindLastIndex, Self::Some, Self::Every, Self::ForEach,
        Self::Map, Self::Filter, Self::Reduce, Self::ReduceRight, Self::FlatMap,
    ];

    /// The operation of the method named `name`.
    pub(super) fn of(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|op| op.name() == name)
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Find => "find",
            Self::FindIndex => "findIndex",
            Self::FindLast => "findLast",
            Self::FindLastIndex => "findLastIndex",
            Self::Some => "some",
            Self::Every => "every",
            Self::ForEach => "forEach",
            Self::Map => "map",
            Self::Filter => "filter",
            Self::Reduce => "reduce",
            Self::ReduceRight => "reduceRight",
            Self::FlatMap => "flatMap",
        }
    }
}

impl From<Window> for PureOp {
    fn from(window: Window) -> Self {
        match window {
            Window::Find => Self::Find,
            Window::FindIndex => Self::FindIndex,
            Window::FindLast => Self::FindLast,
            Window::FindLastIndex => Self::FindLastIndex,
            Window::Some => Self::Some,
            Window::Every => Self::Every,
            Window::ForEach => Self::ForEach,
            Window::Map => Self::Map,
            Window::Filter => Self::Filter,
        }
    }
}

/// What a [`PureOp`] runs on, and which of its conditions a trace guards.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum PureOn {
    /// An `Array.prototype` method on an exact list without holes or own properties (and
    /// with the default species for `map`, `filter` and `flatMap`): the trace guards these.
    Array,
    /// A `%TypedArray%.prototype` method: the helper checks the receiver and its species.
    Typed,
    /// `Array.from(source, callback)` on `Array` (a [`PureOp::Map`] of the source): the trace
    /// guards the receiver, the helper checks the source.
    From,
}

/// A trace's plan for a call that answers a callback with a [`Pure`] body ([`pure_call`]).
#[derive(Clone, Copy, Debug)]
pub struct PureCall {
    /// The operation.
    pub op: PureOp,
    /// What it runs on.
    pub on: PureOn,
    /// The parameter the body returns, or -1 for [`Self::constant`].
    pub argument: i64,
    /// The literal the body returns; `undefined` for a parameter.
    pub constant: Value,
}

impl PureCall {
    /// The callback's position among the call's arguments.
    pub const fn callback(&self) -> usize {
        if matches!(self.on, PureOn::From) { 1 } else { 0 }
    }

    /// Whether the trace guards the default species of an `Array` receiver.
    pub const fn species(&self) -> bool {
        matches!(self.on, PureOn::Array) && matches!(self.op, PureOp::Map | PureOp::Filter | PureOp::FlatMap)
    }

    /// Whether the answer needs [`run_pure_call`]: all but an array's `forEach` do.
    pub const fn helper(&self) -> bool {
        !matches!((self.on, self.op), (PureOn::Array, PureOp::ForEach))
    }

    /// Whether [`run_pure_call`] may decline with `UNBOUND`: it checks a typed receiver or
    /// `Array.from`'s source, and a `flatMap` result whose flattening could run code.
    pub const fn declines(&self) -> bool {
        !matches!(self.on, PureOn::Array) || matches!(self.op, PureOp::FlatMap)
    }

    /// The word [`run_pure_call`] decodes the operation and receiver from.
    pub const fn selector(&self) -> i64 {
        self.op as i64 | (self.on as i64) << 8
    }

    const fn decode(selector: i64) -> (PureOp, PureOn) {
        let op = PureOp::ALL[(selector & 0xff) as usize];
        let on = [PureOn::Array, PureOn::Typed, PureOn::From][(selector >> 8) as usize];
        (op, on)
    }

    /// The callback's class.
    const fn pure(argument: i64, constant: Value) -> Pure {
        if argument < 0 { Pure::Constant(constant) } else { Pure::Argument(argument as usize) }
    }
}

/// The [`PureCall`] a trace may make for `receiver.method(...args)` of the intrinsic `def`.
///
/// There is one when the callback's body is pure (its code prepared) while no tracing function
/// is set, and the receiver qualifies now ([`PureOn`]), so that the helper would not decline.
pub fn pure_call(rt: &mut Rt, def: &MethodDef, receiver: Value, args: &[Value]) -> Option<PureCall> {
    let in_table = |defs: &'static [MethodDef]| defs.as_ptr_range().contains(&core::ptr::from_ref(def));
    let (op, on) = if in_table(protos::ARRAY_METHODS) {
        (PureOp::of(def.name)?, PureOn::Array)
    } else if in_table(buffers::TYPED_ARRAY_METHODS) {
        (PureOp::of(def.name).filter(|&op| op != PureOp::FlatMap)?, PureOn::Typed)
    } else if in_table(globals::ARRAY_STATICS) && def.name == "from" {
        (PureOp::Map, PureOn::From)
    } else {
        return None;
    };
    let plan = |pure: Pure| {
        let (argument, constant) = match pure {
            Pure::Constant(value) => (-1, value),
            Pure::Argument(index) => (i64::try_from(index).ok()?, Value::UNDEFINED),
        };
        Some(PureCall { op, on, argument, constant })
    };
    match on {
        PureOn::Array => {
            if !(1..=2).contains(&args.len()) { return None; }
            let items = Gc::<List>::exact(receiver).filter(|items| items.header().aux() == 0)?;
            let call = plan(Pure::classify(rt, args[0])?)?;
            if call.species() && protos::array_species_proof(rt).is_none() { return None; }
            // A flattening that would run code declines every time.
            if op == PureOp::FlatMap && protos::pure_flat_map_nesting(rt, items, PureCall::pure(call.argument, call.constant)).is_none() {
                return None;
            }
            Some(call)
        }
        PureOn::Typed => {
            if !(1..=2).contains(&args.len()) { return None; }
            let call = plan(Pure::classify(rt, args[0])?)?;
            buffers::pure_typed_accepts(rt, op, receiver, PureCall::pure(call.argument, call.constant)).then_some(call)
        }
        PureOn::From => {
            if !(2..=3).contains(&args.len()) || !globals::is_array_ctor(rt, receiver) { return None; }
            let call = plan(Pure::classify(rt, args[1])?)?;
            globals::pure_from_accepts(rt, args[0]).then_some(call)
        }
    }
}

/// The result of the call [`pure_call`] planned, under the trace's guards of that plan.
///
/// The plan comes as its [`PureCall::selector`], `argument` and `constant`; `extra` is
/// `reduce`'s initial value (`MISSING` when not passed) or `Array.from`'s source, else
/// `undefined`. `UNBOUND`, with nothing done, where the plan [`PureCall::declines`].
///
/// # Errors
/// What the method raises: `MemoryError` allocating a result, `reduce`'s `TypeError` for no
/// elements and no initial value, a typed `map`'s `TypeError` storing a `BigInt` into a
/// Number array or the reverse.
pub fn run_pure_call(rt: &mut Rt, selector: i64, argument: i64, constant: Value, receiver: Value, extra: Value) -> PyResult<Value> {
    let (op, on) = PureCall::decode(selector);
    let pure = PureCall::pure(argument, constant);
    let answer = match on {
        PureOn::Array => {
            let items = Gc::<List>::exact(receiver).expect("the trace guards an exact list");
            protos::pure_array(rt, op, items, pure, receiver, extra)?
        }
        PureOn::Typed => buffers::pure_typed(rt, op, receiver, pure, extra)?,
        PureOn::From => globals::pure_from(rt, extra, pure)?,
    };
    Ok(answer.unwrap_or(Value::UNBOUND))
}

/// `reduce` (`reduceRight` when `right`) of the `len` elements `item` reads, for a [`Pure`]
/// callback called with `(acc, value, index, object)`, from `initial` (`MISSING` when not
/// passed). Each call returns the same function of its arguments, so only the last one
/// matters, and an `acc => acc` body keeps the first accumulator.
///
/// # Errors
/// `TypeError` for no elements and no initial value; what `item` raises.
pub(super) fn pure_reduce(
    rt: &mut Rt,
    pure: Pure,
    len: usize,
    mut item: impl FnMut(&mut Rt, usize) -> PyResult<Value>,
    initial: Value,
    right: bool,
    object: Value,
) -> PyResult<Value> {
    let (first, last) = if right { (len.wrapping_sub(1), 0) } else { (0, len.wrapping_sub(1)) };
    let given = initial != Value::MISSING;
    let acc = if given {
        initial
    } else if len > 0 {
        item(rt, first)?
    } else {
        return Err(type_error(rt, "Reduce of empty array with no initial value"));
    };
    // One call per element, less the first without an initial value.
    if len == usize::from(!given) {
        return Ok(acc);
    }
    let value = item(rt, last)?;
    Ok(pure.result(&[acc, value, int_value(last as i64), object]))
}
