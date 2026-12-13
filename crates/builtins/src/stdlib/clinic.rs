//! Argument binding with CPython's Argument Clinic error messages, for native modules whose
//! signatures mix positional-only, positional-or-keyword and keyword-only parameters.

use abi::Value;
use objects::bytes::{self, Bytes};
use objects::string::{self, Str};
use objects::{BuiltinType, Exc, Gc, PyResult, Rt, int, number, tuple};

/// The bytes of a bytes-like argument (clinic's `Py_buffer`) for a body that runs with the
/// GIL held: an exact `bytes` lends its payload (immutable, nonmoving, its export cannot be
/// overridden, kept alive by the caller's argument); any other exporter is copied, so a
/// callback that mutates it cannot alias the slice.
pub enum ByteData {
    /// An exact `bytes`.
    Exact(Gc<Bytes>),
    /// A copy of another exporter's bytes.
    Copied(Vec<u8>),
    /// An ASCII `str` with one-byte storage, read in place (the `a2b_*` functions).
    Text(Gc<Str>),
}

impl ByteData {
    /// The bytes of `value`: borrowed from an exact `bytes`, otherwise `copy(rt, value)`
    /// (which raises the caller's conversion errors).
    pub fn new(
        rt: &mut Rt,
        value: Value,
        copy: impl FnOnce(&mut Rt, Value) -> PyResult<Vec<u8>>,
    ) -> PyResult<Self> {
        if rt.is_exact(value, BuiltinType::Bytes)
            && let Some(data) = Gc::<Bytes>::downcast(value)
        {
            return Ok(Self::Exact(data));
        }
        copy(rt, value).map(Self::Copied)
    }
}

/// No bytes: an omitted optional buffer argument (an empty copy allocates nothing).
impl Default for ByteData {
    fn default() -> Self {
        Self::Copied(Vec::new())
    }
}

impl core::ops::Deref for ByteData {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            Self::Exact(data) => bytes::as_bytes(data),
            Self::Copied(data) => data,
            Self::Text(text) => string::narrow_units(text).expect("a one-byte str"),
        }
    }
}

/// A clinic signature: `params[..positional_only]` are positional-only,
/// `params[positional_only..positional]` positional-or-keyword, the rest keyword-only; the
/// first `required` are required.
pub struct Signature {
    /// The function name in messages (`crc32`).
    pub name: &'static str,
    /// The qualified name used by `takes no keyword arguments` (`binascii.crc32`).
    pub qualified: &'static str,
    /// Parameter names, in order.
    pub params: &'static [&'static str],
    /// Number of positional-only parameters.
    pub positional_only: usize,
    /// Number of parameters that may be passed by position.
    pub positional: usize,
    /// Number of leading required parameters.
    pub required: usize,
}

const fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// Match Python string contents directly. In particular, an ASCII keyword and an
/// ASCII parameter already have the same byte representation; no UTF-8 copy is needed.
fn keyword_slot(params: &[&str], keyword: Value) -> Option<usize> {
    let text = Gc::<Str>::downcast(keyword)?;
    if string::is_ascii(text)
        && let Some(bytes) = string::narrow_units(&text)
    {
        return params.iter().position(|name| name.as_bytes() == bytes);
    }
    params
        .iter()
        .position(|name| string::code_points(text).eq(name.chars().map(u32::from)))
}

/// Binds `args` (positional values then keyword values) and `names` (the keyword-name tuple
/// or `None`) to `signature`; absent parameters are `Value::MISSING`.
pub fn bind<const N: usize>(
    rt: &mut Rt,
    signature: &Signature,
    args: &[Value],
    names: Value,
) -> PyResult<[Value; N]> {
    debug_assert_eq!(signature.params.len(), N, "signature arity");
    let names = Gc::<tuple::Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    let name = signature.name;
    if signature.positional_only == N {
        if keywords > 0 {
            return Err(rt.raise(
                Exc::TypeError,
                format!("{}() takes no keyword arguments", signature.qualified),
            ));
        }
        if positional < signature.required || positional > signature.positional {
            let message = if signature.required == signature.positional {
                format!(
                    "{name} expected {} argument{}, got {positional}",
                    signature.required,
                    plural(signature.required)
                )
            } else if positional < signature.required {
                format!(
                    "{name} expected at least {} argument{}, got {positional}",
                    signature.required,
                    plural(signature.required)
                )
            } else {
                format!(
                    "{name} expected at most {} argument{}, got {positional}",
                    signature.positional,
                    plural(signature.positional)
                )
            };
            return Err(rt.raise(Exc::TypeError, message));
        }
    }
    let keyword_only = signature.positional < N;
    if keyword_only
        && (positional > signature.positional
            || (positional < signature.required.min(signature.positional)
                && signature.positional_only >= signature.required.min(signature.positional)))
    {
        let quantity = if signature.required >= signature.positional {
            "exactly"
        } else {
            "at most"
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes {quantity} {} positional argument{} ({positional} given)",
                signature.positional,
                plural(signature.positional)
            ),
        ));
    }
    if !keyword_only && positional > signature.positional {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {} argument{} ({} given)",
                N,
                plural(N),
                args.len()
            ),
        ));
    }
    let mut values = Value::padded::<N>(&args[..positional]);
    for index in 0..keywords {
        let keyword = tuple::item(names.expect("keyword names"), index);
        let Some(relative) = keyword_slot(&signature.params[signature.positional_only..], keyword)
        else {
            let text =
                Gc::<Str>::downcast(keyword).map_or_else(String::new, |text| text.to_string());
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() got an unexpected keyword argument '{text}'"),
            ));
        };
        let slot = signature.positional_only + relative;
        if slot < positional {
            let text = signature.params[slot];
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {name}() given by name ('{text}') and position ({})",
                    slot + 1
                ),
            ));
        }
        values[slot] = args[positional + index];
    }
    for (index, value) in values.iter().enumerate().take(signature.required) {
        if value.is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    signature.params[index],
                    index + 1
                ),
            ));
        }
    }
    Ok(values)
}

/// A clinic `bool` parameter (`PyObject_IsTrue`), `default` when absent.
pub fn flag(rt: &mut Rt, value: Value, default: bool) -> PyResult<bool> {
    if value.is_missing() {
        Ok(default)
    } else {
        number::truthy(rt, value)
    }
}

/// A clinic `int` parameter (`__index__`, `OverflowError` outside C `int`), `default` when
/// absent.
pub fn c_int(rt: &mut Rt, value: Value, default: i32) -> PyResult<i32> {
    if value.is_missing() {
        return Ok(default);
    }
    let value = number::index(rt, value)?;
    objects::int::to_i64(value)
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

/// A clinic `ssize_t` parameter (`__index__`, `OverflowError` outside `isize`), `default`
/// when absent.
pub fn ssize(rt: &mut Rt, value: Value, default: isize) -> PyResult<isize> {
    if value.is_missing() {
        return Ok(default);
    }
    let value = number::index(rt, value)?;
    objects::int::to_i64(value)
        .and_then(|value| isize::try_from(value).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

/// A clinic `unsigned int` bitwise parameter (`I`), `default` when absent.
///
/// Any int is accepted and reduced modulo 2**32; a value outside both C `int` and
/// `unsigned int` first issues
/// `DeprecationWarning("integer value out of range")`.
pub fn u32_mask(rt: &mut Rt, value: Value, default: u32) -> PyResult<u32> {
    if value.is_missing() {
        return Ok(default);
    }
    let value = number::index(rt, value)?;
    let small = objects::int::to_i64(value);
    if !small.is_some_and(|small| (i64::from(i32::MIN)..=i64::from(u32::MAX)).contains(&small)) {
        rt.warn(Exc::DeprecationWarning, "integer value out of range", 1)?;
    }
    if let Some(small) = small {
        return Ok(small as u32);
    }
    Ok(objects::int::with_big(value, |integer| {
        let low = integer.iter_u32_digits().next().unwrap_or(0);
        if integer.sign() == num_bigint::Sign::Minus {
            low.wrapping_neg()
        } else {
            low
        }
    }))
}

/// The type name `_PyArg_BadArgument` reports: `None` for `None`, else the type's name.
pub(crate) fn argument_type(rt: &Rt, value: Value) -> String {
    if value.is_none() {
        "None".to_owned()
    } else {
        rt.type_name(value).to_string()
    }
}

/// A `SystemError` for a broken internal invariant (natives never panic).
pub(crate) fn internal(rt: &mut Rt, what: &str) -> objects::Raised {
    rt.raise(
        Exc::SystemError,
        format!("internal error in a native module: {what}"),
    )
}

/// Converts an argument like the `PyArg` `i` format (`int` via `__index__`).
pub(super) fn required_c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let integer = number::index(rt, value)?;
    let Some(number) = int::to_i64(integer) else {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        ));
    };
    i32::try_from(number).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            if number > 0 {
                "signed integer is greater than maximum"
            } else {
                "signed integer is less than minimum"
            },
        )
    })
}

/// Converts a non-negative integer no larger than `limit` (CPython's unsigned converters).
pub(super) fn bounded_unsigned(rt: &mut Rt, value: Value, limit: u64, target: &str) -> PyResult<u64> {
    let integer = number::index(rt, value)?;
    if int::is_negative(integer) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    int::to_i64(integer)
        .map(|number| number as u64)
        .filter(|&number| number <= limit)
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                format!("Python int too large for C {target}"),
            )
        })
}

/// Binds vectorcall arguments to `parameters`, as `PyArg_ParseTupleAndKeywords` does.
///
/// Missing optional parameters stay `Value::MISSING`.
pub(super) fn bind_keywords<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
) -> PyResult<[Value; N]> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let count = keywords.map_or(0, tuple::len);
    let positional = args.len() - count;
    if args.len() > N {
        let quantity = if required == N { "exactly" } else { "at most" };
        let plural = if N == 1 { "" } else { "s" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes {quantity} {N} argument{plural} ({} given)",
                args.len()
            ),
        ));
    }
    let mut values = Value::padded::<N>(&args[..positional]);
    for index in 0..count {
        let key = tuple::item(keywords.expect("keyword tuple"), index);
        let Some(slot) = parameters
            .iter()
            .position(|parameter| crate::module::name_is(key, parameter))
        else {
            let key = Gc::<string::Str>::downcast(key).expect("keyword str");
            return Err(rt.raise(
                Exc::TypeError,
                format!("{function}() got an unexpected keyword argument '{}'", *key),
            ));
        };
        if !values[slot].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {function}() given by name ('{}') and position ({})",
                    parameters[slot],
                    slot + 1
                ),
            ));
        }
        values[slot] = args[positional + index];
    }
    if let Some(index) = (0..required).find(|&index| values[index].is_missing()) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() missing required argument '{}' (pos {})",
                parameters[index],
                index + 1
            ),
        ));
    }
    Ok(values)
}
