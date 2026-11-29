//! Class private elements. A lexical brand maps receiver identities to fields or descriptors;
//! neither ordinary property lookup nor Proxy traps participate in this protocol.

use core::cell::Cell;
use abi::Value;
use compiler::opflags::JsPrivateOp;
use gc::Tracer;
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::{BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, typeops};
use compiler::CodeFlags;

use crate::function::Function;

use super::{call_this, is_js_object, registered, rust_text, type_error, vm_of, weak_collections};
use crate::registry::TypeKey;

static BRAND_TYPE: TypeKey = TypeKey::new("js.PrivateBrand");

struct Brand {
    key_name: Value,
    entries: Value,
    // A lexical name has one declaration kind across all receivers. Only an
    // accessor needs a descriptor; method entries can store the live function.
    kind: Cell<Option<Kind>>,
    // The last accessor descriptors defined, a half pair (one function) and a full one:
    // a class evaluation installs the same immutable pair on every instance.
    accessors: [Cell<Value>; 2],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Field, Method, Accessor }

// SAFETY: all outgoing references are traced. The map itself has weak keys.
unsafe impl NativeObject for Brand {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.key_name);
        tracer.value(self.entries);
        for accessor in &self.accessors {
            tracer.value(accessor.get());
        }
    }
}

#[derive(Clone, Copy)]
struct Accessor { get: Value, set: Value }

// SAFETY: all outgoing references are traced.
unsafe impl NativeObject for Accessor {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.get);
        tracer.value(self.set);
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
).with_trace(trace_write);

/// Whether `def` is the `js_private` helper's definition.
pub fn is_helper(def: &MethodDef) -> bool {
    core::ptr::eq(def, &PRIVATE)
}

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
    if brand.kind.get() == Some(Kind::Accessor) { None } else { current }
}

/// Field writes and first declarations only; never invoke an accessor or
/// report a brand error through the trace. The table store supplies the ephemeron barrier.
fn trace_write(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[selector, object, token, value] = args else { return None };
    if !names.is_none() || !selector.is_int() || !is_js_object(object) { return None; }
    let op = JsPrivateOp::from_i64(selector.as_int())?;
    let brand = native::get::<Brand>(&token)?;
    match op {
        JsPrivateOp::Set if brand.kind.get() == Some(Kind::Field) => {
            weak_collections::trusted_replace(rt, brand.entries, object, value).then_some(Ok(value))
        }
        JsPrivateOp::Field | JsPrivateOp::Method => {
            let kind = if matches!(op, JsPrivateOp::Field) { Kind::Field } else { Kind::Method };
            if brand.kind.get().is_some_and(|old| old != kind)
                || !weak_collections::trusted_insert(rt, brand.entries, object, value)
            {
                return None;
            }
            brand.kind.set(Some(kind));
            Some(Ok(Value::UNDEFINED))
        }
        _ => None,
    }
}

/// The interpreter's answer to a cached `js_private` read needing no native call.
///
/// `args` is the call window (selector, receiver, brand) of a data field or method read or
/// a brand check. Reads only; `None` for every other operation, an accessor, a missing
/// member or a non-object receiver.
#[inline]
pub fn quick(args: &[Value]) -> Option<Value> {
    let &[selector, obj, token] = args else { return None };
    if !selector.is_int() { return None; }
    trace_read(selector.as_int(), obj, token)
}

/// The getter a cached `js_private` read of a private accessor runs.
///
/// `args` is the call window (selector, receiver, brand). The interpreter enters the frame
/// of this linked JS getter where the native call would call it; the flag says whether it
/// takes the receiver as its one positional argument (a getter that reads `this`) or takes
/// none. Reads only.
pub fn quick_getter(args: &[Value]) -> Option<(Gc<Function>, bool)> {
    let &[selector, obj, token] = args else { return None };
    if selector != Value::int(JsPrivateOp::Get as i64)? || !is_js_object(obj) { return None; }
    let brand = native::get::<Brand>(&token)?;
    if brand.kind.get() != Some(Kind::Accessor) { return None; }
    let descriptor = weak_collections::trusted_get(brand.entries, obj)?;
    let function = super::function_props::js_function(native::get::<Accessor>(&descriptor)?.get)?;
    let code = function.code();
    if code.has_flags(CodeFlags::METHOD) {
        (function.receiver_arity() == 1).then_some((function, true))
    } else {
        (!code.has_flags(CodeFlags::JS_THIS) && function.fast_arity() == 0).then_some((function, false))
    }
}

/// The `js_private` body for a cached call window `args` whose arity the call site fixed.
///
/// # Errors
/// As the operation: brand-check `TypeError`s and whatever an accessor raises.
pub fn call(rt: &mut Rt, args: &[Value]) -> PyResult<Value> {
    dispatch(rt, Value::NONE, args)
}

fn dispatch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(op) = args[0].is_int().then(|| JsPrivateOp::from_i64(args[0].as_int())).flatten() else {
        return Err(rt.raise(Exc::SystemError, "invalid private operation"));
    };
    let obj = args[1];
    if matches!(op, JsPrivateOp::Name) {
        let ty = registered(rt, &BRAND_TYPE)?;
        let entries = weak_collections::new_map(rt)?;
        let accessors = [Cell::new(Value::UNDEFINED), Cell::new(Value::UNDEFINED)];
        return native::alloc(rt, ty, Brand { key_name: obj, entries, kind: Cell::new(None), accessors });
    }
    if !is_js_object(obj) {
        return Err(type_error(rt, "Private members require an object receiver"));
    }
    let token = *args.get(2).ok_or_else(|| rt.raise(Exc::SystemError, "missing private brand"))?;
    let brand = native::get::<Brand>(&token)
        .ok_or_else(|| rt.raise(Exc::SystemError, "invalid private brand"))?;
    let value = args.get(3).copied().unwrap_or(Value::UNDEFINED);
    let defining = match op {
        JsPrivateOp::Field => Some(Kind::Field),
        JsPrivateOp::Method => Some(Kind::Method),
        JsPrivateOp::Getter | JsPrivateOp::Setter => Some(Kind::Accessor),
        _ => None,
    };
    if let Some(kind) = defining {
        match brand.kind.get() {
            None => brand.kind.set(Some(kind)),
            Some(old) if old != kind => return Err(member_error(rt, brand, "has incompatible declarations")),
            Some(_) => {}
        }
    }
    // A field write and a field or method declaration: one probe, no descriptor.
    match op {
        JsPrivateOp::Set if brand.kind.get() == Some(Kind::Field) => {
            return if weak_collections::trusted_replace(rt, brand.entries, obj, value) {
                Ok(value)
            } else {
                Err(member_error(rt, brand, "is not declared on this object"))
            };
        }
        JsPrivateOp::Field | JsPrivateOp::Method => {
            return if weak_collections::trusted_insert(rt, brand.entries, obj, value) {
                Ok(Value::UNDEFINED)
            } else {
                Err(member_error(rt, brand, "is already declared on this object"))
            };
        }
        _ => {}
    }
    let current = weak_collections::get(rt, brand.entries, obj)?;
    let descriptor = if brand.kind.get() == Some(Kind::Accessor) {
        current.and_then(|value| native::get::<Accessor>(&value).copied())
    } else { None };
    match op {
        JsPrivateOp::Has => Ok(Value::from_bool(current.is_some())),
        JsPrivateOp::Get => match descriptor {
            Some(Accessor { get, .. }) if !get.is_undefined() => call_this(rt, get, obj, &[]),
            Some(Accessor { .. }) => Err(member_error(rt, brand, "has no getter")),
            None => current.ok_or_else(|| member_error(rt, brand, "is not declared on this object")),
        },
        JsPrivateOp::Set => {
            match descriptor {
                None if current.is_some() && brand.kind.get() == Some(Kind::Method) =>
                    return Err(member_error(rt, brand, "is a read-only method")),
                Some(Accessor { set, .. }) if !set.is_undefined() => {
                    call_this(rt, set, obj, &[value])?;
                }
                Some(Accessor { .. }) => return Err(member_error(rt, brand, "has no setter")),
                None if current.is_none() => return Err(member_error(rt, brand, "is not declared on this object")),
                None => weak_collections::put(rt, brand.entries, obj, value)?,
            }
            Ok(value)
        }
        JsPrivateOp::Getter | JsPrivateOp::Setter => {
            let (get, set) = match descriptor {
                Some(Accessor { get, set }) => (get, set),
                None if current.is_none() => (Value::UNDEFINED, Value::UNDEFINED),
                _ => return Err(member_error(rt, brand, "is already declared on this object")),
            };
            let descriptor = match op {
                JsPrivateOp::Getter if get.is_undefined() => Accessor { get: value, set },
                JsPrivateOp::Setter if set.is_undefined() => Accessor { get, set: value },
                _ => return Err(member_error(rt, brand, "is already declared on this object")),
            };
            define_descriptor(rt, token, brand, obj, descriptor)
        }
        _ => Err(member_error(rt, brand, "is already declared on this object")),
    }
}

fn define_descriptor(rt: &mut Rt, token: Value, brand: &Brand, obj: Value, data: Accessor) -> PyResult<Value> {
    let cache = &brand.accessors[usize::from(!data.get.is_undefined() && !data.set.is_undefined())];
    let cached = cache.get();
    if let Some(&Accessor { get, set }) = native::get::<Accessor>(&cached)
        && get == data.get && set == data.set
    {
        weak_collections::put(rt, brand.entries, obj, cached)?;
        return Ok(Value::UNDEFINED);
    }
    let ty = registered(rt, &BRAND_TYPE)?;
    abi::rooted(rt, 1, |rt, roots| {
        let descriptor = native::alloc(rt, ty, data)?;
        roots.set(0, descriptor);
        weak_collections::put(rt, brand.entries, obj, descriptor)?;
        cache.set(descriptor);
        if let Some(object) = objects::object_of(token) {
            rt.barrier_object(object);
        }
        Ok(Value::UNDEFINED)
    })
}

fn member_error(rt: &mut Rt, brand: &Brand, why: &str) -> objects::Raised {
    let name = Gc::<Str>::exact(brand.key_name).map_or_default(rust_text);
    type_error(rt, format_args!("Private member #{name} {why}"))
}
