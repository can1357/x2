//! PEP 688 Python exporters and exact-flag native acquisitions.

mod support;

use core::cell::Cell;

use abi::Value;
use objects::buffer::{self, BufferFlags};
use objects::list::{self, List};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, bytes, call,
    container, descr, dict, hashing, int, slice, string, tuple, typeops,
};

fn attr(rt: &mut Rt, value: Value, name: &str) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    attribute::getattr(rt, value, name)
}
fn set(rt: &mut Rt, value: Value, name: &str, item: Value) -> PyResult<()> {
    let name = string::from_str(rt, name)?;
    attribute::setattr(rt, value, name, item)
}
fn method(rt: &mut Rt, value: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let function = attr(rt, value, name)?;
    call::call(rt, function, args, Value::NONE)
}
fn get_buffer(rt: &mut Rt, this: Value, flags: Value) -> PyResult<Value> {
    let log = attr(rt, this, "gets")?;
    list::append(rt, Gc::<List>::exact(log).expect("log"), flags)?;
    attr(rt, this, "view")
}
fn release_buffer(rt: &mut Rt, this: Value, view: Value) -> PyResult<Value> {
    let original = attr(rt, this, "view")?;
    if view != original {
        return Err(rt.raise(Exc::SystemError, "wrong release argument"));
    }
    // CPython releases the native export before invoking the Python callback, so this
    // inner release must be allowed (it would fail while the outer view is still alive).
    method(rt, view, "release", &[])?;
    let count = attr(rt, this, "releases")?.as_int();
    set(
        rt,
        this,
        "releases",
        Value::int(count + 1).expect("few releases"),
    )?;
    Ok(Value::NONE)
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn bad_buffer(_rt: &mut Rt, _this: Value, _flags: Value) -> PyResult<Value> {
    Ok(Value::int(1).expect("small int"))
}
fn bad_release(rt: &mut Rt, _this: Value, _view: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "release failed"))
}

thread_local! {
    static RELEASE_ERRORS: Cell<usize> = const { Cell::new(0) };
}

fn record_release_error(rt: &mut Rt, exception: Value, object: Value, message: &str) {
    assert!(object.is_none());
    assert_eq!(rt.type_name(exception).to_string(), "ValueError");
    assert_eq!(
        message,
        "Exception ignored in __release_buffer__ of Exporter"
    );
    RELEASE_ERRORS.with(|count| count.update(|n| n + 1));
}

static GET: MethodDef = MethodDef::method("__buffer__", NativeFn::OneArg(get_buffer));
static RELEASE: MethodDef =
    MethodDef::method("__release_buffer__", NativeFn::OneArg(release_buffer));
static BAD_GET: MethodDef = MethodDef::method("__buffer__", NativeFn::OneArg(bad_buffer));
static BAD_RELEASE: MethodDef =
    MethodDef::method("__release_buffer__", NativeFn::OneArg(bad_release));

fn class(rt: &mut Rt, base: BuiltinType, defs: &[&'static MethodDef]) -> PyResult<Gc<Type>> {
    let name = string::from_str(rt, "Exporter")?;
    let base = rt.ty(base).value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let namespace = dict::new(rt)?;
    let metatype = rt.ty(BuiltinType::Type);
    let value = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    let ty = Gc::<Type>::downcast(value).expect("class");
    for &def in defs {
        let function = descr::from_method_def(rt, ty, def)?;
        set(rt, value, def.name, function)?;
    }
    Ok(ty)
}
fn exporter(rt: &mut Rt, ty: Gc<Type>, args: &[Value], view: Value) -> PyResult<Value> {
    let ty = ty.value(rt);
    let value = call::call(rt, ty, args, Value::NONE)?;
    set(rt, value, "view", view)?;
    let log = list::from_slice(rt, &[])?;
    set(rt, value, "gets", log)?;
    set(rt, value, "releases", Value::int(0).expect("small int"))?;
    Ok(value)
}
fn writable(rt: &mut Rt) -> PyResult<(Value, Value)> {
    let data = bytes::from_bytes(rt, b"abc")?;
    let ty = rt.ty(BuiltinType::ByteArray).value(rt);
    let array = call::call(rt, ty, &[data], Value::NONE)?;
    let view = buffer::memoryview(rt, array)?;
    Ok((array, view))
}

#[test]
fn exact_flags_are_acquired_once_and_native_pin_ends_before_python_release() {
    let mut runtime = support::Runtime::new();
    let result = class(&mut runtime, BuiltinType::Object, &[&GET, &RELEASE]);
    let ty = runtime.ok(result);
    let result = writable(&mut runtime);
    let (array, inner) = runtime.ok(result);
    let result = exporter(&mut runtime, ty, &[], inner);
    let source = runtime.ok(result);
    let result = buffer::memoryview_with_flags(&mut runtime, source, BufferFlags::WRITABLE);
    let view = runtime.ok(result);
    let result = attr(&mut runtime, source, "gets");
    let log = runtime.ok(result);
    let result = objects::repr::repr(&mut runtime, log);
    assert_eq!(support::text(runtime.ok(result)), "[1]");
    let result = attr(&mut runtime, view, "obj");
    let wrapper = runtime.ok(result);
    assert_eq!(runtime.type_name(wrapper).to_string(), "_buffer_wrapper");
    assert_ne!(wrapper, source);
    assert_ne!(wrapper, inner);
    let result = method(&mut runtime, inner, "release", &[]);
    runtime.expect_err(result, Exc::BufferError);
    let result = container::setitem(
        &mut runtime,
        view,
        Value::int(1).expect("small int"),
        Value::int(120).expect("small int"),
    );
    runtime.ok(result);
    assert_eq!(bytes::as_vec(array), Some(b"axc".to_vec()));
    let result = method(&mut runtime, view, "release", &[]);
    runtime.ok(result);
    let result = attr(&mut runtime, source, "releases");
    assert_eq!(int::to_i64(runtime.ok(result)), Some(1));
    let result = method(
        &mut runtime,
        array,
        "append",
        &[Value::int(1).expect("small int")],
    );
    runtime.ok(result);
}

#[test]
fn derived_views_share_one_python_release_and_native_guards_release_synchronously() {
    let mut runtime = support::Runtime::new();
    let result = class(&mut runtime, BuiltinType::Object, &[&GET, &RELEASE]);
    let ty = runtime.ok(result);
    let result = writable(&mut runtime);
    let (_array, inner) = runtime.ok(result);
    let result = exporter(&mut runtime, ty, &[], inner);
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let parent = runtime.ok(result);
    let result = slice::new(
        &mut runtime,
        Value::NONE,
        Value::NONE,
        Value::int(2).expect("small int"),
    );
    let key = runtime.ok(result);
    let result = container::getitem(&mut runtime, parent, key);
    let child = runtime.ok(result);
    let result = method(&mut runtime, parent, "release", &[]);
    runtime.ok(result);
    let result = attr(&mut runtime, source, "releases");
    assert_eq!(int::to_i64(runtime.ok(result)), Some(0));
    let result = buffer::to_vec(&mut runtime, child);
    assert_eq!(runtime.ok(result), b"ac");
    let result = method(&mut runtime, child, "release", &[]);
    runtime.ok(result);
    let result = attr(&mut runtime, source, "releases");
    assert_eq!(int::to_i64(runtime.ok(result)), Some(1));
    let result = writable(&mut runtime);
    let (_array, inner) = runtime.ok(result);
    let result = exporter(&mut runtime, ty, &[], inner);
    let source = runtime.ok(result);
    let result = buffer::with_bytes(&mut runtime, source, |data| data.to_vec());
    assert_eq!(runtime.ok(result), b"abc");
    let result = attr(&mut runtime, source, "releases");
    assert_eq!(int::to_i64(runtime.ok(result)), Some(1));
}

#[test]
fn python_get_does_not_call_an_inherited_native_release_descriptor() {
    let mut runtime = support::Runtime::new();
    runtime.set_unraisable_hook(|_, _, _, message| panic!("unexpected unraisable: {message}"));
    let result = class(&mut runtime, BuiltinType::ByteArray, &[&GET]);
    let ty = runtime.ok(result);
    let result = bytes::from_bytes(&mut runtime, b"abc");
    let data = runtime.ok(result);
    for foreign in [false, true] {
        let result = exporter(&mut runtime, ty, &[data], Value::NONE);
        let source = runtime.ok(result);
        let result = if foreign {
            buffer::memoryview(&mut runtime, data)
        } else {
            buffer::dunder_buffer(&mut runtime, source, Value::int(0).expect("small int"))
        };
        let inner = runtime.ok(result);
        let result = set(&mut runtime, source, "view", inner);
        runtime.ok(result);
        let result = buffer::memoryview(&mut runtime, source);
        let outer = runtime.ok(result);
        let result = buffer::to_vec(&mut runtime, outer);
        assert_eq!(runtime.ok(result), b"abc");
        let result = method(&mut runtime, outer, "release", &[]);
        runtime.ok(result);

        // The original view remains live. Only an explicit call to the inherited
        // descriptor attempts to close it, and only when it belongs to this bytearray.
        let result = buffer::to_vec(&mut runtime, inner);
        assert_eq!(runtime.ok(result), b"abc");
        let result = method(&mut runtime, source, "__release_buffer__", &[inner]);
        if foreign {
            runtime.expect_err(result, Exc::ValueError);
            let result = method(&mut runtime, inner, "release", &[]);
            runtime.ok(result);
        } else {
            runtime.ok(result);
            let result = buffer::to_vec(&mut runtime, inner);
            runtime.expect_err(result, Exc::ValueError);
        }
    }
}

#[test]
fn invalid_get_results_and_release_exceptions_have_python_semantics() {
    let mut runtime = support::Runtime::new();
    let result = class(&mut runtime, BuiltinType::Object, &[&BAD_GET]);
    let ty = runtime.ok(result);
    let value = ty.value(&runtime);
    let result = call::call(&mut runtime, value, &[], Value::NONE);
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: Exporter.__buffer__() must return a memoryview, not int"
    );
    runtime.clear_exception();
    runtime.set_unraisable_hook(record_release_error);
    let result = class(&mut runtime, BuiltinType::ByteArray, &[&GET, &BAD_RELEASE]);
    let ty = runtime.ok(result);
    let result = writable(&mut runtime);
    let (_array, inner) = runtime.ok(result);
    let result = exporter(&mut runtime, ty, &[], inner);
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = method(&mut runtime, view, "release", &[]);
    assert_eq!(runtime.ok(result), Value::NONE);
    assert!(!runtime.is_pending());
    assert_eq!(RELEASE_ERRORS.with(|count| count.replace(0)), 1);
}

#[test]
fn native_release_callback_errors_do_not_replace_an_existing_exception() {
    let mut runtime = support::Runtime::new();
    let result = class(&mut runtime, BuiltinType::Object, &[&GET, &BAD_RELEASE]);
    let ty = runtime.ok(result);
    let result = writable(&mut runtime);
    let (_array, inner) = runtime.ok(result);
    let result = exporter(&mut runtime, ty, &[], inner);
    let source = runtime.ok(result);
    let result = buffer::with_bytes_rt(&mut runtime, source, |rt, _data| -> PyResult<()> {
        Err(rt.raise(Exc::KeyError, "original"))
    });
    assert!(result.is_err());
    assert!(runtime.pending_matches(Exc::KeyError));
    let exception = runtime.exception_value();
    let result = objects::repr::to_str(&mut runtime, exception);
    assert_eq!(support::text(runtime.ok(result)), "'original'");
    runtime.clear_exception();
}

#[test]
fn simple_exports_flatten_the_acquired_metadata_not_the_source_view() {
    let mut runtime = support::Runtime::new();
    let result = bytes::from_bytes(&mut runtime, b"abcdef");
    let bytes = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, bytes);
    let view = runtime.ok(result);
    let result = list::from_slice(
        &mut runtime,
        &[
            Value::int(2).expect("small int"),
            Value::int(3).expect("small int"),
        ],
    );
    let shape = runtime.ok(result);
    let result = string::from_str(&mut runtime, "B");
    let format = runtime.ok(result);
    let result = method(&mut runtime, view, "cast", &[format, shape]);
    let matrix = runtime.ok(result);
    let result = buffer::get(&mut runtime, matrix, BufferFlags::SIMPLE);
    let guard = result.expect("SIMPLE export");
    assert_eq!(guard.ndim(), 1);
    assert_eq!(guard.shape(), &[6]);
    assert_eq!(guard.as_slice(), Some(b"abcdef".as_slice()));
}

#[test]
fn bytes_subclass_override_wins_but_calling_native_dunder_directly_uses_bytes_storage() {
    let mut runtime = support::Runtime::new();
    let result = class(&mut runtime, BuiltinType::Bytes, &[&GET, &RELEASE]);
    let ty = runtime.ok(result);
    let result = bytes::from_bytes(&mut runtime, b"XYZ");
    let alternative = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, alternative);
    let inner = runtime.ok(result);
    let result = bytes::from_bytes(&mut runtime, b"abc");
    let original = runtime.ok(result);
    let result = exporter(&mut runtime, ty, &[original], inner);
    let source = runtime.ok(result);
    let result = buffer::to_vec(&mut runtime, source);
    assert_eq!(runtime.ok(result), b"XYZ");
    let base = runtime.ty(BuiltinType::Bytes).value(&runtime);
    let result = attr(&mut runtime, base, "__buffer__");
    let descriptor = runtime.ok(result);
    let result = call::call(
        &mut runtime,
        descriptor,
        &[source, Value::int(0).expect("small int")],
        Value::NONE,
    );
    let direct = runtime.ok(result);
    let result = buffer::to_vec(&mut runtime, direct);
    assert_eq!(runtime.ok(result), b"abc");
}

#[test]
fn readonly_python_buffers_hash_like_bytes_despite_unhashable_exporter() {
    let mut runtime = support::Runtime::new();
    let result = class(&mut runtime, BuiltinType::Object, &[&GET]);
    let ty = runtime.ok(result);
    let class = ty.value(&runtime);
    let result = set(&mut runtime, class, "__hash__", Value::NONE);
    runtime.ok(result);
    let result = bytes::from_bytes(&mut runtime, b"abc");
    let source_bytes = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source_bytes);
    let inner = runtime.ok(result);
    let result = exporter(&mut runtime, ty, &[], inner);
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = hashing::hash(&mut runtime, view);
    let actual = runtime.ok(result);
    let result = hashing::hash(&mut runtime, source_bytes);
    assert_eq!(actual, runtime.ok(result));
}
