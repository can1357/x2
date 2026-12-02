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
//! [`super::CollectionMethod`]. The `Math` functions called with no receiver
//! (`Math.floor(x)`) have theirs in [`MathLeaf`].

use abi::Value;
use gc::Heap;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, MethodDef, Rt};

use super::globals::{self, extreme_step};
use super::ops_helpers::{MAX_ARRAY_LENGTH, js_strict_eq, js_to_int32_f64, same_value_zero};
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

/// A `Math` function the interpreter answers inside a `CALL_METHOD_LEAF` whose window has no
/// receiver (`Math.floor(x)`, `Math.max(a, b)`), when every argument is a number. The
/// discriminant is the id the call site keeps in its spare `perm[1]` byte; 0 is no leaf.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum MathLeaf {
    /// `Math.floor(x)`.
    Floor = 1,
    /// `Math.ceil(x)`.
    Ceil,
    /// `Math.round(x)`.
    Round,
    /// `Math.trunc(x)`.
    Trunc,
    /// `Math.abs(x)`.
    Abs,
    /// `Math.sqrt(x)`.
    Sqrt,
    /// `Math.min(x, y)`.
    Min,
    /// `Math.max(x, y)`.
    Max,
    /// `Math.imul(x, y)`.
    Imul,
    /// `Math.sign(x)`.
    Sign,
}

impl MathLeaf {
    /// The leaf of the `Math` function `def` called with `nargs` arguments. Pure.
    pub(crate) fn plan(def: &'static MethodDef, nargs: usize) -> Option<Self> {
        if !globals::MATH_FUNCTIONS.as_ptr_range().contains(&core::ptr::from_ref(def)) {
            return None;
        }
        Some(match (def.name, nargs) {
            ("floor", 1) => Self::Floor,
            ("ceil", 1) => Self::Ceil,
            ("round", 1) => Self::Round,
            ("trunc", 1) => Self::Trunc,
            ("abs", 1) => Self::Abs,
            ("sqrt", 1) => Self::Sqrt,
            ("min", 2) => Self::Min,
            ("max", 2) => Self::Max,
            ("imul", 2) => Self::Imul,
            ("sign", 1) => Self::Sign,
            _ => return None,
        })
    }

    /// The leaf a call site's id names.
    pub(crate) const fn from_id(id: u8) -> Option<Self> {
        Some(match id {
            1 => Self::Floor,
            2 => Self::Ceil,
            3 => Self::Round,
            4 => Self::Trunc,
            5 => Self::Abs,
            6 => Self::Sqrt,
            7 => Self::Min,
            8 => Self::Max,
            9 => Self::Imul,
            10 => Self::Sign,
            _ => return None,
        })
    }

    /// The function's result for the arguments `x` and `y` (`y` unused by the one-argument
    /// functions), as its native body computes it. `None` declines with nothing done: an
    /// argument is no number, so its conversion could run code or raise.
    #[inline(always)]
    pub(crate) fn run(self, x: Value, y: Value) -> Option<Value> {
        let number = |value: Value| {
            if value.is_int() {
                Some(value.as_int() as f64)
            } else if value.is_float() {
                Some(value.as_f64())
            } else {
                None
            }
        };
        match self {
            Self::Floor | Self::Ceil | Self::Round | Self::Trunc => {
                if x.is_int() {
                    return Some(x);
                }
                let x = number(x)?;
                Some(integral_value(match self {
                    Self::Floor => integral(x, Toward::Down),
                    Self::Ceil => integral(x, Toward::Up),
                    Self::Round => round(x),
                    _ => integral(x, Toward::Zero),
                }))
            }
            Self::Abs if x.is_int() => Some(int_value(x.as_int().abs())),
            Self::Abs => Some(Value::from_f64(number(x)?.abs())),
            Self::Sqrt => Some(Value::from_f64(number(x)?.sqrt())),
            Self::Sign if x.is_int() => Some(int_value(x.as_int().signum())),
            Self::Sign => Some(globals::sign_number(number(x)?)),
            Self::Min | Self::Max => {
                let max = self == Self::Max;
                if x.is_int() && y.is_int() {
                    let (a, b) = (x.as_int(), y.as_int());
                    return Some(int_value(if max { a.max(b) } else { a.min(b) }));
                }
                let first = extreme_step(if max { f64::NEG_INFINITY } else { f64::INFINITY }, number(x)?, max);
                Some(Value::from_f64(extreme_step(first, number(y)?, max)))
            }
            Self::Imul => {
                // `ToInt32` of each number: an immediate int wraps modulo 2^32.
                let int32 = |value: Value| {
                    if value.is_int() {
                        Some(value.as_int() as i32)
                    } else if value.is_float() {
                        Some(js_to_int32_f64(value.as_f64()))
                    } else {
                        None
                    }
                };
                Some(int_value(i64::from(int32(x)?.wrapping_mul(int32(y)?))))
            }
        }
    }
}

/// A `CALL_METHOD_LEAF` leaf the baseline tier emits as machine code at the call site.
///
/// The code (`jit::baseline`'s `method_leaf`) has exactly the semantics of [`MethodLeaf::run_leaf`]
/// and [`MathLeaf::run`]: whatever those decline, the machine code declines too, to
/// `ops::method_leaf_site` and then the native body. `ops::compiled_method_leaf` decodes it
/// from a call site record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CompiledLeaf {
    /// `array.push(value)` into spare capacity of an unlocked array.
    ArrayPush,
    /// `array.pop()` of an array without holes or locks.
    ArrayPop,
    /// `string.charCodeAt(index)` of inline one-byte text with an immediate int index.
    StringCharCodeAt,
    /// `Math.floor(x)`.
    Floor,
    /// `Math.ceil(x)`.
    Ceil,
    /// `Math.round(x)`.
    Round,
    /// `Math.trunc(x)`.
    Trunc,
    /// `Math.abs(x)`.
    Abs,
    /// `Math.sqrt(x)`.
    Sqrt,
    /// `Math.min(x, y)`.
    Min,
    /// `Math.max(x, y)`.
    Max,
    /// `Math.sign(x)`.
    Sign,
}

impl CompiledLeaf {
    /// The compiled form of the receiver leaf `leaf`; `None` for the leaves that scan.
    pub(crate) const fn of_method(leaf: MethodLeaf) -> Option<Self> {
        Some(match leaf {
            MethodLeaf::ArrayPush => Self::ArrayPush,
            MethodLeaf::ArrayPop => Self::ArrayPop,
            MethodLeaf::StringCharCodeAt => Self::StringCharCodeAt,
            _ => return None,
        })
    }

    /// The compiled form of the `Math` leaf `leaf`.
    pub(crate) const fn of_math(leaf: MathLeaf) -> Option<Self> {
        Some(match leaf {
            MathLeaf::Floor => Self::Floor,
            MathLeaf::Ceil => Self::Ceil,
            MathLeaf::Round => Self::Round,
            MathLeaf::Trunc => Self::Trunc,
            MathLeaf::Abs => Self::Abs,
            MathLeaf::Sqrt => Self::Sqrt,
            MathLeaf::Min => Self::Min,
            MathLeaf::Max => Self::Max,
            MathLeaf::Sign => Self::Sign,
            MathLeaf::Imul => return None,
        })
    }

    /// The `Math` leaf id a `NO_SELF` site keeps in its spare `perm` byte
    /// (`ops::MATH_LEAF_OFFSET`), which the compiled code guards; `None` for a receiver leaf,
    /// whose id is part of the guarded `aux` word.
    #[must_use]
    pub const fn math_id(self) -> Option<u8> {
        Some(match self {
            Self::ArrayPush | Self::ArrayPop | Self::StringCharCodeAt => return None,
            Self::Floor => MathLeaf::Floor as u8,
            Self::Ceil => MathLeaf::Ceil as u8,
            Self::Round => MathLeaf::Round as u8,
            Self::Trunc => MathLeaf::Trunc as u8,
            Self::Abs => MathLeaf::Abs as u8,
            Self::Sqrt => MathLeaf::Sqrt as u8,
            Self::Min => MathLeaf::Min as u8,
            Self::Max => MathLeaf::Max as u8,
            Self::Sign => MathLeaf::Sign as u8,
        })
    }

    /// The call's argument count, the receiver not counted.
    #[must_use]
    pub const fn arity(self) -> usize {
        match self {
            Self::ArrayPop => 0,
            Self::Min | Self::Max => 2,
            _ => 1,
        }
    }
}

/// Where [`integral`] rounds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Toward {
    Down,
    Up,
    Zero,
}

/// `x.floor()`, `x.ceil()` or `x.trunc()` without a call: x86-64's baseline has no rounding
/// instruction, and a libm call would give the leaf handler a frame. A magnitude of 2^52
/// or more, an infinity and NaN are integral already; a zero result keeps `x`'s sign.
#[inline(always)]
fn integral(x: f64, toward: Toward) -> f64 {
    if !(x.abs() < 4_503_599_627_370_496.0) {
        return x;
    }
    let truncated = x as i64 as f64;
    let rounded = match toward {
        Toward::Down if truncated > x => truncated - 1.0,
        Toward::Up if truncated < x => truncated + 1.0,
        _ => truncated,
    };
    if rounded == 0.0 { 0.0_f64.copysign(x) } else { rounded }
}

/// [`globals::js_round`] without a call ([`integral`]).
#[inline(always)]
fn round(x: f64) -> f64 {
    if !(x.abs() < 4_503_599_627_370_496.0) || integral(x, Toward::Zero) == x {
        return x;
    }
    // The fraction `x - floor(x)` is exact; `floor(x + 0.5)` is not (the largest double
    // below 0.5 would round up).
    let floor = integral(x, Toward::Down);
    let rounded = if x - floor >= 0.5 { floor + 1.0 } else { floor };
    if rounded == 0.0 && x < 0.0 { -0.0 } else { rounded }
}

/// [`super::number_value`] of an integral double, an infinity or NaN, without its fraction
/// test.
#[inline(always)]
fn integral_value(f: f64) -> Value {
    if f.abs() < 70_368_744_177_664.0 && !(f == 0.0 && f.is_sign_negative())
        && let Some(value) = Value::int(f as i64)
    {
        return value;
    }
    Value::from_f64(f)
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
