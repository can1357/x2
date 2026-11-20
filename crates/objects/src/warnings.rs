//! Warnings issued from this crate.
//!
//! [`Rt::warn`] hands a warning to the hook `builtins` installs ([`Rt::set_warning_hook`]),
//! which forwards it to the `warnings` machinery (filters, `-W`, `showwarning`). A warning the
//! filters turn into an error comes back as `Err`, with that exception pending, and callers
//! propagate it with `?`. Without a hook, warnings are dropped.
//!
//! The helpers below issue the warnings CPython 3.14.6 issues from code that lives in this
//! crate, with CPython's exact category and text. Every one uses stack level 1: the warning
//! is attributed to the Python frame that triggered the operation. Each helper checks its own
//! condition (including the `-b` switch for `BytesWarning`), so a call site is one line.

use abi::Value;

use crate::compare::RichOp;
use crate::error::{Exc, PyResult};
use crate::layout::Gc;
use crate::registry::BuiltinType;
use crate::runtime::Rt;
use crate::typeobj::{Type, TypeFlags};
use crate::typeops;

/// Issues a warning: `(category, message, stacklevel)`. `category` is a `Warning` subclass
/// (a type object); stack level 1 is the Python frame that triggered the warning.
///
/// Returns `Err` with the exception pending when the filters turn the warning into an error, and
/// `Ok` with nothing pending otherwise.
pub type WarningHook = fn(&mut Rt, Value, &str, usize) -> PyResult<()>;

/// The stack level of every warning this crate issues: the calling Python frame.
const CALLER: usize = 1;

impl Rt {
    /// Installs the warning hook (`builtins`, at startup).
    pub const fn set_warning_hook(&mut self, hook: WarningHook) {
        self.shared.get_mut().warning_hook = Some(hook);
    }

    /// Issues a warning of the builtin category `category`; see [`WarningHook`]. Without a
    /// hook, does nothing. May run Python code.
    pub fn warn(&mut self, category: Exc, message: &str, stacklevel: usize) -> PyResult<()> {
        let category = self.ty(category.builtin());
        self.warn_class(category, message, stacklevel)
    }

    /// Issues a warning of any category (a `Warning` subclass); see [`Rt::warn`].
    pub fn warn_class(
        &mut self,
        category: Gc<Type>,
        message: &str,
        stacklevel: usize,
    ) -> PyResult<()> {
        let Some(hook) = self.shared.get_mut().warning_hook else {
            return Ok(());
        };
        let category = category.value(self);
        hook(self, category, message, stacklevel)
    }

    /// Sets the `-b` level (`sys.flags.bytes_warning`): 0 off, 1 for `-b`, 2 for `-bb`. The
    /// runtime issues `BytesWarning`s when it is nonzero; whether they become errors is the
    /// filters' business (`builtins` adds `error::BytesWarning` for `-bb`).
    pub const fn set_bytes_warning(&mut self, level: u8) {
        self.shared.get_mut().bytes_warning = level;
    }

    /// The `-b` level; see [`Rt::set_bytes_warning`].
    pub const fn bytes_warning(&self) -> u8 {
        self.shared.get().bytes_warning
    }
}

/// `~b` on a `bool` (operator, `operator.invert` and `bool.__invert__`).
pub fn bool_invert(rt: &mut Rt) -> PyResult<()> {
    rt.warn(
        Exc::DeprecationWarning,
        "Bitwise inversion '~' on bool is deprecated and will be removed in Python 3.16. \
         This returns the bitwise inversion of the underlying int object and is usually not \
         what you expect from negating a bool. Use the 'not' operator for boolean negation \
         or ~int(x) if you really want the bitwise inversion of the underlying int.",
        CALLER,
    )
}

/// After `receiver.dunder()` (`"__index__"` or `"__int__"`) returned an int: warns when
/// `result` is a strict subclass of `int` (including `bool`) rather than an exact `int`.
pub fn int_subclass_result(
    rt: &mut Rt,
    receiver: Value,
    dunder: &str,
    result: Value,
) -> PyResult<()> {
    if result.is_int() || result.is_bigint() {
        return Ok(());
    }
    subclass_result(rt, receiver, dunder, ("an int", "int"), result)
}

/// After `receiver.__float__()` returned a float: warns when `result` is a strict subclass
/// of `float`.
pub fn float_subclass_result(rt: &mut Rt, receiver: Value, result: Value) -> PyResult<()> {
    if result.is_float() {
        return Ok(());
    }
    subclass_result(rt, receiver, "__float__", ("a float", "float"), result)
}

/// After `receiver.__complex__()` returned a complex: warns when `result` is a strict
/// subclass of `complex`.
pub fn complex_subclass_result(rt: &mut Rt, receiver: Value, result: Value) -> PyResult<()> {
    if rt.is_exact(result, BuiltinType::Complex) {
        return Ok(());
    }
    subclass_result(
        rt,
        receiver,
        "__complex__",
        ("a complex", "complex"),
        result,
    )
}

/// The `DeprecationWarning` for a strict-subclass result of a conversion dunder (CPython
/// 3.15's wording, with the receiver's fully qualified type).
fn subclass_result(
    rt: &mut Rt,
    receiver: Value,
    dunder: &str,
    (kind, base): (&str, &str),
    result: Value,
) -> PyResult<()> {
    let ty = rt.type_of(receiver);
    let owner = typeops::fully_qualified_name(rt, ty)?;
    let message = format!(
        "{owner}.{dunder}() must return {kind}, not {}.  The ability to return an instance of \
         a strict subclass of {base} is deprecated, and may be removed in a future version of \
         Python.",
        rt.type_name(result)
    );
    rt.warn(Exc::DeprecationWarning, &message, CALLER)
}

/// `complex(real, imag)` (the two-argument or keyword form) given a complex number (an
/// instance or an object with `__complex__`) as `parameter` (`"real"` or `"imag"`).
pub fn complex_argument(rt: &mut Rt, parameter: &str, argument: Value) -> PyResult<()> {
    let message = format!(
        "complex() argument '{parameter}' must be a real number, not {}",
        rt.type_name(argument)
    );
    rt.warn(Exc::DeprecationWarning, &message, CALLER)
}

/// `str()` of a `bytes` or `bytearray` instance under `-b`.
pub fn bytes_str(rt: &mut Rt, receiver: Value) -> PyResult<()> {
    if rt.bytes_warning() == 0 {
        return Ok(());
    }
    let message = if rt.has_type_flags(receiver, TypeFlags::BYTEARRAY_SUBCLASS) {
        "str() on a bytearray instance"
    } else {
        "str() on a bytes instance"
    };
    rt.warn(Exc::BytesWarning, message, CALLER)
}

/// `receiver == other` / `!=` with a `bytes` or `bytearray` receiver under `-b`: warns when
/// `other` is a `str` (or, for `bytes`, an `int`). Other operators and operands are silent.
pub fn bytes_comparison(rt: &mut Rt, receiver: Value, other: Value, op: RichOp) -> PyResult<()> {
    if rt.bytes_warning() == 0 || !matches!(op, RichOp::Eq | RichOp::Ne) {
        return Ok(());
    }
    let is_bytearray = rt.has_type_flags(receiver, TypeFlags::BYTEARRAY_SUBCLASS);
    let message = if rt.has_type_flags(other, TypeFlags::STR_SUBCLASS) {
        if is_bytearray {
            "Comparison between bytearray and string"
        } else {
            "Comparison between bytes and string"
        }
    } else if !is_bytearray && rt.has_type_flags(other, TypeFlags::INT_SUBCLASS) {
        "Comparison between bytes and int"
    } else {
        return Ok(());
    };
    rt.warn(Exc::BytesWarning, message, CALLER)
}

/// The first invalid escape the `unicode_escape` decoder met, once decoding succeeded.
///
/// `escape` is the input from the backslash on: an octal escape above `\377` is an "invalid
/// octal escape sequence"; anything else an "invalid escape sequence". The message is built
/// before the hook runs, so `escape` may point into a buffer Python code can resize.
pub fn invalid_escape(rt: &mut Rt, escape: &[u8]) -> PyResult<()> {
    let body = escape.get(1..).unwrap_or_default();
    let octal = body
        .iter()
        .take(3)
        .take_while(|byte| matches!(byte, b'0'..=b'7'))
        .count();
    let message = if octal > 0 {
        let digits: String = body[..octal].iter().map(|&byte| char::from(byte)).collect();
        format!(
            "\"\\{digits}\" is an invalid octal escape sequence. Such sequences will not work \
             in the future. "
        )
    } else {
        let shown = body.first().map_or('\\', |&byte| char::from(byte));
        format!(
            "\"\\{shown}\" is an invalid escape sequence. Such sequences will not work in the \
             future. "
        )
    };
    rt.warn(Exc::DeprecationWarning, &message, CALLER)
}
