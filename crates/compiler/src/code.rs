//! The compiler's output for one code object, independent of the runtime.
//!
//! A [`CodeUnit`] holds everything the runtime needs to build its `Code` object: the
//! canonical instruction words, a typed constant pool, the names table, cell and cache-site
//! descriptors, the exception, position and loop-header tables, and the frame shape.
//! Nothing here is a runtime `Value`; the runtime materialises constants in pool order, so
//! a tuple's elements and a nested code unit always precede the entries that refer to them.

use std::fmt;
use std::ops::{BitOr, BitOrAssign};

use abi::Ins;
use frontend::ast::{IntLiteral, PyStr, PyString};

macro_rules! index_type {
    ($(#[doc = $doc:literal])* $name:ident) => {
        $(#[doc = $doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
        pub struct $name(u32);

        impl $name {
            /// The index `index`.
            #[inline]
            pub const fn new(index: u32) -> Self {
                Self(index)
            }

            /// Position in the table this index points into.
            #[inline]
            pub const fn index(self) -> usize {
                self.0 as usize
            }

            /// The value an instruction operand carries.
            #[inline]
            pub const fn raw(self) -> u32 {
                self.0
            }
        }
    };
}

index_type! {
    /// Index into a code unit's constant pool `K`.
    ConstIdx
}
index_type! {
    /// Index into a code unit's names table.
    NameIdx
}
index_type! {
    /// Index into a code unit's cell descriptors (the `U` operand role).
    CellIdx
}

macro_rules! bit_flags {
    (
        $(#[doc = $doc:literal])*
        $name:ident { $($(#[doc = $flag_doc:literal])* $flag:ident = $bit:expr,)* }
    ) => {
        $(#[doc = $doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
        pub struct $name(u32);

        impl $name {
            $($(#[doc = $flag_doc])* pub const $flag: Self = Self($bit);)*

            /// No flags.
            pub const fn empty() -> Self {
                Self(0)
            }

            /// The raw bits.
            #[inline]
            pub const fn bits(self) -> u32 {
                self.0
            }

            /// The flags with raw bits `bits`, unknown bits kept.
            #[inline]
            pub const fn from_bits_retain(bits: u32) -> Self {
                Self(bits)
            }

            /// Whether every flag in `other` is set.
            #[inline]
            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }

            /// Whether any flag in `other` is set.
            #[inline]
            pub const fn intersects(self, other: Self) -> bool {
                self.0 & other.0 != 0
            }

            /// Sets the flags in `other`.
            pub const fn insert(&mut self, other: Self) {
                self.0 |= other.0;
            }
        }

        impl BitOr for $name {
            type Output = Self;

            #[inline]
            fn bitor(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }
        }

        impl BitOrAssign for $name {
            fn bitor_assign(&mut self, other: Self) {
                self.0 |= other.0;
            }
        }
    };
}

bit_flags! {
    /// Code-object flags, with CPython's `co_flags` bit values.
    CodeFlags {
        /// Locals live in frame slots (`CO_OPTIMIZED`): every function-like scope.
        OPTIMIZED = 0x1,
        /// A fresh locals namespace per call (`CO_NEWLOCALS`).
        NEWLOCALS = 0x2,
        /// Has a `*args` parameter.
        VARARGS = 0x4,
        /// Has a `**kwargs` parameter.
        VARKEYWORDS = 0x8,
        /// Defined inside another function-like scope.
        NESTED = 0x10,
        /// A generator function.
        GENERATOR = 0x20,
        /// An `async def` without `yield`.
        COROUTINE = 0x80,
        /// An `async def` with `yield`.
        ASYNC_GENERATOR = 0x200,
        /// `JavaScript` code that reads its own `new.target` (set with [`Self::JS`] only): its
        /// entry takes the target its construct offers (`docs/contracts/vm.md`), so a
        /// construct must not enter it without offering one.
        JS_NEW_TARGET = 0x400,
        /// The JS compiler proved this ordinary function has no dynamic access to its
        /// frame slots. Its GC roots may use fixed-local liveness in addition to temp liveness.
        JS_LIVE_LOCALS = 0x0001_0000,
        /// `JavaScript` code that reads its `arguments` only as `arguments.length`: the slot
        /// after the formal parameters (where [`Self::JS_ARGUMENTS`] keeps the object) holds
        /// the count of explicit arguments as an int, which every call path writes.
        JS_ARGC = 0x0000_8000,
        /// JS formal length and original source occupy the final internal constant record.
        JS_FUNCTION_METADATA = 0x0080_0000,
        /// Packed `(pc: u32, hint: u8)` branch-likelihood table occupies the internal constant
        /// slot immediately before [`Self::JS_FUNCTION_METADATA`] (or the final slot when absent).
        BRANCH_HINTS = 0x0040_0000,
        /// Compiled under `from __future__ import annotations`.
        FUTURE_ANNOTATIONS = 0x0100_0000,
        /// The body starts with a docstring.
        HAS_DOCSTRING = 0x0400_0000,
        /// A function defined directly in a class body. `JavaScript` method code takes its
        /// `this` (slot 0) from the first argument of a call without a receiver (the instance
        /// Python's `property` or `C.m(self, …)` passes); [`Self::JS_THIS`] narrows that for
        /// class methods and accessors.
        METHOD = 0x0800_0000,
        /// `JavaScript` module code of a CommonJS module (set with [`Self::JS`] only): its
        /// prologue binds Node's module wrapper names in its globals.
        JS_COMMONJS = 0x0200_0000,
        /// `TypeScript`/`JavaScript` code: `JavaScript` semantics for the `JS_*` opcodes, arity
        /// and `undefined` for missing parameters.
        JS = 0x1000_0000,
        /// `JavaScript` code with its own `this` binding in slot 0 (not an arrow function): the
        /// receiver of a method call, else `undefined`. With [`Self::METHOD`] (a class
        /// method or accessor), only a plain call from `JavaScript` code binds `undefined`
        /// (`const f = obj.m; f(x)`, a getter taken from its property descriptor); Python
        /// code and natives pass the receiver first.
        JS_THIS = 0x2000_0000,
        /// An ordinary synchronous `JavaScript` function declaration or expression usable with `new`.
        JS_CONSTRUCTABLE = 0x4000_0000,
        /// Collects the original explicit arguments after the formal parameter slots.
        JS_ARGUMENTS = 0x8000_0000,
    }
}

impl CodeFlags {
    /// Discards the JS compiler's scope claim on code rebuilt from public metadata.
    /// The same raw bit in user-defined Python `co_flags` has no such meaning.
    pub const fn without_js_live_locals(self) -> Self {
        if self.contains(Self::JS) {
            Self(self.0 & !Self::JS_LIVE_LOCALS.0)
        } else {
            self
        }
    }

    /// Calls create a generator, coroutine or async generator instead of running the body.
    pub const fn is_resumable(self) -> bool {
        self.intersects(Self(
            Self::GENERATOR.0 | Self::COROUTINE.0 | Self::ASYNC_GENERATOR.0,
        ))
    }

    /// First slot of the parameters of code with these flags ([`CodeUnit::param_base`]).
    pub const fn param_base(self) -> u32 {
        self.is_resumable() as u32 + !self.contains(Self::OPTIMIZED) as u32
    }

    /// Number of parameter slots of code with these flags and counts
    /// ([`CodeUnit::param_count`]).
    pub const fn param_count(self, argcount: u32, kwonly: u32) -> u32 {
        argcount
            + kwonly
            + self.contains(Self::VARARGS) as u32
            + self.contains(Self::VARKEYWORDS) as u32
            + self.contains(Self::JS_ARGUMENTS) as u32
            + self.contains(Self::JS_ARGC) as u32
    }
}

bit_flags! {
    /// Which optional inputs a `MAKE_FUNCTION` spec window holds, in window order.
    FunctionInputs {
        /// Tuple of positional parameter defaults.
        DEFAULTS = 0x1,
        /// Dict of keyword-only parameter defaults.
        KWDEFAULTS = 0x2,
        /// The `__annotate__` function (PEP 649).
        ANNOTATE = 0x4,
        /// The `__type_params__` tuple of a generic function.
        TYPE_PARAMS = 0x8,
    }
}

impl FunctionInputs {
    /// Number of window slots the inputs occupy.
    pub const fn len(self) -> u32 {
        self.0.count_ones()
    }

    /// Whether the spec has no optional inputs.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Immutable description of `MAKE_FUNCTION`'s register inputs.
///
/// The inputs occupy the window `R[base .. base + inputs.len() + cells]`: first the optional
/// inputs present in `inputs`, in flag order, then the closure entries. Without `env` those
/// are the child's whole closure: one cell object (or captured value) per free variable of
/// the child code, in the order of its closure entries. With `env` the child's closure is the
/// running frame's shared environment tuple and the entries are the ones this site stores
/// into it first.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct FunctionSpec {
    /// Optional inputs present.
    pub inputs: FunctionInputs,
    /// First slot of the window.
    pub base: u32,
    /// Closure entries after the optional inputs.
    pub cells: u32,
    /// The shared environment the function closes over, instead of a tuple of its own.
    pub env: Option<EnvSpec>,
}

/// The shared closure environment of a `MAKE_FUNCTION` ([`FunctionSpec::env`]): one tuple
/// per activation of the creating function, the closure of every function that activation
/// makes with such a spec. Each child reads its free variables at the tuple's indices.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct EnvSpec {
    /// The fixed frame slot holding the tuple; unbound until the first creation makes it.
    pub slot: u32,
    /// The tuple's length.
    pub len: u32,
    /// The tuple index each window entry is stored at, in window order: `cells` of them.
    pub targets: Box<[u32]>,
}

/// Immutable description of a class pattern for `MATCH_CLASS`.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ClassPattern {
    /// Number of positional sub-patterns, matched through `__match_args__`.
    pub positional: u32,
    /// Keyword attribute names, in source order.
    pub keywords: Box<[NameIdx]>,
}

/// An exact Python integer of any size, in canonical form.
///
/// `Small` holds every value that fits an `i64`; `Big` holds the rest as a sign and a
/// magnitude of little-endian base-2**32 limbs whose last limb is non-zero, so equal values
/// have equal representations.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Int {
    /// A value in `i64` range.
    Small(i64),
    /// A value outside `i64` range.
    Big {
        /// Whether the value is negative.
        negative: bool,
        /// Little-endian base-2**32 limbs of the absolute value.
        magnitude: Box<[u32]>,
    },
}

/// Sign of an integer being canonicalised.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sign {
    NonNegative,
    Negative,
}

impl Int {
    /// The non-negative integer whose little-endian base-2**32 limbs are `limbs`.
    pub fn from_limbs(limbs: &[u32]) -> Self {
        Self::canonical(Sign::NonNegative, limbs)
    }

    fn canonical(sign: Sign, limbs: &[u32]) -> Self {
        let used = limbs
            .iter()
            .rposition(|&limb| limb != 0)
            .map_or(0, |last| last + 1);
        let limbs = &limbs[..used];
        let negative = sign == Sign::Negative;
        if limbs.len() <= 2 {
            let magnitude = limbs
                .iter()
                .rev()
                .fold(0u64, |acc, &limb| (acc << 32) | u64::from(limb));
            let value = if negative {
                -i128::from(magnitude)
            } else {
                i128::from(magnitude)
            };
            if let Ok(small) = i64::try_from(value) {
                return Self::Small(small);
            }
        }
        Self::Big {
            negative,
            magnitude: limbs.into(),
        }
    }

    /// The value of a non-negative source literal.
    pub fn from_literal(literal: IntLiteral<'_>) -> Self {
        match literal {
            IntLiteral::Small(value) => Self::from_limbs(&[value as u32, (value >> 32) as u32]),
            IntLiteral::Big(limbs) => Self::from_limbs(limbs),
        }
    }

    /// The negated value.
    pub fn negated(&self) -> Self {
        match *self {
            Self::Small(value) => value
                .checked_neg()
                .map_or_else(|| Self::from_limbs(&[0, 0x8000_0000]), Self::Small),
            Self::Big {
                negative,
                ref magnitude,
            } => Self::canonical(
                if negative {
                    Sign::NonNegative
                } else {
                    Sign::Negative
                },
                magnitude,
            ),
        }
    }
}

/// One entry of the constant pool.
///
/// Entries are deduplicated by kind and exact value, never by Python equality: `1`, `1.0`
/// and `True` are three entries, as are `0.0` and `-0.0`. Floats are kept as bit patterns.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Constant {
    /// `None`.
    None,
    /// `...`.
    Ellipsis,
    /// `JavaScript`'s `undefined`.
    Undefined,
    /// `True` or `False`.
    Bool(bool),
    /// A Python integer (also used for immediate JS Numbers).
    Int(Int),
    /// A distinct BigInt primitive, with the same exact sign and digits as `Int`.
    BigInt(Int),
    /// A float, by bit pattern.
    Float(u64),
    /// A complex number, by the bit patterns of its parts.
    Complex {
        /// Bits of the real part.
        real: u64,
        /// Bits of the imaginary part.
        imag: u64,
    },
    /// A `str`, possibly with lone surrogates.
    Str(PyString),
    /// The owning unit's filename at load time (JS module import referrers). Never aliases
    /// an equal user-written literal when a cached module moves to another directory.
    Filename,
    /// A `bytes` value.
    Bytes(Box<[u8]>),
    /// A tuple of earlier constants.
    Tuple(Box<[ConstIdx]>),
    /// A frozenset of earlier constants, in insertion order.
    FrozenSet(Box<[ConstIdx]>),
    /// `slice(start, stop, step)` of earlier constants (`None` for an absent part), as
    /// CPython 3.14 folds a subscript slice of literals.
    Slice {
        /// The start constant.
        start: ConstIdx,
        /// The stop constant.
        stop: ConstIdx,
        /// The step constant.
        step: ConstIdx,
    },
    /// A nested code unit: index into [`CodeUnit::children`].
    Code(u32),
    /// The register inputs of a `MAKE_FUNCTION`.
    Function(FunctionSpec),
    /// Keyword-argument names of a call site, as interned names.
    KwNames(Box<[NameIdx]>),
    /// Ordered keys for `BUILD_DICT_SHAPE`, by constant index (not interned name).
    DictShape(Box<[ConstIdx]>),
    /// A `MATCH_CLASS` spec.
    ClassPattern(ClassPattern),
    /// The string parts of a t-string for `BUILD_TEMPLATE`: a tuple of earlier `Str` constants.
    Template(Box<[ConstIdx]>),
    /// A runtime-provided object the compiler needs without a shadowable name lookup.
    Intrinsic(Intrinsic),
}

/// Objects the runtime provides for `Constant::Intrinsic`; see `docs/contracts/codegen.md`.
///
/// The functions are native callables invoked with `CALL`; they mirror CPython's
/// `CALL_INTRINSIC_*` operations that have no opcode here.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum Intrinsic {
    /// The `StopAsyncIteration` class, for the `async for` exit handler.
    StopAsyncIteration,
    /// `print_expr(value)`: interactive-mode display through `sys.displayhook`.
    PrintExpr,
    /// `typevar(name)`.
    TypeVar,
    /// `typevar_with_bound(name, evaluate_bound)`.
    TypeVarWithBound,
    /// `typevar_with_constraints(name, evaluate_constraints)`.
    TypeVarWithConstraints,
    /// `paramspec(name)`.
    ParamSpec,
    /// `typevartuple(name)`.
    TypeVarTuple,
    /// `set_typeparam_default(type_param, evaluate_default)`, returning the type parameter.
    SetTypeParamDefault,
    /// `subscript_generic(type_params)`: `typing.Generic[*type_params]`.
    SubscriptGeneric,
    /// `typealias(name, type_params_or_none, evaluate_value)`: a `typing.TypeAliasType`.
    TypeAlias,
    /// `js_new(constructor, *args)`: the `JavaScript` `new` operator.
    JsNew,
    /// `js_delete_prop(object, key)`: the `JavaScript` `delete` operator.
    JsDeleteProp,
    /// `js_enum_keys(object)`: the enumerable string keys `for … in` visits.
    JsEnumKeys,
    /// Selects a constructor's object return or the receiver it initialized.
    JsConstructorResult,
    /// `js_unwrap_exc(exception)`: the `JavaScript` value a caught exception carries.
    JsUnwrapExc,
    /// `js_object_rest(object, excluded_keys)`: the object of an object-rest pattern.
    JsObjectRest,
    /// `js_import(specifier)`: a `TypeScript`/`JavaScript` module import.
    JsImport,
    /// JS iteration, destructuring and control-flow operations emitted by the TS compiler.
    JsControl,
    /// Copies the enumerable own properties of a spread operand into a fresh literal.
    JsObjectSpread,
    /// Defines an own data or accessor property in a JavaScript object literal, or a class
    /// field on its receiver.
    JsObjectDefine,
    /// Applies an object literal's `__proto__` initializer without a global lookup.
    JsObjectWithProto,
    /// `(object, slots)`: makes the entries of a fresh object literal at the constant
    /// indices `slots` accessors. The value of each is its getter, or a
    /// `(getter, setter)` pair.
    JsObjectAccessors,
    /// `js_await(value)`: the promise a `JavaScript` `await` suspends on (any value, thenable
    /// or Python awaitable converted, marked handled); the delegate of the `await` loop.
    JsAwait,
    /// `js_get_async_iterator(iterable)`: the iterator `for await … of` drives with
    /// `AITER_NEXT` (async generators, `[Symbol.asyncIterator]`, Python async iterables,
    /// sync iterables).
    JsGetAsyncIterator,
    /// `js_import_async(specifier, from_file)`: dynamic `import()`, a promise of the module.
    JsImportAsync,
    /// Registers a `using` resource and its disposer on the current lexical stack.
    JsAddDisposable,
    /// Runs a lexical stack's disposers, combining any errors with a pending exception.
    JsDispose,
    /// Raises a JavaScript `TypeError` on writing an immutable lexical binding.
    JsReadonly,
    /// Closes a JavaScript iterator when a loop finishes abruptly.
    JsCloseIterator,
    /// Calls `eval`, using the captured scope only for the original JS evaluator.
    JsDirectEval,
    /// Creates and accesses lexical private class brands without ordinary property lookup.
    JsPrivate,
    /// `js_set_global(name, value, strict)`: `PutValue` on an unresolvable reference — the
    /// assignment to a name no scope declares writes the realm's global object (the frame's
    /// builtins) through its property protocol; strict code throws a `ReferenceError` when
    /// the global object has no such property.
    JsSetGlobal,
    /// Makes a fresh JS `RegExp` from a constant (source, flags) literal recipe.
    JsRegExpLiteral,
    /// Calls a resolved JS member reference with its original receiver, without an
    /// observable lookup of `Function.prototype.call` or `apply`.
    JsReferenceCall,
    /// Calls a resolved JS member with its receiver and an already expanded argument list.
    JsReferenceApply,
}

impl Constant {
    /// The float constant `value`.
    pub const fn float(value: f64) -> Self {
        Self::Float(value.to_bits())
    }

    /// The complex constant `real + imag*j`.
    pub const fn complex(real: f64, imag: f64) -> Self {
        Self::Complex {
            real: real.to_bits(),
            imag: imag.to_bits(),
        }
    }

    /// The string constant `text`.
    pub fn str(text: PyStr<'_>) -> Self {
        let mut value = PyString::new();
        value.push_py_str(text);
        Self::Str(value)
    }
}

/// Where the cell behind a `U` operand lives.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CellSource {
    /// A cell this frame owns, kept in frame slot `.0` (created by `MAKE_CELL`).
    Slot(u32),
    /// A captured JS loop binding: a raw value until its cell is requested by `CELL_REF`.
    LazySlot(u32),
    /// Entry `.0` of the running function's closure tuple.
    Closure(u32),
    /// Entry `.0` of the running function's closure tuple, holding a JS binding's value
    /// itself rather than a cell: the binding is never written after the closure was made
    /// (a parameter nothing assigns), so the value is all its readers need. Only loaded.
    Value(u32),
}

impl CellSource {
    /// The frame slot of an owned cell or lazy binding, if any.
    pub const fn local_slot(self) -> Option<u32> {
        match self {
            Self::Slot(slot) | Self::LazySlot(slot) => Some(slot),
            Self::Closure(_) | Self::Value(_) => None,
        }
    }

    /// The closure tuple entry of a free variable (a cell or a captured value), if any.
    pub const fn closure_entry(self) -> Option<u32> {
        match self {
            Self::Closure(index) | Self::Value(index) => Some(index),
            Self::Slot(_) | Self::LazySlot(_) => None,
        }
    }
}

/// A cell or free variable of a code unit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CellDesc {
    /// The variable's name, for error messages and closure building.
    pub name: NameIdx,
    /// Where the cell lives.
    pub source: CellSource,
    /// A `JavaScript` `const` binding: its cell is initialized once and never stored again
    /// (an assignment raises before storing), so code may treat an initialized cell's
    /// contents as constant.
    pub constant: bool,
}

/// What a `GET_ITER`/`GET_AITER` site's iterator is for; `ITER_NEXT`/`AITER_NEXT` share the site.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum IterSite {
    /// A `for` loop or comprehension (`GET_ITER`, then `ITER_NEXT`).
    For,
    /// An `async for` loop or comprehension (`GET_AITER`, then `AITER_NEXT`).
    AsyncFor,
    /// The delegate of `yield from` (`GET_ITER` only; a coroutine is rejected with CPython's
    /// `yield from` message unless the running code is an iterable coroutine).
    YieldFrom,
}

/// The immutable descriptor of one `CALL*` cache site.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CallSite {
    /// The `KwNames` constant naming the trailing values of a keyword call.
    pub kwnames: Option<ConstIdx>,
}

/// Per-kind inline-cache site descriptors; an instruction's site operand indexes its kind.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub struct Sites {
    /// Attribute sites (`LOAD_ATTR`, `STORE_ATTR`, `DELETE_ATTR`, `LOAD_METHOD`): their name.
    pub attr: Vec<NameIdx>,
    /// The attribute sites, ascending, whose `JS_SET_PROP` defines a class field
    /// (`CreateDataPropertyOrThrow`) instead of assigning: a member of the receiver's class
    /// that would intercept the assignment (an accessor, a read-only value) is shadowed.
    pub fields: Vec<u32>,
    /// Global sites (`LOAD_GLOBAL`, `STORE_GLOBAL`, `DELETE_GLOBAL`, `LOAD_BUILD_CLASS`): their name.
    pub global: Vec<NameIdx>,
    /// Call sites.
    pub call: Vec<CallSite>,
    /// Number of subscript sites.
    pub item: u32,
    /// Iterator sites: what each one iterates for.
    pub iter: Vec<IterSite>,
}

/// One entry of the exception table: a protected run of instructions and its handler.
///
/// Entries are sorted by `start` and never overlap: nested `try` regions are flattened so
/// each instruction maps to its innermost handler.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ExceptionEntry {
    /// PC of the first protected instruction.
    pub start: u32,
    /// PC one past the last protected word.
    pub end: u32,
    /// PC of the handler.
    pub target: u32,
    /// Register that receives the exception when the handler is entered.
    pub exc_dst: u32,
}

/// Source range of an instruction (PEP 657): 1-based lines, 0-based UTF-8 byte columns.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Location {
    /// First line.
    pub line: u32,
    /// Last line.
    pub end_line: u32,
    /// Column of the first byte.
    pub col: u32,
    /// Column one past the last byte.
    pub end_col: u32,
}

impl Location {
    /// No source position (line 0), for compiler-generated instructions.
    pub const NONE: Self = Self {
        line: 0,
        end_line: 0,
        col: 0,
        end_col: 0,
    };

    /// A module's prologue: line 0, which CPython gives a module's `RESUME` (its position is
    /// `(0, 1, 0, 0)`), unlike [`Location::NONE`].
    pub const MODULE_PROLOGUE: Self = Self {
        line: 0,
        end_line: 1,
        col: 0,
        end_col: 0,
    };

    /// A whole-line position on `line`.
    pub const fn line(line: u32) -> Self {
        Self {
            line,
            end_line: line,
            col: 0,
            end_col: 0,
        }
    }
}

/// A run of the position table: instructions from `pc` up to the next entry share `location`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PositionEntry {
    /// PC of the first instruction of the run.
    pub pc: u32,
    /// Their source range.
    pub location: Location,
}

/// A Python local represented by consecutive fixed component slots instead of a tuple.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualTuple {
    /// The named local's unbound slot.
    pub slot: u32,
    /// The first hidden component slot.
    pub first: u32,
    /// The tuple's arity.
    pub len: u32,
}

/// A membership test in a small display lowered to a compare chain (codegen.md §2.2.3).
///
/// The items are staged before `start`; `[start, end)` holds the identity and equality
/// checks and, in a value context, the loads of the result. `dis` presents the region as the
/// `BUILD_TUPLE` and `CONTAINS_OP` (and, in a condition, the conditional jump) CPython compiles
/// the test to (ADR 0230); execution never reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MembershipRegion {
    /// PC of the chain's first instruction.
    pub start: u32,
    /// PC after the region.
    pub end: u32,
    /// Display items, one to eight.
    pub items: u32,
    /// `not in` (`CONTAINS_OP 1`) rather than `in`.
    pub negated: bool,
    /// The conditional jump of a test compiled as a condition; `None` in a value context.
    pub jump: Option<MembershipJump>,
}

/// The jump CPython compiles after `CONTAINS_OP` when the test is a condition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MembershipJump {
    /// `POP_JUMP_IF_TRUE` rather than `POP_JUMP_IF_FALSE`: taken when `CONTAINS_OP` is true.
    pub if_true: bool,
    /// PC the jump goes to.
    pub target: u32,
}

impl MembershipRegion {
    /// Most display items a region has.
    pub const MAX_ITEMS: u32 = 8;
    const NEGATED: u32 = 1 << 8;
    const CONDITION: u32 = 1 << 9;
    const IF_TRUE: u32 = 1 << 10;
    const ITEMS: u32 = 0xff;

    /// The four words both wire formats store: start, end, jump target (0 without a jump),
    /// and the item count with the `not in`, condition and jump-sense bits.
    pub const fn to_words(self) -> [u32; 4] {
        let mut shape = self.items & Self::ITEMS;
        if self.negated {
            shape |= Self::NEGATED;
        }
        let target = match self.jump {
            Some(jump) => {
                shape |= Self::CONDITION;
                if jump.if_true {
                    shape |= Self::IF_TRUE;
                }
                jump.target
            }
            None => 0,
        };
        [self.start, self.end, target, shape]
    }

    /// Inverse of [`Self::to_words`]; bits it does not write are ignored.
    pub const fn from_words([start, end, target, shape]: [u32; 4]) -> Self {
        Self {
            start,
            end,
            items: shape & Self::ITEMS,
            negated: shape & Self::NEGATED != 0,
            jump: if shape & Self::CONDITION != 0 {
                Some(MembershipJump {
                    if_true: shape & Self::IF_TRUE != 0,
                    target,
                })
            } else {
                None
            },
        }
    }
}

/// Everything the runtime needs to build one `Code` object.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CodeUnit {
    /// `co_name`.
    pub name: Box<str>,
    /// `co_qualname`.
    pub qualname: Box<str>,
    /// `co_filename`.
    pub filename: Box<str>,
    /// `co_firstlineno`.
    pub first_line: u32,
    /// `co_flags`.
    pub flags: CodeFlags,
    /// Positional parameters, positional-only included (`co_argcount`).
    pub argcount: u32,
    /// Positional-only parameters (`co_posonlyargcount`).
    pub posonly: u32,
    /// Keyword-only parameters (`co_kwonlyargcount`).
    pub kwonly: u32,
    /// Fixed frame slots: the generator slot, locals, cells and hidden slots.
    ///
    /// Temporaries start here.
    pub nlocals: u32,
    /// Frame slots the code touches; the frame's `top` is `BASE + framesize`.
    pub framesize: u32,
    /// Canonical instruction words; the first instruction is `ENTER`.
    pub code: Vec<Ins>,
    /// The constant pool `K`.
    pub consts: Vec<Constant>,
    /// Nested code units, referenced by `Constant::Code`.
    pub children: Vec<Self>,
    /// Interned identifiers: attribute, global and namespace names, keyword names, local names.
    pub names: Vec<Box<str>>,
    /// Name of every fixed slot `0 .. nlocals`, for error messages and frame introspection.
    pub slot_names: Vec<NameIdx>,
    /// Tuple locals reconstructed from hidden components, in named slot order.
    pub virtual_tuples: Vec<VirtualTuple>,
    /// Lowered membership tests in small displays, ascending by PC (codegen.md §2.2.3).
    pub membership: Vec<MembershipRegion>,
    /// Cell and free-variable descriptors.
    ///
    /// `Slot` cells first, then `Closure` cells in closure order.
    pub cells: Vec<CellDesc>,
    /// Inline-cache site descriptors.
    pub sites: Sites,
    /// The exception table.
    pub exceptions: Vec<ExceptionEntry>,
    /// The position table, one entry per run of equal locations.
    pub positions: Vec<PositionEntry>,
    /// Loop-header PCs, ascending: the targets of backward jumps.
    pub loops: Vec<u32>,
    /// The docstring constant a function's `__doc__` is set from.
    pub docstring: Option<ConstIdx>,
    /// The live-top table (codegen.md §1.3): one entry per code word, the number of leading
    /// frame registers that may hold a live value while the instruction containing that word
    /// executes. Empty in emitted units; the VM computes it on demand.
    pub live_tops: Vec<u16>,
}

/// Static branch likelihood hint attached to a conditional branch instruction.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
#[repr(u8)]
pub enum BranchHint {
    /// No static bias.
    #[default]
    Neutral = 0,
    /// The branch to its jump target is expected to be taken on the hot path.
    Likely = 1,
    /// The branch to its jump target is expected to be skipped (fall-through is hot).
    Unlikely = 2,
}

impl BranchHint {
    /// Flips `Likely` <-> `Unlikely` when a branch's sense is inverted.
    #[inline]
    pub const fn inverted(self) -> Self {
        match self {
            Self::Neutral => Self::Neutral,
            Self::Likely => Self::Unlikely,
            Self::Unlikely => Self::Likely,
        }
    }

    /// Decodes a packed hint byte (`1` = `Likely`, `2` = `Unlikely`, else `Neutral`).
    #[inline]
    pub const fn from_u8(byte: u8) -> Self {
        match byte {
            1 => Self::Likely,
            2 => Self::Unlikely,
            _ => Self::Neutral,
        }
    }
}

/// Looks up `pc` inside a packed `BRANCH_HINTS` byte table (5-byte `(le_u32, u8)` entries,
/// sorted by `pc`).
pub fn lookup_branch_hint(table: &[u8], pc: u32) -> BranchHint {
    let entries = table.len() / 5;
    let mut lo = 0usize;
    let mut hi = entries;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let off = mid * 5;
        let entry_pc = u32::from_le_bytes([
            table[off],
            table[off + 1],
            table[off + 2],
            table[off + 3],
        ]);
        if entry_pc < pc {
            lo = mid + 1;
        } else if entry_pc > pc {
            hi = mid;
        } else {
            return BranchHint::from_u8(table[off + 4]);
        }
    }
    BranchHint::Neutral
}

impl CodeUnit {
    /// First slot of the parameters.
    ///
    /// Resumable code reserves slot 0 for the generator object (F8); module and class
    /// bodies reserve the next slot for the namespace mapping `LOAD_NAME` reads (slot 0, or
    /// slot 1 in a top-level-await module, which is a coroutine).
    pub const fn param_base(&self) -> u32 {
        self.flags.param_base()
    }

    /// Number of parameter slots, `*args` and `**kwargs` included.
    pub const fn param_count(&self) -> u32 {
        self.flags.param_count(self.argcount, self.kwonly)
    }

    /// The text of name `index`.
    pub fn name(&self, index: NameIdx) -> &str {
        &self.names[index.index()]
    }

    /// The free variables in closure order: the names a `MAKE_FUNCTION` must supply cells for.
    pub fn free_vars(&self) -> impl Iterator<Item = &str> + '_ {
        self.cells
            .iter()
            .filter(|cell| cell.source.closure_entry().is_some())
            .map(|cell| self.name(cell.name))
    }

    /// Returns the static [`BranchHint`] recorded for the branch at word offset `pc`, if any.
    pub fn branch_hint_at(&self, pc: u32) -> BranchHint {
        if !self.flags.contains(CodeFlags::BRANCH_HINTS) {
            return BranchHint::Neutral;
        }
        let offset = 1 + usize::from(self.flags.contains(CodeFlags::JS_FUNCTION_METADATA));
        let Some(index) = self.consts.len().checked_sub(offset) else {
            return BranchHint::Neutral;
        };
        let Constant::Bytes(table) = &self.consts[index] else {
            return BranchHint::Neutral;
        };
        lookup_branch_hint(table, pc)
    }
}

/// The largest frame a code unit may have: one slot per register the encoding can name.
///
/// Register operands are 16 bits wide with `WIDE` (`r0 ..= r65535`), so no instruction can
/// touch a slot beyond these; the compiler reports a larger frame as too many registers and
/// the verifier rejects it, so a corrupted unit cannot make the vm allocate a huge frame.
pub const MAX_FRAMESIZE: u32 = 0x1_0000;

/// The most positional, positional-only or keyword-only parameters a code unit declares:
/// the vm keeps those counts in 16 bits. The verifier rejects more.
pub const MAX_PARAMETERS: u32 = u16::MAX as u32;

/// An operand that does not fit its field even with `WIDE`: the code object is too large.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct LimitError {
    /// What overflowed, plural: `registers`, `constants`, ….
    pub what: &'static str,
}

impl fmt::Display for LimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "too many {} in one code object", self.what)
    }
}

#[cfg(test)]
mod tests {
    use super::{Int, IntLiteral};

    #[test]
    fn ints_are_canonical() {
        assert_eq!(Int::from_literal(IntLiteral::Small(5)), Int::Small(5));
        assert_eq!(Int::from_limbs(&[5, 0, 0]).negated(), Int::Small(-5));
        let two_to_63 = Int::from_limbs(&[0, 0x8000_0000]);
        assert_eq!(
            two_to_63,
            Int::Big {
                negative: false,
                magnitude: [0, 0x8000_0000].into()
            }
        );
        assert_eq!(Int::Small(i64::MIN).negated(), two_to_63);
        assert_eq!(two_to_63.negated(), Int::Small(i64::MIN));
        assert_eq!(
            Int::from_literal(IntLiteral::Small(u64::MAX)),
            Int::Big {
                negative: false,
                magnitude: [u32::MAX, u32::MAX].into()
            }
        );
        assert_eq!(Int::Small(7).negated().negated(), Int::Small(7));
    }
}
