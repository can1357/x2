//! The object runtime's codec hooks; registry state remains owned by this interpreter.

use abi::Value;
use objects::codec_registry::CodecHooks;
use objects::string::Str;
use objects::{Exc, Gc, PyResult, Rt, attribute, bytes, intern, number};
use vm::VmThread;

use super::{Direction, apply_info, errors, lookup_named};

pub(super) fn install(vm: &mut VmThread) {
    vm.rt.set_codec_lookup_hook(lookup);
    vm.rt.set_codec_hooks(CodecHooks {
        encode,
        decode,
        error,
    });
}

fn lookup(rt: &mut Rt, encoding: Value) -> PyResult<Value> {
    super::lookup(rt, Value::NONE, encoding)
}

fn lookup_text(rt: &mut Rt, encoding: Value, operation: &str) -> PyResult<Value> {
    let name = Gc::<Str>::downcast(encoding).expect("object codec parameter validation");
    let info = lookup_named(rt, &name.to_string())?;
    let key = intern::intern_static(rt, "_is_text_encoding")?;
    if let Some(text) = attribute::getattr_opt(rt, info, key)?
        && !number::truthy(rt, text)?
    {
        return Err(rt.raise(
            Exc::LookupError,
            format_args!(
                "'{}' is not a text encoding; use codecs.{operation}() to handle arbitrary codecs",
                *name
            ),
        ));
    }
    Ok(info)
}

fn encode(rt: &mut Rt, input: Value, encoding: Value, policy: Value) -> PyResult<Value> {
    let info = lookup_text(rt, encoding, "encode")?;
    let policy = if policy.is_missing() {
        intern::intern_static(rt, "strict")?
    } else {
        policy
    };
    let result = apply_info(rt, info, input, policy, encoding, Direction::Encode)?;
    if Gc::<bytes::Bytes>::downcast(result).is_some() {
        return Ok(result);
    }
    let data = bytes::as_vec(result).ok_or_else(|| {
        let name = Gc::<Str>::downcast(encoding).expect("encoding name");
        rt.raise(Exc::TypeError, format_args!("'{}' encoder returned '{}' instead of 'bytes'; use codecs.encode() to encode to arbitrary types", *name, rt.type_name(result)))
    })?;
    bytes::from_bytes(rt, &data)
}

fn decode(rt: &mut Rt, input: Value, encoding: Value, policy: Value) -> PyResult<Value> {
    let info = lookup_text(rt, encoding, "decode")?;
    let policy = if policy.is_missing() {
        intern::intern_static(rt, "strict")?
    } else {
        policy
    };
    let result = apply_info(rt, info, input, policy, encoding, Direction::Decode)?;
    if Gc::<Str>::downcast(result).is_some() {
        return Ok(result);
    }
    let name = Gc::<Str>::downcast(encoding).expect("encoding name");
    Err(rt.raise(Exc::TypeError, format_args!("'{}' decoder returned '{}' instead of 'str'; use codecs.decode() to decode to arbitrary types", *name, rt.type_name(result))))
}

fn error(rt: &mut Rt, policy: &str, exception: Value) -> PyResult<(Value, usize)> {
    errors::invoke(rt, policy, exception)
}
