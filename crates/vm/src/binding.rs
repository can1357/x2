//! `#[native]`: Rust functions, structs and impl blocks as Python and JavaScript natives.
//!
//! One attribute covers three shapes. A function becomes a builtin of either language; a
//! struct with its impl block becomes a class of either language. Every export follows its
//! own language's rules for arity, conversion and errors, and all of them call the same Rust
//! body through x2's native call window: no foreign ABI, no argument vector, no copy of a
//! string or of the caller's argument slots.
//!
//! ```ignore
//! use vm::binding::{Gc, PyResult, Rt, Str, Value, native};
//!
//! /// Return True if x is neither an infinity nor a NaN, and False otherwise.
//! #[native(py = "isfinite", js = "isFinite", pure)]
//! pub fn is_finite(x: f64) -> bool {
//!     x.is_finite()
//! }
//!
//! /// Events with listeners.
//! #[native(module = "events")]
//! pub struct EventEmitter {
//!     listeners: Value,
//!     max_listeners: Cell<u32>,
//! }
//!
//! #[native]
//! impl EventEmitter {
//!     #[constructor]
//!     fn new(rt: &mut Rt) -> PyResult<Self> { .. }
//!     /// Appends `listener` to `event`'s listeners.
//!     fn on(&self, rt: &mut Rt, event: Gc<Str>, listener: Value) -> PyResult<&Self> { .. }
//!     fn emit(&self, rt: &mut Rt, event: Gc<Str>, args: &[Value]) -> PyResult<bool> { .. }
//!     fn listener_count(&self, rt: &mut Rt, event: Gc<Str>) -> PyResult<u32> { .. }
//!     #[getter]
//!     fn max_listeners(&self) -> u32 { .. }
//!     #[setter]
//!     fn set_max_listeners(&self, limit: u32) { .. }
//!     fn default_max_listeners() -> u32 { 10 }
//! }
//! ```
//!
//! Registration stays explicit. `is_finite::PY` and `is_finite::JS` are [`MethodDef`]s for
//! each language's method table. `EventEmitter::PY.install(vm)` and
//! `EventEmitter::JS.install(vm)` create the classes ([`Class::install`]) and return them
//! for the caller to bind to a module or a global.
//!
//! # Languages and names
//!
//! An item is exported to both languages unless its attribute names `py` or `js`; then only
//! to those named. `py = "..."` and `js = "..."` rename. Otherwise Python sees the Rust name
//! and JavaScript its camelCase form (`listener_count` is `listenerCount`). In an impl
//! block, `#[native(...)]` on a function sets these for that member. The doc comment is the
//! Python `__doc__`, after a generated `__text_signature__`.
//!
//! # Parameters
//!
//! Fixed parameters are positional. Python requires exactly that many and rejects keywords;
//! JavaScript fills missing ones with `undefined`, ignores extras and reports the count as
//! `length`. Conversions run left to right:
//!
//! | Parameter | Python | JavaScript |
//! | --- | --- | --- |
//! | `f64` | `PyFloat_AsDouble` | `ToNumber` |
//! | `bool` | truth test (`__bool__` or `__len__`) | `ToBoolean` |
//! | `i32`, `u32` | `__index__`, checked for overflow | `ToInt32`, `ToUint32` |
//! | `Gc<Str>` | requires a `str`, including subclasses | `ToString` |
//! | [`Value`] | unchanged | unchanged |
//! | `&T` | the payload of a `T` instance | the payload of a `T` instance |
//! | leading `&mut Rt` | the runtime | the runtime |
//! | trailing `&[Value]` | the remaining arguments | the remaining arguments |
//!
//! A `Gc<Str>` is the VM string itself and a `&[Value]` is a slice of the caller's own
//! argument slots; neither is copied. `validate` (on an item, or on an impl block as its
//! default) replaces the conversions with [`ValidateArg`], which checks representation and
//! range and never runs guest code: `i32`/`u32` take an in-range integer (an integral
//! double in JavaScript, never a Python float), booleans and strings are not converted.
//! Implement [`FromArg`] and [`ValidateArg`] for a local type, for [`Python`],
//! [`JavaScript`] or both, to add a parameter type.
//!
//! # Results
//!
//! Native results convert through [`IntoReturn`]:
//!
//! | Result | Python | JavaScript |
//! | --- | --- | --- |
//! | [`Value`], [`This`] | unchanged | unchanged |
//! | `bool`, `f64` | `bool`, `float` | boolean, number |
//! | `i32`, `u32`, `i64`, `u64`, `usize` | `int` | number (rounded outside its exact range) |
//! | `Gc<Str>`, `&str`, `String` | `str` | string |
//! | `()` | `None` | `undefined` |
//! | `Option<T>` | converted `T` or `None` | converted `T` or `null` |
//! | `Vec<T>`, [`Array`] | `list` | `Array` |
//! | tuples of 2–4 results | `tuple` | `Array` |
//! | [`Object`] | `dict` | plain object |
//! | `Box<[u8]>`, [`Bytes`] | `bytes` | `Uint8Array` |
//!
//! Implement `IntoReturn<L>` for a Rust report to build it with `Object::<L>::new` and
//! `set`; pass snake_case keys and JavaScript gets camelCase. `Array::<L>::push` appends
//! converted values, and `Bytes::<L>::new` copies a byte slice. Keep builders in native
//! locals, not in untraced heap storage. `.value()` exposes the guest value held by
//! a builder. If a Rust `Vec` already contains guest values, keep them rooted separately.
//!
//! [`PyResult<T>`](PyResult) propagates an already pending exception. `Result<T, Fault>` can also
//! report new errors without knowing the language: [`Fault::runtime`] and [`Fault::lookup`]
//! raise `RuntimeError` or `LookupError` in Python and `Error` in JavaScript;
//! [`Fault::value`] raises `ValueError` or `RangeError`, and [`Fault::type_error`] raises
//! `TypeError` in both. `?` propagates an existing guest exception unchanged.
//!
//! In an impl block, `&Self` returns the receiver (`emitter.on(..).on(..)`), and `Self` a
//! new instance: of the receiver's class from a method, of the class the call names from
//! a function without a receiver. A property read supplies no positional arguments, so
//! a getter's trailing `&[Value]`, if present, receives an empty slice.
//!
//! # Classes
//!
//! On a struct, `#[native]` derives [`NativeObject`] from the fields ([`PayloadField`]
//! lists the accepted types) and records the class's `module`, `name` and doc comment
//! ([`ClassInfo`]). On the impl block it exports every function: `&self` functions are
//! methods, the others static, `#[constructor]` is the constructor, `#[getter] fn x` and
//! `#[setter] fn set_x` make the property `x`. Helpers that are not exported go in a
//! separate impl block. `binding/class.rs` has the ownership and reentrancy rules; in
//! short, methods take `&self` because guest code can re-enter them, and guest values that
//! change live in a guest collection the payload points to.
//!
//! A class is sealed unless its struct says `subclass`: `#[native(module = "events",
//! subclass)]`. Guests then extend it as any class of their language, `class Chat(Emitter)`
//! with `super().__init__(...)` or `class Chat extends Emitter` with `super(...)`, and those
//! calls are what run the Rust constructor. The payload of such a class sits in an object
//! of its own behind the instance: one more allocation per instance and one more load per
//! method call than a sealed class, whose payload is inside the instance. A function
//! returning `Self` makes an instance of the class itself in both layouts.
//!
//! # Python classes from Rust
//!
//! `#[native(py, open, module = "...")]` on an impl block (ADR 0218) makes a
//! [`PyOpenClass`]: no payload, built as its upstream class statement builds it, through
//! the metaclass's `__prepare__` and `metaclass(name, bases, namespace)`. Bases (`bases =
//! [Type, "module.Name"]`) are other open classes, payload classes or anything a module
//! exports; `metaclass = ...` names the metaclass. Methods take `this: This` (any
//! receiver) and bind their arguments as the Python function of `signature = "(self, ...)"`
//! does ([`Signature`], [`bind`]): absent parameters with defaults arrive as `None` in an
//! `Option`. `#[native(class)]` makes a `classmethod`, a function without `this` a
//! `staticmethod`, `#[getter]`/`#[setter]` a `property`, `#[native(attr)]` a data attribute.
//! Each member's definition is also a constant (`Type::PY_HANDLE` for `fn handle`), which
//! [`protocol::Found::is`] compares with what a lookup found: [`protocol`] reads attributes,
//! calls overridable methods and reads module globals the way the Python source does.
//!
//! # `pure`
//!
//! `pure` on a function of `f64`, `bool`, `i32` and `u32` declares a body that is
//! deterministic and neither reads mutable state, writes, raises, panics nor calls back.
//! Such a function gets one unboxed machine entry for both languages ([`NativeSig`]): the
//! quickened bytecode call and compiled code pass immediates straight to it and box nothing
//! ([`TypedWindow`]). Any other argument takes the ordinary entry, so conversions still run
//! guest code where the language says so, and the body runs once either way.

mod class;
mod export;
mod open;
mod payload;
pub mod protocol;
mod returns;
pub mod schema;
mod signature;

pub use abi::{Thread, Value};
pub use class::{
    ALLOCATE, Class, ClassInfo, NATIVE_HEADER_ALIGN, NATIVE_HEADER_SIZE, class_alloc, class_arg,
    class_init, class_instance, class_payload, class_ref, undeletable,
};
pub use crate::native_arg as impl_arg;
pub use crate::native_exports as exports;
pub use crate::native_module;
pub use crate::state::VmThread;
pub use export::{Export, Module, collect_schema, install_javascript, install_python};
pub use gc::Tracer;
pub use objects::native::NativeObject;
pub use objects::string::Str;
pub use objects::{
    Gc, MethodDef, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, TypedWindow,
};
pub use open::{
    Base, Member, MemberKind, OpenClass, PyBase, PyMember, PyMemberKind, PyOpenClass, Setup,
};
pub use payload::{PayloadField, Slot};
pub use protocol::{Found, Global, Name};
pub use pybi::{IntoReturn, native};
pub use returns::{Array, Bytes, Fault, Language, Object, camel_str};
pub use schema::{
    ClassSchema, FieldDescriptor, FieldKind, FieldWrite, FnSchema, ModuleSchema, ParamSchema,
    PropSchema, PublicClass, PublicFn, PublicParam, PublicProp, PublicSpec, PublicTypeAlias,
    ReconcileDiff, ReconcileReport, TargetLang, TypeRef, emit_dts, emit_public_dts,
    emit_public_pyi, emit_pyi, reconcile,
};
pub use signature::{Bound, Signature, bind};

use crate::js_runtime::{
    js_to_int32, js_to_number, js_to_string, js_to_uint32, js_truthy, type_error,
};
use objects::{Exc, number};

/// The receiver of a method: any object for an open class (ADR 0200), the instance holding
/// `&self` for a sealed one, which a [`Slot`] store names. Returning it gives the receiver
/// back, as chaining methods do (`emitter.on(..).on(..)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct This(Value);

impl This {
    /// The receiver `value`; generated entries make it.
    #[doc(hidden)]
    #[inline(always)]
    pub const fn new(value: Value) -> Self {
        Self(value)
    }

    /// The receiver itself.
    #[inline(always)]
    pub const fn value(self) -> Value {
        self.0
    }
}

impl core::ops::Deref for This {
    type Target = Value;

    #[inline(always)]
    fn deref(&self) -> &Value {
        &self.0
    }
}

/// Normalizes an `f64` for JavaScript return values (immediate int when integral and in
/// range, matching `js_runtime::number_value`).
#[doc(hidden)]
#[inline]
pub fn js_number(value: f64) -> Value {
    crate::js_runtime::number_value(value)
}

/// An optional native parameter that treats missing arguments, Python `None`, and JavaScript
/// `undefined` or `null` as absent.
///
/// By contrast, trailing `Option<T>` follows ES default-parameter rules in JavaScript:
/// missing or `undefined` is absent, while `null` is passed to `T`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct Nullable<T>(pub Option<T>);

impl<T> Nullable<T> {
    /// Extracts the inner `Option<T>`.
    #[must_use]
    #[inline(always)]
    pub fn into_inner(self) -> Option<T> {
        self.0
    }

    /// Borrows the inner value, if present.
    #[must_use]
    #[inline(always)]
    pub const fn as_ref(&self) -> Option<&T> {
        self.0.as_ref()
    }
}

impl<T> core::ops::Deref for Nullable<T> {
    type Target = Option<T>;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> From<Option<T>> for Nullable<T> {
    #[inline(always)]
    fn from(value: Option<T>) -> Self {
        Self(value)
    }
}

/// Language-neutral custom argument parser, bridged to [`FromArg`] and [`ValidateArg`] via
/// [`impl_arg!`].
pub trait Arg: Sized {
    /// Parses one guest value without knowing which language called the native.
    ///
    /// # Errors
    /// Reports a language-neutral [`Fault`], which the calling language raises as its own
    /// error class.
    fn from_value(rt: &mut Rt, value: Value) -> Result<Self, Fault>;
}

/// Implements [`FromArg`] and [`ValidateArg`] for both languages on a type implementing
/// [`Arg`].
#[macro_export]
macro_rules! native_arg {
    ($ty:ty) => {
        impl $crate::binding::FromArg<$crate::binding::Python> for $ty {
            #[inline]
            fn from_arg(
                rt: &mut $crate::binding::Rt,
                value: $crate::binding::Value,
            ) -> $crate::binding::PyResult<Self> {
                <Self as $crate::binding::Arg>::from_value(rt, value)
                    .map_err(|fault| <$crate::binding::Python as $crate::binding::Language>::raise(rt, fault))
            }
        }

        impl $crate::binding::FromArg<$crate::binding::JavaScript> for $ty {
            #[inline]
            fn from_arg(
                rt: &mut $crate::binding::Rt,
                value: $crate::binding::Value,
            ) -> $crate::binding::PyResult<Self> {
                <Self as $crate::binding::Arg>::from_value(rt, value)
                    .map_err(|fault| <$crate::binding::JavaScript as $crate::binding::Language>::raise(rt, fault))
            }
        }

        impl $crate::binding::ValidateArg<$crate::binding::Python> for $ty {
            #[inline]
            fn validate_arg(
                rt: &mut $crate::binding::Rt,
                value: $crate::binding::Value,
            ) -> $crate::binding::PyResult<Self> {
                <Self as $crate::binding::Arg>::from_value(rt, value)
                    .map_err(|fault| <$crate::binding::Python as $crate::binding::Language>::raise(rt, fault))
            }
        }

        impl $crate::binding::ValidateArg<$crate::binding::JavaScript> for $ty {
            #[inline]
            fn validate_arg(
                rt: &mut $crate::binding::Rt,
                value: $crate::binding::Value,
            ) -> $crate::binding::PyResult<Self> {
                <Self as $crate::binding::Arg>::from_value(rt, value)
                    .map_err(|fault| <$crate::binding::JavaScript as $crate::binding::Language>::raise(rt, fault))
            }
        }
    };
}

/// The result of an open class's initializer: `None`, which keeps the receiver, unless the
/// initializer returned an object to stand for the call (an ES5 `F.call(obj)` returns it).
#[doc(hidden)]
#[inline]
pub fn init_return(result: PyResult<Value>) -> PyResult<Value> {
    result.map(|value| if value.is_undefined() { Value::NONE } else { value })
}

impl<L> IntoReturn<L> for This {
    #[inline]
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(self.0)
    }
}

/// Selects Python's native argument and result conventions.
pub struct Python;

/// Selects JavaScript's native argument and result conventions.
pub struct JavaScript;

/// Converts one guest argument to a Rust value under language `L`'s rules.
pub trait FromArg<L>: Sized {
    /// # Errors
    /// Returns the guest exception if the argument cannot be converted.
    fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self>;
}

/// Checks one guest argument without coercion. Implementations must not invoke guest code.
pub trait ValidateArg<L>: Sized {
    /// # Errors
    /// Returns a guest type error if the argument is not already an admissible value.
    fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self>;
}

/// The allocation-free, tag-only subset of argument validation used by typed call windows.
#[doc(hidden)]
pub trait Immediate<L>: Sized {
    /// Extracts a matching scalar without dereferencing heap objects or invoking guest code.
    fn immediate(value: Value) -> Option<Self>;
}

/// Converts a Rust return value to the guest result for language `L`.
pub trait IntoReturn<L> {
    /// # Errors
    /// Propagates guest exceptions raised by the function or by result conversion.
    fn into_return(self, rt: &mut Rt) -> PyResult<Value>;
}

impl<L> FromArg<L> for Value {
    #[inline]
    fn from_arg(_: &mut Rt, value: Value) -> PyResult<Self> {
        Ok(value)
    }
}

impl<L> ValidateArg<L> for Value {
    #[inline]
    fn validate_arg(_: &mut Rt, value: Value) -> PyResult<Self> {
        Ok(value)
    }
}

impl<L> Immediate<L> for bool {
    #[inline]
    fn immediate(value: Value) -> Option<Self> {
        value.is_bool().then(|| value.as_bool())
    }
}

impl<L> Immediate<L> for f64 {
    #[inline]
    fn immediate(value: Value) -> Option<Self> {
        if value.is_float() {
            Some(value.as_f64())
        } else {
            value.is_int().then(|| value.as_int() as Self)
        }
    }
}

macro_rules! validate_scalar {
    ($ty:ty, $py:literal, $js:literal) => {
        impl ValidateArg<Python> for $ty {
            #[inline]
            fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                <Self as Immediate<Python>>::immediate(value).ok_or_else(|| {
                    rt.raise(
                        Exc::TypeError,
                        format_args!("expected {} (got {})", $py, rt.type_name(value)),
                    )
                })
            }
        }

        impl ValidateArg<JavaScript> for $ty {
            #[inline]
            fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                <Self as Immediate<JavaScript>>::immediate(value)
                    .ok_or_else(|| type_error(rt, concat!("expected ", $js)))
            }
        }
    };
}

validate_scalar!(bool, "bool", "a boolean");
validate_scalar!(f64, "int or float", "a number");
validate_scalar!(u8, "int in u8 range", "an integer in u8 range");
validate_scalar!(u16, "int in u16 range", "an integer in u16 range");
validate_scalar!(i32, "int in i32 range", "an integer in i32 range");
validate_scalar!(u32, "int in u32 range", "an integer in u32 range");

macro_rules! integer_binding {
    ($ty:ty, $js_coerce:ident) => {
        impl Immediate<Python> for $ty {
            #[inline]
            fn immediate(value: Value) -> Option<Self> {
                if !value.is_int() {
                    return None;
                }
                Self::try_from(value.as_int()).ok()
            }
        }

        impl Immediate<JavaScript> for $ty {
            #[inline]
            fn immediate(value: Value) -> Option<Self> {
                if !value.is_float() {
                    return <Self as Immediate<Python>>::immediate(value);
                }
                let n = value.as_f64();
                let int = n as Self;
                // Both 32-bit integer types round-trip exactly through f64. Saturation,
                // truncation and NaN all fail this comparison; either sign of zero passes.
                (f64::from(int) == n).then_some(int)
            }
        }

        impl FromArg<Python> for $ty {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                let exact = if value.is_int() {
                    value
                } else {
                    number::index(rt, value)?
                };
                // An exact Python int in the target range is always an immediate.
                <Self as Immediate<Python>>::immediate(exact).ok_or_else(|| {
                    rt.raise(
                        Exc::OverflowError,
                        concat!("integer outside ", stringify!($ty), " range"),
                    )
                })
            }
        }

        impl FromArg<JavaScript> for $ty {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                $js_coerce(rt, value)
            }
        }

        impl<L> IntoReturn<L> for $ty {
            #[inline]
            fn into_return(self, _: &mut Rt) -> PyResult<Value> {
                Ok(Value::int(i64::from(self)).expect("32-bit integers fit the immediate payload"))
            }
        }
    };
}

integer_binding!(i32, js_to_int32);
integer_binding!(u32, js_to_uint32);

macro_rules! small_unsigned_binding {
    ($ty:ty) => {
        impl Immediate<Python> for $ty {
            #[inline]
            fn immediate(value: Value) -> Option<Self> {
                if !value.is_int() {
                    return None;
                }
                Self::try_from(value.as_int()).ok()
            }
        }

        impl Immediate<JavaScript> for $ty {
            #[inline]
            fn immediate(value: Value) -> Option<Self> {
                if !value.is_float() {
                    return <Self as Immediate<Python>>::immediate(value);
                }
                let n = value.as_f64();
                let int = n as Self;
                (f64::from(int) == n).then_some(int)
            }
        }

        impl FromArg<Python> for $ty {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                let exact = if value.is_int() {
                    value
                } else {
                    number::index(rt, value)?
                };
                <Self as Immediate<Python>>::immediate(exact).ok_or_else(|| {
                    rt.raise(
                        Exc::OverflowError,
                        concat!("integer outside ", stringify!($ty), " range"),
                    )
                })
            }
        }

        impl FromArg<JavaScript> for $ty {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                Ok(js_to_uint32(rt, value)? as Self)
            }
        }
    };
}

small_unsigned_binding!(u8);
small_unsigned_binding!(u16);

macro_rules! wide_integer_binding {
    ($ty:ty, $low:expr, $high:expr, $py_desc:literal, $js_desc:literal) => {
        impl ValidateArg<Python> for $ty {
            #[inline]
            fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                if value.is_int() {
                    return Self::try_from(value.as_int()).map_err(|_| {
                        rt.raise(
                            Exc::TypeError,
                            format_args!("expected {} (got {})", $py_desc, rt.type_name(value)),
                        )
                    });
                }
                if let Some(big) = objects::int::python_object(value) {
                    return big
                        .inline()
                        .and_then(|n| Self::try_from(n).ok())
                        .ok_or_else(|| {
                            rt.raise(
                                Exc::OverflowError,
                                concat!("integer outside ", stringify!($ty), " range"),
                            )
                        });
                }
                Err(rt.raise(
                    Exc::TypeError,
                    format_args!("expected {} (got {})", $py_desc, rt.type_name(value)),
                ))
            }
        }

        impl FromArg<Python> for $ty {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                let exact = if value.is_int() {
                    value
                } else {
                    number::index(rt, value)?
                };
                if exact.is_int() {
                    return Self::try_from(exact.as_int()).map_err(|_| {
                        rt.raise(
                            Exc::OverflowError,
                            concat!("integer outside ", stringify!($ty), " range"),
                        )
                    });
                }
                objects::int::python_object(exact)
                    .and_then(|big| big.inline())
                    .and_then(|n| Self::try_from(n).ok())
                    .ok_or_else(|| {
                        rt.raise(
                            Exc::OverflowError,
                            concat!("integer outside ", stringify!($ty), " range"),
                        )
                    })
            }
        }

        impl ValidateArg<JavaScript> for $ty {
            #[inline]
            fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                if value.is_int() {
                    return Self::try_from(value.as_int())
                        .map_err(|_| type_error(rt, concat!("expected ", $js_desc)));
                }
                if value.is_float() {
                    let n = value.as_f64();
                    if n.fract() == 0.0 && ($low..$high).contains(&n) {
                        return Ok(n as Self);
                    }
                }
                Err(type_error(rt, concat!("expected ", $js_desc)))
            }
        }

        impl FromArg<JavaScript> for $ty {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                let n = js_to_number(rt, value)?;
                if !n.is_finite() {
                    return Ok(0);
                }
                Ok(n.trunc() as Self)
            }
        }
    };
}

// `i64::MAX` and `u64::MAX` round up to 2^63 / 2^64 as IEEE doubles, so upper bounds are exclusive.
wide_integer_binding!(
    i64,
    i64::MIN as f64,
    -(i64::MIN as f64),
    "int in i64 range",
    "an integer in i64 range"
);
wide_integer_binding!(
    u64,
    0.0,
    u64::MAX as f64,
    "int in u64 range",
    "an unsigned 64-bit integer"
);
wide_integer_binding!(
    usize,
    0.0,
    usize::MAX as f64,
    "int in usize range",
    "an unsigned integer"
);

macro_rules! heap_binding {
    ($ty:ty, $expected:literal) => {
        impl ValidateArg<Python> for Gc<$ty> {
            #[inline]
            fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                Self::downcast(value).ok_or_else(|| {
                    rt.raise(
                        Exc::TypeError,
                        format_args!("expected {}, not {}", $expected, rt.type_name(value)),
                    )
                })
            }
        }

        impl FromArg<Python> for Gc<$ty> {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                <Self as ValidateArg<Python>>::validate_arg(rt, value)
            }
        }

        impl ValidateArg<JavaScript> for Gc<$ty> {
            #[inline]
            fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                Self::downcast(value)
                    .ok_or_else(|| type_error(rt, concat!("expected ", $expected)))
            }
        }

        impl FromArg<JavaScript> for Gc<$ty> {
            #[inline]
            fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
                <Self as ValidateArg<JavaScript>>::validate_arg(rt, value)
            }
        }

        impl<L> IntoReturn<L> for Gc<$ty> {
            #[inline]
            fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
                Ok(self.value(rt))
            }
        }
    };
}

heap_binding!(crate::code::Code, "code");
heap_binding!(crate::function::Function, "function");
heap_binding!(crate::module::Module, "module");
heap_binding!(objects::dict::Dict, "dict");
heap_binding!(objects::list::List, "list");
heap_binding!(objects::bytes::Bytes, "bytes");
heap_binding!(objects::tuple::Tuple, "tuple");
heap_binding!(objects::Type, "type");

impl FromArg<Python> for f64 {
    #[inline]
    fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
        number::as_f64(rt, value)
    }
}

impl FromArg<JavaScript> for f64 {
    #[inline]
    fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
        js_to_number(rt, value)
    }
}

impl FromArg<Python> for bool {
    #[inline]
    fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
        number::truthy(rt, value)
    }
}

impl FromArg<JavaScript> for bool {
    #[inline]
    fn from_arg(_: &mut Rt, value: Value) -> PyResult<Self> {
        Ok(js_truthy(value))
    }
}

impl FromArg<Python> for Gc<Str> {
    #[inline]
    fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
        <Self as ValidateArg<Python>>::validate_arg(rt, value)
    }
}

impl ValidateArg<Python> for Gc<Str> {
    #[inline]
    fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
        Self::downcast(value).ok_or_else(|| {
            rt.raise(
                Exc::TypeError,
                format_args!("expected str, not {}", rt.type_name(value)),
            )
        })
    }
}

impl ValidateArg<JavaScript> for Gc<Str> {
    #[inline]
    fn validate_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
        Self::exact(value).ok_or_else(|| type_error(rt, "expected a string"))
    }
}

impl FromArg<JavaScript> for Gc<Str> {
    #[inline]
    fn from_arg(rt: &mut Rt, value: Value) -> PyResult<Self> {
        Ok(Self::downcast(js_to_string(rt, value)?).expect("ToString gives a string"))
    }
}

impl<L> IntoReturn<L> for Value {
    #[inline]
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(self)
    }
}

impl<L> IntoReturn<L> for f64 {
    #[inline]
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(Value::from_f64(self))
    }
}

impl<L> IntoReturn<L> for bool {
    #[inline]
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(Value::from_bool(self))
    }
}

impl<L> IntoReturn<L> for Gc<Str> {
    #[inline]
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        Ok(self.value(rt))
    }
}

impl IntoReturn<Python> for () {
    #[inline]
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(Value::NONE)
    }
}

impl IntoReturn<JavaScript> for () {
    #[inline]
    fn into_return(self, _: &mut Rt) -> PyResult<Value> {
        Ok(Value::UNDEFINED)
    }
}

impl<L, T: IntoReturn<L>> IntoReturn<L> for PyResult<T> {
    #[inline]
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        self?.into_return(rt)
    }
}
