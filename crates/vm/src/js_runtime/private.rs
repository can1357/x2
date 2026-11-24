//! Class private elements. A lexical brand maps receiver identities to fields or descriptors;
//! neither ordinary property lookup nor Proxy traps participate in this protocol.

use abi::Value;
use compiler::opflags::JsPrivateOp;
use gc::Tracer;
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, typeops};

use super::{call_this, is_js_object, registered, rust_text, type_error, vm_of, weak_collections};
use crate::registry::TypeKey;

static BRAND_TYPE: TypeKey = TypeKey::new("js.PrivateBrand");

struct Brand {
    key_name: Value,
    entries: Value,
}

// SAFETY: all outgoing references are traced. The map itself has weak keys.
unsafe impl NativeObject for Brand {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.key_name);
        tracer.value(self.entries);
    }
}

#[derive(Clone, Copy)]
enum Descriptor {
    Method(Value),
    Accessor { get: Value, set: Value },
}

// SAFETY: all outgoing references are traced.
unsafe impl NativeObject for Descriptor {
    fn trace(&self, tracer: &mut Tracer) {
        match *self {
            Self::Method(method) => tracer.value(method),
            Self::Accessor { get, set } => {
                tracer.value(get);
                tracer.value(set);
            }
        }
    }
}

/// Registers the runtime-only type that carries lexical brand tokens and descriptors.
pub(super) fn install(rt: &mut Rt) -> PyResult<()> {
    let base = rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(rt, &typeops::StaticTypeSpec {
        name: "PrivateBrand",
        module: "js",
        doc: None,
        layout: native::layout(0),
        flags: TypeFlags::NONE,
        methods: &[],
    }, &[base])?;
    vm_of(rt).register_type(&BRAND_TYPE, ty);
    Ok(())
}

/// Internal entry point for compiler-issued `JsPrivateOp` calls.
pub(super) static PRIVATE: MethodDef = MethodDef::method(
    "js_private",
    NativeFn::Positional { min: 2, max: 4, f: dispatch },
);

/// A private brand with one receiver can read its inline ephemeron slot directly.
pub fn trace_slot(obj: Value, token: Value) -> Option<(Value, i64, Value)> {
    let brand = native::get::<Brand>(&token)?;
    let (offset, raw) = weak_collections::single_slot(brand.entries, obj)?;
    Some((brand.entries, offset, raw))
}

/// Checked trace leaf for a private data/method read or brand check. An absent
/// field, accessor or non-object receiver declines before raising or calling JS.
pub fn trace_read(op: i64, obj: Value, token: Value) -> Option<Value> {
    let op = JsPrivateOp::from_i64(op)?;
    if !matches!(op, JsPrivateOp::Get | JsPrivateOp::Has) || !is_js_object(obj) { return None; }
    let brand = native::get::<Brand>(&token)?;
    let current = weak_collections::trusted_get(brand.entries, obj);
    if matches!(op, JsPrivateOp::Has) { return Some(Value::from_bool(current.is_some())); }
    let raw = current?;
    match native::get::<Descriptor>(&raw) {
        Some(Descriptor::Method(method)) => Some(*method),
        Some(Descriptor::Accessor { .. }) => None,
        None => Some(raw),
    }
}

fn dispatch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(op) = args[0].is_int().then(|| JsPrivateOp::from_i64(args[0].as_int())).flatten() else {
        return Err(rt.raise(Exc::SystemError, "invalid private operation"));
    };
    let obj = args[1];
    if matches!(op, JsPrivateOp::Name) {
        let ty = registered(rt, &BRAND_TYPE)?;
        let entries = weak_collections::new_map(rt)?;
        return native::alloc(rt, ty, Brand { key_name: obj, entries });
    }
    if !is_js_object(obj) {
        return Err(type_error(rt, "Private members require an object receiver"));
    }
    let token = *args.get(2).ok_or_else(|| rt.raise(Exc::SystemError, "missing private brand"))?;
    let brand = native::get::<Brand>(&token)
        .ok_or_else(|| rt.raise(Exc::SystemError, "invalid private brand"))?;
    let current = weak_collections::get(rt, brand.entries, obj)?;
    let value = args.get(3).copied().unwrap_or(Value::UNDEFINED);
    let descriptor = current.and_then(|value| native::get::<Descriptor>(&value).copied());
    match op {
        JsPrivateOp::Has => Ok(Value::from_bool(current.is_some())),
        JsPrivateOp::Get => match descriptor {
            Some(Descriptor::Method(method)) => Ok(method),
            Some(Descriptor::Accessor { get, .. }) if !get.is_undefined() => call_this(rt, get, obj, &[]),
            Some(Descriptor::Accessor { .. }) => Err(member_error(rt, brand, "has no getter")),
            None => current.ok_or_else(|| member_error(rt, brand, "is not declared on this object")),
        },
        JsPrivateOp::Set => {
            match descriptor {
                Some(Descriptor::Method(_)) => return Err(member_error(rt, brand, "is a read-only method")),
                Some(Descriptor::Accessor { set, .. }) if !set.is_undefined() => {
                    call_this(rt, set, obj, &[value])?;
                }
                Some(Descriptor::Accessor { .. }) => return Err(member_error(rt, brand, "has no setter")),
                None if current.is_none() => return Err(member_error(rt, brand, "is not declared on this object")),
                None => weak_collections::put(rt, brand.entries, obj, value)?,
            }
            Ok(value)
        }
        JsPrivateOp::Field if current.is_none() => {
            weak_collections::put(rt, brand.entries, obj, value)?;
            Ok(Value::UNDEFINED)
        }
        JsPrivateOp::Method if current.is_none() => {
            define_descriptor(rt, brand, obj, Descriptor::Method(value))
        }
        JsPrivateOp::Getter | JsPrivateOp::Setter => {
            let (get, set) = match descriptor {
                Some(Descriptor::Accessor { get, set }) => (get, set),
                None if current.is_none() => (Value::UNDEFINED, Value::UNDEFINED),
                _ => return Err(member_error(rt, brand, "is already declared on this object")),
            };
            let descriptor = match op {
                JsPrivateOp::Getter if get.is_undefined() => Descriptor::Accessor { get: value, set },
                JsPrivateOp::Setter if set.is_undefined() => Descriptor::Accessor { get, set: value },
                _ => return Err(member_error(rt, brand, "is already declared on this object")),
            };
            define_descriptor(rt, brand, obj, descriptor)
        }
        _ => Err(member_error(rt, brand, "is already declared on this object")),
    }
}

fn define_descriptor(rt: &mut Rt, brand: &Brand, obj: Value, data: Descriptor) -> PyResult<Value> {
    let ty = registered(rt, &BRAND_TYPE)?;
    abi::rooted(rt, 1, |rt, roots| {
        let descriptor = native::alloc(rt, ty, data)?;
        roots.set(0, descriptor);
        weak_collections::put(rt, brand.entries, obj, descriptor)?;
        Ok(Value::UNDEFINED)
    })
}

fn member_error(rt: &mut Rt, brand: &Brand, why: &str) -> objects::Raised {
    let name = Gc::<Str>::exact(brand.key_name).map_or_default(rust_text);
    type_error(rt, format_args!("Private member #{name} {why}"))
}
