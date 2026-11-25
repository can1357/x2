//! Builtin prototype methods the interpreter answers inside the call instruction.
//!
//! A `CALL_METHOD_NATIVE` site whose callee is one of these methods, called on a receiver
//! of the exact builtin type, runs it here on the live call window: no frame is published,
//! nothing allocates and nothing calls back. What a leaf cannot do that way (a locked or
//! sparse array, growth, a store that needs the write barrier, an argument that needs
//! conversion) it declines with nothing changed, and the site calls the method's native
//! body as it did before.
//!
//! [`MethodLeaf::plan`] picks the leaf when the site specialises (`ops::calls`). A method
//! [`MethodLeaf::run_leaf`] can answer without a call makes the site a `CALL_METHOD_LEAF`,
//! whose fast variant is that leaf alone; the others run through [`MethodLeaf::run`] in
//! `CALL_METHOD_NATIVE`, which may scan and move items. `Map` and `Set` have theirs in
//! [`super::CollectionMethod`].

use abi::Value;
use gc::Heap;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, MethodDef, Rt};

use super::ops_helpers::{MAX_ARRAY_LENGTH, js_strict_eq, same_value_zero};
use super::{int_value, protos};

/// A builtin method with an allocation-free interpreter path. The discriminant is the leaf
/// id a call site keeps; 0 is no leaf.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum MethodLeaf {
    /// `array.push(value)`.
    ArrayPush = 1,
    /// `array.pop()`.
    ArrayPop,
    /// `array.shift()`.
    ArrayShift,
    /// `array.includes(value)`.
    ArrayIncludes,
    /// `array.indexOf(value)`.
    ArrayIndexOf,
    /// `string.charCodeAt(index)` with an immediate int.
    StringCharCodeAt,
    /// `string.indexOf(needle)` with a string.
    StringIndexOf,
    /// `string.includes(needle)` with a string.
    StringIncludes,
    /// `string.startsWith(needle)` with a string.
    StringStartsWith,
    /// `string.endsWith(needle)` with a string.
    StringEndsWith,
}

impl MethodLeaf {
    /// One past the largest leaf id: a call site numbers its other leaves from here on.
    pub(crate) const END: u32 = Self::StringEndsWith as u32 + 1;

    /// The leaf of `def` called with `nargs` values, the receiver counted, on a receiver
    /// whose exact type is `receiver`. Pure.
    pub(crate) fn plan(rt: &Rt, receiver: Gc<Type>, def: &'static MethodDef, nargs: usize) -> Option<Self> {
        let defined_in = |methods: &[MethodDef]| methods.iter().any(|entry| core::ptr::eq(entry, def));
        if receiver == rt.ty(BuiltinType::List) && defined_in(protos::ARRAY_METHODS) {
            return match (def.name, nargs) {
                ("push", 2) => Some(Self::ArrayPush),
                ("pop", 1) => Some(Self::ArrayPop),
                ("shift", 1) => Some(Self::ArrayShift),
                ("includes", 2) => Some(Self::ArrayIncludes),
                ("indexOf", 2) => Some(Self::ArrayIndexOf),
                _ => None,
            };
        }
        if receiver == rt.ty(BuiltinType::Str) && defined_in(protos::STRING_METHODS) {
            return match (def.name, nargs) {
                ("charCodeAt", 2) => Some(Self::StringCharCodeAt),
                ("indexOf", 2) => Some(Self::StringIndexOf),
                ("includes", 2) => Some(Self::StringIncludes),
                ("startsWith", 2) => Some(Self::StringStartsWith),
                ("endsWith", 2) => Some(Self::StringEndsWith),
                _ => None,
            };
        }
        None
    }

    /// Whether [`Self::run_leaf`] can answer this method: its call sites then take the
    /// instruction form whose fast variant is the leaf alone.
    pub(crate) const fn calls_nothing(self) -> bool {
        matches!(self, Self::ArrayPush | Self::ArrayPop | Self::StringCharCodeAt)
    }

    /// The leaf a call site's id names.
    pub(crate) const fn from_id(id: u32) -> Option<Self> {
        Some(match id {
            1 => Self::ArrayPush,
            2 => Self::ArrayPop,
            3 => Self::ArrayShift,
            4 => Self::ArrayIncludes,
            5 => Self::ArrayIndexOf,
            6 => Self::StringCharCodeAt,
            7 => Self::StringIndexOf,
            8 => Self::StringIncludes,
            9 => Self::StringStartsWith,
            10 => Self::StringEndsWith,
            _ => return None,
        })
    }

    /// Runs the method on `receiver` with `arg`, its first argument (`undefined` for a
    /// method that takes none). `None` declines with nothing changed: the receiver is not
    /// of the exact type [`Self::plan`] saw, or the operation needs what a leaf may not do.
    #[inline(always)]
    pub(crate) fn run(self, rt: &Rt, receiver: Value, arg: Value) -> Option<Value> {
        match self.run_leaf(receiver, arg) {
            Some(value) => Some(value),
            None => self.run_scan(rt, receiver, arg),
        }
    }

    /// [`Self::run`] where nothing has to be called: a push into spare capacity, a pop,
    /// a code unit of one-byte text. `None` declines with nothing changed.
    #[inline(always)]
    pub(crate) fn run_leaf(self, receiver: Value, arg: Value) -> Option<Value> {
        match self {
            Self::ArrayPush => {
                let items = Gc::<List>::exact(receiver)?;
                let length = list::len(items);
                // SAFETY: the header of a live list read from a register.
                let barrier = arg.is_heap() && unsafe { Heap::needs_barrier(items.header_ptr()) };
                if items.header().aux() & list::JS_LOCKED != 0 || length >= MAX_ARRAY_LENGTH || barrier {
                    return None;
                }
                // SAFETY: the store needs no barrier, tested just above with nothing run since.
                if unsafe { list::append_unwatched(items, arg) } { Some(length_value(length + 1)) } else { None }
            }
            Self::ArrayPop => {
                let items = Gc::<List>::exact(receiver)?;
                if items.header().aux() & (list::JS_HOLES | list::JS_LOCKED) != 0 {
                    return None;
                }
                Some(match list::pop_dense(items) {
                    Some(value) => value,
                    None => Value::UNDEFINED,
                })
            }
            Self::StringCharCodeAt => {
                let text = Gc::<Str>::exact(receiver)?;
                let units = string::narrow_units(&text)?;
                if !arg.is_int() {
                    return None;
                }
                let index = arg.as_int();
                Some(if index >= 0 && (index as usize) < units.len() {
                    int_value(i64::from(units[index as usize]))
                } else {
                    Value::from_f64(f64::NAN)
                })
            }
            _ => None,
        }
    }

    /// [`Self::run`] of what [`Self::run_leaf`] leaves: the leaves that move or scan items
    /// and code units of wider text. Out of line, with the calls a fast variant may not make.
    #[inline(never)]
    fn run_scan(self, rt: &Rt, receiver: Value, arg: Value) -> Option<Value> {
        match self {
            Self::ArrayPush | Self::ArrayPop => None,
            Self::ArrayShift => {
                let items = Gc::<List>::exact(receiver)?;
                if items.header().aux() & (list::JS_HOLES | list::JS_LOCKED) != 0 {
                    return None;
                }
                Some(list::pop_front(rt, items).unwrap_or(Value::UNDEFINED))
            }
            Self::ArrayIncludes | Self::ArrayIndexOf => {
                let items = Gc::<List>::exact(receiver)?;
                // A hole reads through the prototype chain.
                if items.header().aux() & list::JS_HOLES != 0 {
                    return None;
                }
                let zero = self == Self::ArrayIncludes;
                // SAFETY: the scan runs no code and applies no list operation.
                let found = unsafe { list::items_slice(&items) }.iter().position(|&item| element_equals(item, arg, zero));
                Some(if zero {
                    Value::from_bool(found.is_some())
                } else {
                    found.map_or(int_value(-1), length_value)
                })
            }
            Self::StringCharCodeAt => {
                let text = Gc::<Str>::exact(receiver)?;
                if !arg.is_int() {
                    return None;
                }
                let unit = usize::try_from(arg.as_int()).ok().and_then(|index| string::utf16_unit_at(text, index));
                Some(unit.map_or_else(|| Value::from_f64(f64::NAN), |unit| int_value(i64::from(unit))))
            }
            Self::StringIndexOf | Self::StringIncludes | Self::StringStartsWith | Self::StringEndsWith => {
                let (text, needle) = (Gc::<Str>::exact(receiver)?, Gc::<Str>::exact(arg)?);
                Some(match self {
                    Self::StringIndexOf => string::utf16_find::<false>(text, needle, 0).map_or(int_value(-1), length_value),
                    Self::StringIncludes => Value::from_bool(string::utf16_find::<false>(text, needle, 0).is_some()),
                    _ => Value::from_bool(protos::has_affix(text, needle, self == Self::StringEndsWith)),
                })
            }
        }
    }
}

/// An array length or index as a JS number.
#[inline(always)]
fn length_value(length: usize) -> Value {
    int_value(i64::try_from(length).unwrap_or(i64::MAX))
}

/// `item === target`, or `SameValueZero` for `zero`. Two values with the same bits are
/// equal unless both are `NaN`; distinct immediates that are no floats never are.
#[inline(always)]
fn element_equals(item: Value, target: Value, zero: bool) -> bool {
    if item == target {
        return zero || !item.is_float() || !item.as_f64().is_nan();
    }
    let immediate = |value: Value| !value.is_heap() && !value.is_float();
    if immediate(item) && immediate(target) {
        return false;
    }
    if zero { same_value_zero(item, target) } else { js_strict_eq(item, target) }
}
