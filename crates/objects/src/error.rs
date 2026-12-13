//! The error model: how Rust code raises, propagates and inspects Python exceptions.
//!
//! Inside this crate a fallible operation returns [`PyResult<T>`]. Its error, [`Raised`], is
//! a zero-sized token meaning "an exception is pending on the runtime"; `?` propagates it.
//! Only [`Rt::raise`] and friends create a `Raised`, so an `Err` always has an exception
//! behind it.
//!
//! **Pending exception.** It lives in `rt.th.exc`, the [`abi::Thread`] field the unwinder and
//! the collector read. Rust code raises *lazily*: `th.exc` holds the exception **class** and
//! the runtime keeps its constructor argument ([`ErrArg`]) on the side. Raising therefore
//! never allocates (so `MemoryError` can always be raised) and does not depend on how
//! exception objects are built. [`Rt::exception_value`] materialises the instance on demand
//! through `exceptions::materialize`; the unwinder calls it before an `except` clause
//! or a traceback sees the exception. Python code only ever stores instances there, so
//! `th.exc` holds a class exactly when a lazy exception is pending.
//!
//! **Misses are not exceptions.** Lookups that may legitimately find nothing (dict probes,
//! `getattr` with a default, builtin iterators running out) return
//! `PyResult<Option<Value>>`: `Ok(None)` is the internal `Missing` result and no
//! exception object is created.
//!
//! **The C boundary.** `vm` slow paths return raw words: [`to_abi`], [`lookup_to_abi`] and
//! [`unit_to_abi`] turn results into `Value::ERR` / `Value::MISSING` words, and
//! [`Rt::from_abi`] turns a word back into a result.

use core::fmt;
use core::hint::cold_path;
use core::mem;

use abi::{ObjKind, Value};

use crate::exceptions;
use crate::layout::{Gc, object_of};
use crate::mro;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::typeobj::Type;

/// Proof that an exception is pending on the runtime; the error type of [`PyResult`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use = "an exception is pending; propagate it or clear it"]
pub struct Raised(());

/// Result of an operation that can raise a Python exception.
pub type PyResult<T> = Result<T, Raised>;

/// The constructor argument of a lazily raised exception.
///
/// Materialisation calls the exception class with: nothing (`Empty`), one `str`
/// (`Static`, `Text`), one object (`Value`), or the items of a tuple (`Args`).
#[derive(Debug, Default)]
pub enum ErrArg {
    /// No arguments: `MemoryError()`.
    #[default]
    Empty,
    /// A message known at compile time.
    Static(&'static str),
    /// A formatted message.
    Text(Box<str>),
    /// A single object argument: `KeyError(key)`, `StopIteration(value)`.
    Value(Value),
    /// A tuple whose items are the arguments: `UnicodeDecodeError(enc, obj, start, end, why)`.
    Args(Value),
}

impl ErrArg {
    /// The object this argument keeps alive, if any; reported as a GC root while pending.
    pub const fn value(&self) -> Option<Value> {
        match *self {
            Self::Value(value) | Self::Args(value) => Some(value),
            Self::Empty | Self::Static(_) | Self::Text(_) => None,
        }
    }
}

impl From<&'static str> for ErrArg {
    fn from(text: &'static str) -> Self {
        Self::Static(text)
    }
}

impl From<String> for ErrArg {
    fn from(text: String) -> Self {
        Self::Text(text.into_boxed_str())
    }
}

impl From<fmt::Arguments<'_>> for ErrArg {
    /// Formats the message; a `format_args!` without placeholders stays static.
    fn from(args: fmt::Arguments<'_>) -> Self {
        match args.as_str() {
            Some(text) => Self::Static(text),
            None => Self::Text(args.to_string().into_boxed_str()),
        }
    }
}

impl From<Value> for ErrArg {
    fn from(value: Value) -> Self {
        Self::Value(value)
    }
}

macro_rules! exceptions {
    ($($exc:ident,)*) => {
        /// The builtin exception classes, by identity. Every variant names the
        /// [`BuiltinType`] of the same name; `_IncompleteInputError` is
        /// [`Exc::IncompleteInputError`].
        #[repr(u8)]
        #[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
        pub enum Exc {
            $(
                #[doc = concat!("`", stringify!($exc), "`")]
                $exc,
            )*
        }

        impl Exc {
            /// Every builtin exception class.
            pub const ALL: &'static [Self] = &[$(Self::$exc,)*];

            /// The builtin type of this exception class.
            #[inline]
            pub const fn builtin(self) -> BuiltinType {
                match self {
                    $(Self::$exc => BuiltinType::$exc,)*
                }
            }
        }
    };
}

exceptions! {
    BaseException,
    BaseExceptionGroup,
    Exception,
    GeneratorExit,
    KeyboardInterrupt,
    SystemExit,
    ArithmeticError,
    AssertionError,
    AttributeError,
    BufferError,
    EOFError,
    ImportError,
    LookupError,
    MemoryError,
    NameError,
    OSError,
    ReferenceError,
    RuntimeError,
    StopAsyncIteration,
    StopIteration,
    SyntaxError,
    SystemError,
    TypeError,
    ValueError,
    Warning,
    FloatingPointError,
    OverflowError,
    ZeroDivisionError,
    BytesWarning,
    DeprecationWarning,
    EncodingWarning,
    FutureWarning,
    ImportWarning,
    PendingDeprecationWarning,
    ResourceWarning,
    RuntimeWarning,
    SyntaxWarning,
    UnicodeWarning,
    UserWarning,
    BlockingIOError,
    ChildProcessError,
    ConnectionError,
    FileExistsError,
    FileNotFoundError,
    InterruptedError,
    IsADirectoryError,
    NotADirectoryError,
    PermissionError,
    ProcessLookupError,
    TimeoutError,
    IndentationError,
    IncompleteInputError,
    IndexError,
    KeyError,
    ImportCycleError,
    ModuleNotFoundError,
    NotImplementedError,
    PythonFinalizationError,
    RecursionError,
    UnboundLocalError,
    UnicodeError,
    BrokenPipeError,
    ConnectionAbortedError,
    ConnectionRefusedError,
    ConnectionResetError,
    TabError,
    UnicodeDecodeError,
    UnicodeEncodeError,
    UnicodeTranslateError,
    ExceptionGroup,
}

/// A result as a slow-path return word: the value, or `Value::ERR`.
#[inline]
pub const fn to_abi(result: PyResult<Value>) -> u64 {
    match result {
        Ok(value) => value.to_bits(),
        Err(Raised(())) => Value::ERR.to_bits(),
    }
}

/// A lookup result as a return word: the value, `Value::MISSING` for a miss, or `Value::ERR`.
#[inline]
pub const fn lookup_to_abi(result: PyResult<Option<Value>>) -> u64 {
    match result {
        Ok(Some(value)) => value.to_bits(),
        Ok(None) => Value::MISSING.to_bits(),
        Err(Raised(())) => {
            cold_path();
            Value::ERR.to_bits()
        }
    }
}

/// A statement-like result as a return word: `None` on success, or `Value::ERR`.
#[inline]
pub const fn unit_to_abi(result: PyResult<()>) -> u64 {
    if result.is_ok() {
        Value::NONE.to_bits()
    } else {
        cold_path();
        Value::ERR.to_bits()
    }
}

impl Rt {
    /// Raises the builtin exception `exc` with `arg`; returns the token to propagate.
    ///
    /// `return Err(rt.raise(Exc::TypeError, format_args!("… {} …", rt.type_name(v))))`
    #[cold]
    pub fn raise(&mut self, exc: Exc, arg: impl Into<ErrArg>) -> Raised {
        let class = self.ty(exc.builtin());
        self.raise_class(class, arg)
    }

    /// Raises an instance of any exception class, built lazily from `arg`.
    #[cold]
    pub fn raise_class(&mut self, class: Gc<Type>, arg: impl Into<ErrArg>) -> Raised {
        self.local.pending_arg = arg.into();
        self.local.last_annotated = Value::NONE;
        self.th.exc = class.value(self);
        Raised(())
    }

    /// Makes the exception instance `exc` pending (the `raise` statement, re-raising).
    #[cold]
    pub fn raise_value(&mut self, exc: Value) -> Raised {
        debug_assert!(
            exc.is_heap(),
            "only exception instances are raised as values"
        );
        self.local.pending_arg = ErrArg::Empty;
        if self.local.last_annotated != exc {
            self.local.last_annotated = Value::NONE;
        }
        self.th.exc = exc;
        Raised(())
    }

    /// The token for an exception some other code already made pending, such as a Python
    /// function run through the call hook.
    #[inline]
    pub const fn raised(&self) -> Raised {
        debug_assert!(self.is_pending(), "Raised without a pending exception");
        Raised(())
    }

    /// Turns a slow-path return word back into a result.
    #[inline]
    pub const fn from_abi(&self, bits: u64) -> PyResult<Value> {
        let value = Value::from_bits(bits);
        if value.is_err() {
            Err(self.raised())
        } else {
            Ok(value)
        }
    }

    /// True while an exception is pending.
    #[inline]
    pub const fn is_pending(&self) -> bool {
        !self.th.exc.is_none()
    }

    /// The pending exception's class without materialising it; `None` if nothing is pending.
    pub fn exception_class(&self) -> Option<Gc<Type>> {
        let exc = self.th.exc;
        if exc.is_none() {
            return None;
        }
        Some(self.lazy_class().unwrap_or_else(|| self.type_of(exc)))
    }

    /// The constructor argument of a lazily raised pending exception (`ErrArg::Empty` when
    /// nothing lazy is pending); for diagnostics and tests.
    #[inline]
    pub const fn pending_arg(&self) -> &ErrArg {
        &self.local.pending_arg
    }

    /// True if the pending exception is an instance of `exc` (or a subclass).
    pub fn pending_matches(&self, exc: Exc) -> bool {
        self.exception_class()
            .is_some_and(|class| mro::is_subtype(class, self.ty(exc.builtin())))
    }

    /// Clears the pending exception if it is an instance of `exc` and returns true; leaves
    /// any other exception pending and returns false.
    ///
    /// `Err(_) if rt.catch(Exc::AttributeError) => Ok(default)` implements `getattr(o, n, d)`.
    pub fn catch(&mut self, exc: Exc) -> bool {
        let matched = self.pending_matches(exc);
        if matched {
            self.clear_exception();
        }
        matched
    }

    /// Drops the pending exception, if any.
    #[inline]
    pub fn clear_exception(&mut self) {
        self.th.exc = Value::NONE;
        self.local.pending_arg = ErrArg::Empty;
        self.local.last_annotated = Value::NONE;
    }

    /// The exception the unwinder last chained, or `None`.
    #[inline]
    pub const fn last_annotated(&self) -> Value {
        self.local.last_annotated
    }

    /// Records the exception the unwinder chained, or `None` once a handler took it.
    #[inline]
    pub const fn set_last_annotated(&mut self, exception: Value) {
        self.local.last_annotated = exception;
    }

    /// The pending exception instance, materialising a lazy one in place; it stays pending.
    ///
    /// If building the instance raises, that exception replaces the original, as in CPython.
    /// Returns `Value::NONE` when nothing is pending.
    #[inline]
    pub fn exception_value(&mut self) -> Value {
        if self.lazy_class().is_some() {
            self.materialize_pending();
        }
        self.th.exc
    }

    /// [`Self::exception_value`] for a lazily raised exception: builds the instance (again,
    /// while building it raises lazily).
    #[inline(never)]
    fn materialize_pending(&mut self) {
        while let Some(class) = self.lazy_class() {
            let arg = mem::take(&mut self.local.pending_arg);
            self.th.exc = Value::NONE;
            if let Ok(instance) = exceptions::materialize(self, class, arg) {
                self.th.exc = instance;
            } else {
                cold_path();
            }
        }
    }

    /// Takes the pending exception instance out of the runtime, leaving nothing pending.
    pub fn take_exception(&mut self) -> Value {
        let exc = self.exception_value();
        self.th.exc = Value::NONE;
        exc
    }

    /// The class of a lazily raised exception, if the pending exception is lazy.
    #[inline]
    fn lazy_class(&self) -> Option<Gc<Type>> {
        let object = object_of(self.th.exc)?;
        // SAFETY: `th.exc` is a GC root, so the object is live and its header initialised.
        let family = unsafe { object.as_ref() }.kind();
        // SAFETY: the object's family is `Type`, so it is a `Type`.
        (family == ObjKind::Type).then(|| unsafe { Gc::from_header(object) })
    }
}
