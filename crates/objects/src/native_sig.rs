//! Typed native entry points that compiled code calls directly (ADR 0184).
//!
//! A [`MethodDef`](crate::MethodDef) whose [`sig`](crate::MethodDef::sig) is set offers, beside
//! its boxed body, an `extern "C"` entry over unboxed machine values. The trace recorder and
//! the baseline tier call that entry instead of stepping the interpreter's `CALL` (`CALLG`):
//! no frame write-back, no dispatch, arguments and result in registers. The interpreter keeps
//! calling the boxed body; both must give the same result and effects for every argument the
//! JIT passes to the typed entry.
//!
//! The JIT only takes the typed path when it can prove each argument already has the declared
//! kind (an immediate int in range, a float, a boolean, …); every coercion that could run user
//! code or differs by input stays in the boxed body. `bun:ffi` symbols are the first users:
//! their declared C signature is the sig, and the entry is the C symbol itself.
//!
//! ```ignore
//! extern "C" fn imul(a: i32, b: i32) -> i32 { a.wrapping_mul(b) }
//! static IMUL: NativeSig = NativeSig {
//!     entry: imul as *const (),
//!     thread: false,
//!     args: &[SigArg::I32, SigArg::I32],
//!     ret: SigRet::I32,
//!     effects: SigEffects::PURE,
//! };
//! MethodDef::static_method("imul", NativeFn::JsTwoArgs(imul_boxed)).with_sig(&IMUL)
//! ```

/// How the typed entry receives one argument.
///
/// Integer kinds arrive sign- or zero-extended to 64 bits in an integer register (callers
/// extend; Apple's arm64 ABI requires it and it is harmless elsewhere). Floating kinds use the
/// platform's floating-point argument registers.
///
/// Compiled code passes a value through the typed entry only when it is, without coercion:
/// - `Bool`: an exact boolean;
/// - an integer kind or `Ptr` (as `U64`): a number (immediate int, or float) whose value is an
///   integer inside the kind's range;
/// - `F64`: any number (an int converts exactly); `F32`: any number, rounded to nearest as C's
///   `(float)` conversion does;
/// - `Value`: anything.
///
/// Any other value takes the boxed body, which must produce what the typed entry would have
/// for the accepted values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigArg {
    /// The boxed `Value` word, unchanged.
    Value,
    /// 0 or 1, as a C `bool`.
    Bool,
    /// Signed 8-bit integer.
    I8,
    /// Signed 16-bit integer.
    I16,
    /// Signed 32-bit integer.
    I32,
    /// Signed 64-bit integer.
    I64,
    /// Unsigned 8-bit integer.
    U8,
    /// Unsigned 16-bit integer.
    U16,
    /// Unsigned 32-bit integer.
    U32,
    /// Unsigned 64-bit integer.
    U64,
    /// IEEE single precision.
    F32,
    /// IEEE double precision.
    F64,
    /// A raw address.
    Ptr,
}

/// What the typed entry returns. Integer results are read at their declared width.
///
/// Compiled code boxes them as: `Void` → `undefined` in JS code (`None` in Python code);
/// `Bool` → a boolean; integer kinds and `Ptr` → a number (an immediate int when it fits,
/// otherwise the nearest float); `F32`/`F64` → a float; `Value` → itself. A boxed body whose
/// result differs from these rules (a `BigInt`, `null` for a zero pointer, a string) must
/// declare `Value` and box it itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigRet {
    /// No result (JS `undefined`).
    Void,
    /// A boxed `Value` word; `Value::ERR` with an exception pending when the effects include
    /// [`SigEffects::THROWS`].
    Value,
    /// 0 or 1.
    Bool,
    /// Signed 8-bit integer.
    I8,
    /// Signed 16-bit integer.
    I16,
    /// Signed 32-bit integer.
    I32,
    /// Signed 64-bit integer.
    I64,
    /// Unsigned 8-bit integer.
    U8,
    /// Unsigned 16-bit integer.
    U16,
    /// Unsigned 32-bit integer.
    U32,
    /// Unsigned 64-bit integer.
    U64,
    /// IEEE single precision.
    F32,
    /// IEEE double precision.
    F64,
    /// A raw address.
    Ptr,
}

/// What a typed entry may do besides computing its result from its arguments.
///
/// The JIT maps these to its call effects: none → a pure call it may share and hoist, `READS`
/// → a load-only call, `ALLOCATES` → a collection point, `WRITES`/`CALLBACKS` → a call after
/// which heap values and version guards are re-read. Undeclared effects are a soundness bug.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SigEffects(u8);

impl SigEffects {
    /// Depends only on its arguments; reads no mutable memory.
    pub const PURE: Self = Self(0);
    /// Reads heap or raw memory that compiled code may also write.
    pub const READS: Self = Self(1 << 0);
    /// Writes heap or raw memory.
    pub const WRITES: Self = Self(1 << 1);
    /// May allocate, and so collect.
    pub const ALLOCATES: Self = Self(1 << 2);
    /// May raise: the result is [`SigRet::Value`] and is `Value::ERR` on failure.
    pub const THROWS: Self = Self(1 << 3);
    /// May run JavaScript (a `bun:ffi` `JSCallback` called during the call): every other
    /// effect too, and the caller's published `pc` must be current.
    pub const CALLBACKS: Self = Self(1 << 4);
    /// May release the GIL (waiting for a native lock another thread holds, hashing a long
    /// buffer): other threads run Python meanwhile, so it counts as every effect but
    /// raising, and the caller's published `pc` must be current. The call itself runs no
    /// Python and raises no exception another thread left.
    pub const YIELDS: Self = Self(1 << 5);

    /// Both sets of effects.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether every effect in `other` is in `self`.
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether no effect is declared.
    #[must_use]
    pub const fn is_pure(self) -> bool {
        self.0 == 0
    }

    /// The raw bits.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }
}

/// A typed native entry: its address, C signature and effects.
///
/// Static builtins declare one as a `static`; `bun:ffi` leaks one per symbol, which lives as
/// long as the process (like the symbol's [`MethodDef`](crate::MethodDef)).
#[derive(Clone, Copy, Debug)]
pub struct NativeSig {
    /// Address of the `extern "C"` entry point (`f as *const ()`, which a `static` can hold).
    pub entry: *const (),
    /// Whether the first C argument is the running `*mut abi::Thread` (not listed in `args`).
    pub thread: bool,
    /// The arguments after the thread, if any: the call's positional window as the boxed body
    /// receives it. A method descriptor's receiver and a JS prototype method's `this` come
    /// first; a builtin function's bound `self` is never passed.
    pub args: &'static [SigArg],
    /// The result.
    pub ret: SigRet,
    /// What the call may do besides returning its result.
    pub effects: SigEffects,
}

// SAFETY: `entry` is the address of immutable code; nothing is reached through it except by
// calling it, which any thread may do.
unsafe impl Send for NativeSig {}
// SAFETY: as for `Send`: the struct is immutable plain data.
unsafe impl Sync for NativeSig {}

impl NativeSig {
    /// Whether a [`SigRet::Value`] result must be checked for `Value::ERR`.
    #[must_use]
    pub const fn throws(&self) -> bool {
        self.effects.contains(SigEffects::THROWS)
    }
}

/// A leaf declaration (`MethodDef::as_leaf`, ADR 0223): the boxed body runs no Python,
/// inspects no frame and keeps the GIL for every call whose positional arguments (after the
/// receiver) are of the kinds `args` lists, with at most `effects`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leaf {
    /// What the body may do besides computing its result; `CALLBACKS` when it may run
    /// Python ([`crate::MethodDef::as_leaf`]).
    pub effects: SigEffects,
    /// The kind of each positional argument for which the body is a leaf; a call passing
    /// more arguments than listed is no leaf call. Empty: any arguments.
    pub args: &'static [LeafArg],
}

/// The kind of value for which a leaf's body is a leaf at one argument position: compiled
/// code guards it and otherwise takes the generic call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafArg {
    /// Any value: the body converts nothing at this position.
    Any,
    /// An immediate `int` (not a `bool`) in `min..=max`: an integer conversion
    /// (`__index__`) runs no Python on it, and no range warning or error is issued.
    Int {
        /// The smallest value.
        min: i64,
        /// The largest value.
        max: i64,
    },
    /// An immediate `int` or a `float`: a float conversion runs no Python.
    Number,
    /// An exact `str`.
    Str,
    /// An exact `bytes` of at most `max_len` bytes: the buffer export runs no Python, and a
    /// body that releases the GIL for long input does not.
    Bytes {
        /// The longest length.
        max_len: u32,
    },
    /// An exact `str` or an exact `bytes` (the one recorded is guarded), of any length: the
    /// `a2b_*` functions' data.
    StrOrBytes,
}

impl LeafArg {
    /// An immediate `int` of any value.
    pub const INT: Self = Self::Int { min: i64::MIN, max: i64::MAX };

    /// Whether `value` is of this kind.
    pub fn accepts(self, rt: &crate::Rt, value: abi::Value) -> bool {
        use crate::{BuiltinType, Gc, string::Str};
        match self {
            Self::Any => true,
            Self::Int { min, max } => value.is_int() && (min..=max).contains(&value.as_int()),
            Self::Number => value.is_int() || value.is_float(),
            Self::Str => Gc::<Str>::exact(value).is_some(),
            Self::Bytes { max_len } => {
                rt.is_exact(value, BuiltinType::Bytes)
                    && crate::bytes::len(value).is_some_and(|len| len <= max_len as usize)
            }
            Self::StrOrBytes => Gc::<Str>::exact(value).is_some() || rt.is_exact(value, BuiltinType::Bytes),
        }
    }
}

impl Leaf {
    /// Whether a call with the positional arguments `args` (after the receiver) is a leaf
    /// call: no more of them than [`Self::args`] lists (any number when it is empty), each of
    /// its kind.
    pub fn accepts(&self, rt: &crate::Rt, args: &[abi::Value]) -> bool {
        self.args.is_empty()
            || (args.len() <= self.args.len()
                && args.iter().zip(self.args).all(|(&value, kind)| kind.accepts(rt, value)))
    }
}
