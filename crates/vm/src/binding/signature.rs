//! Python's argument binding for natives that stand for Python functions: the methods of
//! `#[native(py, open)]` classes and the functions of ported modules.
//!
//! A [`Signature`] is the upstream signature text, parsed by `#[native]` at build time:
//! the parameter names in order, which of them are positional-only, positional or
//! keyword-only, which have defaults, and the `*args` and `**kwargs` collectors. [`bind`]
//! applies CPython's `initialize_locals` rules to a native call window and reports every
//! error as a Python function with that signature does, with the same text
//! (`TCPServer.__init__() missing 1 required positional argument: 'RequestHandlerClass'`),
//! through the error builders of [`crate::call`].
//!
//! A method's receiver is the first parameter (`self`, `cls`): bound calls supply it as the
//! window's receiver; an unbound call without positional arguments supplies
//! `Value::UNBOUND` ([`objects::MethodDef::any_receiver`]), and the receiver is then
//! bound like any other parameter, by keyword or reported missing.
//!
//! Defaults are not values here: a parameter that was not passed and has a default binds to
//! `Value::MISSING`, and the Rust body, which takes it as an `Option`, supplies the default.
//! The text keeps the upstream default for `__text_signature__`.

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{Exc, Gc, PyResult, Rt};

use crate::call::{missing_arguments, too_many_positional_error, unexpected_keyword};

/// A Python signature, as `#[native]` derives it from the upstream text.
#[derive(Debug)]
pub struct Signature {
    /// The qualified name errors show (`TCPServer.__init__`).
    pub qualname: &'static str,
    /// Whether `params[0]` is the receiver (`self`, `cls`), which the call window supplies.
    pub receiver: bool,
    /// The named parameters, receiver first: positional-only, then positional-or-keyword,
    /// then keyword-only.
    pub params: &'static [&'static str],
    /// How many leading `params` are positional-only.
    pub positional_only: u16,
    /// How many leading `params` can be passed by position.
    pub positional: u16,
    /// Bit `i` set: `params[i]` has a default. Positional defaults are trailing, as Python
    /// requires.
    pub defaults: u64,
    /// `*args`: positional arguments past `positional` are collected instead of refused.
    pub var_positional: bool,
    /// `**kwargs`: keywords no parameter takes go into a fresh dict instead of raising.
    pub var_keyword: bool,
}

/// What [`bind`] made of a call.
#[derive(Debug)]
pub struct Bound<'a, const N: usize> {
    /// One value per named parameter, in [`Signature::params`] order; `Value::MISSING` for a
    /// parameter with a default that was not passed.
    pub params: [Value; N],
    /// The positional arguments `*args` collects (empty without it): a slice of the caller's
    /// own argument slots.
    pub rest: &'a [Value],
    /// The `**kwargs` dict, or `Value::NONE` without it.
    pub keywords: Value,
}

impl Signature {
    #[inline(always)]
    const fn has_default(&self, index: usize) -> bool {
        index < 64 && self.defaults & (1 << index) != 0
    }
}

/// The parameter `keyword` names among `params[start..]`, comparing contents without
/// allocating or running Python.
fn slot_of(params: &[&str], start: usize, keyword: Gc<Str>) -> Option<usize> {
    let found = if string::is_ascii(keyword)
        && let Some(bytes) = string::narrow_units(&keyword)
    {
        params[start..].iter().position(|name| name.as_bytes() == bytes)
    } else {
        params[start..]
            .iter()
            .position(|name| string::code_points(keyword).eq(name.chars().map(u32::from)))
    };
    found.map(|index| index + start)
}

/// `'a'` for each parameter in `range` still unbound.
fn missing(signature: &Signature, values: &[Value], range: core::ops::Range<usize>) -> Vec<String> {
    range
        .filter(|&index| values[index].is_unbound())
        .map(|index| format!("'{}'", signature.params[index]))
        .collect()
}

/// Binds the call `receiver.f(*args)` to `signature`, whose `N` named parameters it fills.
///
/// `args` holds the positional values, then one value per name in the `kwnames` tuple
/// (`Value::NONE` for none). Without [`Signature::receiver`], `receiver` is ignored.
///
/// # Errors
/// `TypeError` worded as CPython words it for a Python function of this signature;
/// allocation failures of the `**kwargs` dict.
#[inline(always)]
pub fn bind<'a, const N: usize>(
    rt: &mut Rt,
    signature: &Signature,
    receiver: Value,
    args: &'a [Value],
    kwnames: Value,
) -> PyResult<Bound<'a, N>> {
    debug_assert_eq!(signature.params.len(), N, "signature arity");
    // The common call, inline in each native's entry: every parameter passed by position,
    // nothing to collect or check.
    let shift = usize::from(signature.receiver && !receiver.is_unbound());
    if kwnames.is_none()
        && shift + args.len() == N
        && usize::from(signature.positional) == N
        && !signature.var_positional
        && !signature.var_keyword
    {
        let mut values = [receiver; N];
        values[shift..].copy_from_slice(args);
        return Ok(Bound { params: values, rest: &[], keywords: Value::NONE });
    }
    bind_general(rt, signature, receiver, args, kwnames)
}

/// [`bind`] of any other call: keywords, defaults, `*args`, `**kwargs` and the errors.
#[inline(never)]
fn bind_general<'a, const N: usize>(
    rt: &mut Rt,
    signature: &Signature,
    receiver: Value,
    args: &'a [Value],
    kwnames: Value,
) -> PyResult<Bound<'a, N>> {
    let names = Gc::<Tuple>::exact(kwnames);
    let keywords = names.map_or(0, tuple::len);
    let given = args.len() - keywords;
    // The receiver, when the window supplies it, is the first positional argument.
    let shift = usize::from(signature.receiver && !receiver.is_unbound());
    let positional = shift + given;
    let argcount = usize::from(signature.positional);
    let posonly = usize::from(signature.positional_only);
    // No keywords, every positional parameter passed, the rest collected by `*args` or
    // absent, and the keyword-only parameters all defaulted (`call_soon(callback, *args,
    // context=None)` called as `call_soon(cb, x)`).
    if keywords == 0
        && positional >= argcount
        && (positional == argcount || signature.var_positional)
        && !signature.var_keyword
        && (argcount..N).all(|index| signature.has_default(index))
    {
        let mut values = [Value::MISSING; N];
        if shift == 1 {
            values[0] = receiver;
        }
        values[shift..argcount].copy_from_slice(&args[..argcount - shift]);
        let rest = &args[argcount - shift..given];
        return Ok(Bound { params: values, rest, keywords: Value::NONE });
    }
    let mut values = [Value::UNBOUND; N];
    if shift == 1 {
        values[0] = receiver;
    }
    let copied = positional.min(argcount);
    values[shift..copied].copy_from_slice(&args[..copied - shift]);
    let rest = if signature.var_positional { &args[copied - shift..given] } else { &[][..] };
    let kwdict = if signature.var_keyword { Some(dict::new(rt)?) } else { None };
    if let Some(names) = names {
        for index in 0..keywords {
            let keyword = tuple::item(names, index);
            let Some(key) = Gc::<Str>::downcast(keyword) else {
                return Err(rt.raise(
                    Exc::TypeError,
                    format_args!("{}() keywords must be strings", signature.qualname),
                ));
            };
            let value = args[given + index];
            if let Some(slot) = slot_of(signature.params, posonly, key) {
                if !values[slot].is_unbound() {
                    return Err(rt.raise(
                        Exc::TypeError,
                        format_args!(
                            "{}() got multiple values for argument '{}'",
                            signature.qualname,
                            signature.params[slot]
                        ),
                    ));
                }
                values[slot] = value;
                continue;
            }
            if let Some(kwdict) = kwdict {
                let kwdict = Gc::<Dict>::exact(kwdict).expect("a fresh dict");
                dict::setitem(rt, kwdict, keyword, value)?;
                continue;
            }
            return Err(unknown_keyword(rt, signature, names, key));
        }
    }
    if positional > argcount && !signature.var_positional {
        let kwonly_given = values[argcount..].iter().filter(|value| !value.is_unbound()).count();
        let defcount = (0..argcount).filter(|&index| signature.has_default(index)).count();
        return Err(too_many_positional_error(
            rt,
            signature.qualname,
            (argcount, defcount),
            positional,
            kwonly_given,
        ));
    }
    // An unbound parameter without a default is missing; the names are listed only then.
    if values.iter().enumerate().any(|(index, value)| value.is_unbound() && !signature.has_default(index)) {
        return Err(missing_error(rt, signature, &values));
    }
    for value in &mut values {
        if value.is_unbound() {
            *value = Value::MISSING;
        }
    }
    Ok(Bound { params: values, rest, keywords: kwdict.unwrap_or(Value::NONE) })
}

/// CPython's error for the parameters of `values` still unbound without a default: the
/// positional ones before the first default, else the keyword-only ones.
#[cold]
fn missing_error(rt: &mut Rt, signature: &Signature, values: &[Value]) -> objects::Raised {
    let argcount = usize::from(signature.positional);
    let first_default = (0..argcount).find(|&index| signature.has_default(index)).unwrap_or(argcount);
    let absent = missing(signature, values, 0..first_default);
    if !absent.is_empty() {
        return missing_arguments(rt, signature.qualname, "positional", &absent);
    }
    let absent: Vec<String> = (argcount..values.len())
        .filter(|&index| values[index].is_unbound() && !signature.has_default(index))
        .map(|index| format!("'{}'", signature.params[index]))
        .collect();
    missing_arguments(rt, signature.qualname, "keyword-only", &absent)
}

/// The error for `key`, which no parameter takes: CPython's positional-only conflict or
/// unexpected-keyword message.
#[cold]
fn unknown_keyword(rt: &mut Rt, signature: &Signature, names: Gc<Tuple>, key: Gc<Str>) -> objects::Raised {
    let built = abi::rooted(rt, signature.params.len(), |rt, params| {
        for (index, name) in signature.params.iter().enumerate() {
            let name = string::from_str(rt, name)?;
            params.set(index, name);
        }
        Ok(unexpected_keyword(
            rt,
            (usize::from(signature.positional_only), signature.params.len()),
            signature.qualname,
            names,
            key,
            &|index| params[index],
        ))
    });
    match built {
        Ok(raised) | Err(raised) => raised,
    }
}
