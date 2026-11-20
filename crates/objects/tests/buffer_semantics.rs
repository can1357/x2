//! Buffer/memoryview and typed-native behavior, checked against CPython 3.14.6.

mod support;

use core::cell::Cell;
use std::rc::Rc;

use abi::Value;
use gc::Tracer;
use objects::buffer::{self, BufferFlags};
use objects::native::{self, NativeObject};
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, bytes,
    call, compare, container, descr, dict, hashing, int, list, slice, string, tuple, typeops,
};

fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let function = attribute::getattr(rt, this, name)?;
    call::call(rt, function, args, Value::NONE)
}
fn attr(rt: &mut Rt, this: Value, name: &str) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    attribute::getattr(rt, this, name)
}
fn array(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    let data = bytes::from_bytes(rt, data)?;
    let ty = rt.ty(BuiltinType::ByteArray).value(rt);
    call::call(rt, ty, &[data], Value::NONE)
}
fn cast(rt: &mut Rt, view: Value, format: &str, shape: Option<Value>) -> PyResult<Value> {
    let format = string::from_str(rt, format)?;
    if let Some(shape) = shape {
        method(rt, view, "cast", &[format, shape])
    } else {
        method(rt, view, "cast", &[format])
    }
}

#[test]
fn scoped_native_guard_roots_and_mutates_storage_then_releases_exports() {
    let mut runtime = support::Runtime::new();
    let result = array(&mut runtime, b"abc");
    let source = runtime.ok(result);
    {
        let result = buffer::get(&mut runtime, source, BufferFlags::WRITABLE);
        let mut guard = result.expect("writable guard");
        assert_eq!(guard.shape(), &[3]);
        assert_eq!(guard.format(), "B");
        guard.as_mut_slice().expect("contiguous writable bytes")[1] = b'x';
        assert_eq!(guard.as_slice(), Some(b"axc".as_slice()));
    }
    let result = method(
        &mut runtime,
        source,
        "append",
        &[Value::int(100).expect("small int")],
    );
    runtime.ok(result);
    assert_eq!(bytes::as_vec(source), Some(b"axcd".to_vec()));
    let result = buffer::with_bytes(&mut runtime, source, |data| data.to_vec());
    assert_eq!(runtime.ok(result), b"axcd");
    let bad = string::from_str(&mut runtime, "text");
    let bad = runtime.ok(bad);
    let result = buffer::to_vec(&mut runtime, bad);
    runtime.expect_err(result, Exc::TypeError);
}

#[test]
fn shared_views_pin_bytearray_until_last_release_and_native_exports_block_view_release() {
    let mut runtime = support::Runtime::new();
    let result = array(&mut runtime, b"abcd");
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = slice::new(
        &mut runtime,
        Value::NONE,
        Value::NONE,
        Value::int(2).expect("small int"),
    );
    let key = runtime.ok(result);
    let result = container::getitem(&mut runtime, view, key);
    let child = runtime.ok(result);
    let result = method(
        &mut runtime,
        source,
        "append",
        &[Value::int(1).expect("small int")],
    );
    runtime.expect_err(result, Exc::BufferError);
    let result = method(&mut runtime, view, "release", &[]);
    runtime.ok(result);
    let result = method(&mut runtime, source, "clear", &[]);
    runtime.expect_err(result, Exc::BufferError);
    let result = buffer::to_vec(&mut runtime, child);
    assert_eq!(runtime.ok(result), b"ac");
    let result = method(
        &mut runtime,
        child,
        "__buffer__",
        &[Value::int(284).expect("small int")],
    );
    let export = runtime.ok(result);
    let result = method(&mut runtime, child, "release", &[]);
    runtime.expect_err(result, Exc::BufferError);
    let result = method(&mut runtime, child, "__release_buffer__", &[export]);
    runtime.ok(result);
    let result = method(&mut runtime, child, "release", &[]);
    runtime.ok(result);
    let result = method(
        &mut runtime,
        source,
        "append",
        &[Value::int(1).expect("small int")],
    );
    runtime.ok(result);
    assert_eq!(bytes::as_vec(source), Some(vec![b'a', b'b', b'c', b'd', 1]));
    let result = attr(&mut runtime, view, "obj");
    runtime.expect_err(result, Exc::ValueError);
}

#[test]
fn explicit_release_context_exit_and_operation_local_guards_unlock_immediately() {
    let mut runtime = support::Runtime::new();
    let result = array(&mut runtime, b"abc");
    let source = runtime.ok(result);
    let result = buffer::to_vec(&mut runtime, source);
    assert_eq!(runtime.ok(result), b"abc");
    let result = method(
        &mut runtime,
        source,
        "append",
        &[Value::int(100).expect("small int")],
    );
    runtime.ok(result);
    let result = buffer::with_bytes_rt(&mut runtime, source, |rt, data| {
        container::setitem(
            rt,
            source,
            Value::int(0).expect("small int"),
            Value::int(120).expect("small int"),
        )?;
        Ok(data.to_vec())
    });
    assert_eq!(runtime.ok(result), b"abcd");
    assert_eq!(bytes::as_vec(source), Some(b"xbcd".to_vec()));
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = method(&mut runtime, view, "release", &[]);
    runtime.ok(result);
    let result = method(
        &mut runtime,
        source,
        "append",
        &[Value::int(101).expect("small int")],
    );
    runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = method(&mut runtime, view, "__enter__", &[]);
    assert_eq!(runtime.ok(result), view);
    let result = method(
        &mut runtime,
        view,
        "__exit__",
        &[Value::NONE, Value::NONE, Value::NONE],
    );
    runtime.ok(result);
    let result = method(&mut runtime, source, "clear", &[]);
    runtime.ok(result);
    assert_eq!(bytes::as_vec(source), Some(Vec::new()));
}

#[test]
fn strided_slices_gather_and_overlap_assignments_snapshot_when_needed() {
    let mut runtime = support::Runtime::new();
    let result = array(&mut runtime, b"abcdef");
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = slice::new(
        &mut runtime,
        Value::NONE,
        Value::NONE,
        Value::int(-1).expect("small int"),
    );
    let reverse = runtime.ok(result);
    let result = container::getitem(&mut runtime, view, reverse);
    let reversed = runtime.ok(result);
    let result = buffer::to_vec(&mut runtime, reversed);
    assert_eq!(runtime.ok(result), b"fedcba");
    let result = container::setitem(&mut runtime, view, reverse, view);
    runtime.ok(result);
    assert_eq!(bytes::as_vec(source), Some(b"fedcba".to_vec()));
    let result = method(&mut runtime, reversed, "hex", &[]);
    assert_eq!(support::text(runtime.ok(result)), "616263646566");
    let result = buffer::with_bytes(&mut runtime, reversed, |data| data.to_vec());
    assert_eq!(runtime.ok(result), b"abcdef");
    let result = cast(&mut runtime, reversed, "B", None);
    runtime.expect_err(result, Exc::TypeError);
}

#[test]
fn casts_create_multidimensional_and_zero_dimensional_views() {
    let mut runtime = support::Runtime::new();
    let result = array(&mut runtime, &[0, 1, 2, 3, 4, 5]);
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = list::from_slice(
        &mut runtime,
        &[
            Value::int(2).expect("small int"),
            Value::int(3).expect("small int"),
        ],
    );
    let shape = runtime.ok(result);
    let result = cast(&mut runtime, view, "B", Some(shape));
    let matrix = runtime.ok(result);
    let result = attr(&mut runtime, matrix, "shape");
    let dimensions = runtime.ok(result);
    let dimensions = Gc::<tuple::Tuple>::exact(dimensions).expect("shape tuple");
    assert_eq!(tuple::len(dimensions), 2);
    assert_eq!(int::to_i64(tuple::item(dimensions, 0)), Some(2));
    assert_eq!(int::to_i64(tuple::item(dimensions, 1)), Some(3));
    let result = tuple::from_slice(
        &mut runtime,
        &[
            Value::int(1).expect("small int"),
            Value::int(2).expect("small int"),
        ],
    );
    let key = runtime.ok(result);
    let result = container::getitem(&mut runtime, matrix, key);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(5));
    let result = container::setitem(
        &mut runtime,
        matrix,
        key,
        Value::int(99).expect("small int"),
    );
    runtime.ok(result);
    assert_eq!(bytes::as_vec(source).expect("array")[5], 99);
    let result = method(&mut runtime, matrix, "tolist", &[]);
    let nested = runtime.ok(result);
    let result = objects::repr::repr(&mut runtime, nested);
    assert_eq!(support::text(runtime.ok(result)), "[[0, 1, 2], [3, 4, 99]]");
    let result = string::from_str(&mut runtime, "F");
    let order = runtime.ok(result);
    let result = method(&mut runtime, matrix, "tobytes", &[order]);
    assert_eq!(
        bytes::as_vec(runtime.ok(result)),
        Some(vec![0, 3, 1, 4, 2, 99])
    );
    let result = container::getitem(&mut runtime, matrix, Value::int(0).expect("small int"));
    runtime.expect_err(result, Exc::NotImplementedError);
    let result = bytes::from_bytes(&mut runtime, b"a");
    let one = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, one);
    let one = runtime.ok(result);
    let empty_shape = runtime.shared().consts.empty_tuple;
    let result = cast(&mut runtime, one, "B", Some(empty_shape));
    let scalar = runtime.ok(result);
    let result = container::getitem(&mut runtime, scalar, empty_shape);
    assert_eq!(int::to_i64(runtime.ok(result)), Some(97));
    let result = container::len(&mut runtime, scalar);
    runtime.expect_err(result, Exc::TypeError);
}

#[test]
fn native_scalar_formats_roundtrip_and_validate_value_ranges() {
    let mut runtime = support::Runtime::new();
    for (format, value) in [
        ("b", -128),
        ("B", 255),
        ("h", -32768),
        ("H", 65535),
        ("i", -2147483648),
        ("I", 4294967295),
        ("l", -7),
        ("L", 7),
        ("q", -7),
        ("Q", 7),
        ("n", -7),
        ("N", 7),
        ("P", 7),
    ] {
        let result = array(&mut runtime, &[0; 8]);
        let source = runtime.ok(result);
        let result = buffer::memoryview(&mut runtime, source);
        let view = runtime.ok(result);
        let result = cast(&mut runtime, view, format, None);
        let typed = runtime.ok(result);
        let result = int::from_i64(&mut runtime, value);
        let value = runtime.ok(result);
        let result = container::setitem(
            &mut runtime,
            typed,
            Value::int(0).expect("small int"),
            value,
        );
        runtime.ok(result);
        let result = container::getitem(&mut runtime, typed, Value::int(0).expect("small int"));
        assert_eq!(
            int::to_i64(runtime.ok(result)),
            int::to_i64(value),
            "format {format}"
        );
    }
    for format in ["e", "f", "d"] {
        let result = array(&mut runtime, &[0; 8]);
        let source = runtime.ok(result);
        let result = buffer::memoryview(&mut runtime, source);
        let view = runtime.ok(result);
        let result = cast(&mut runtime, view, format, None);
        let typed = runtime.ok(result);
        let result = container::setitem(
            &mut runtime,
            typed,
            Value::int(0).expect("small int"),
            Value::from_f64(1.5),
        );
        runtime.ok(result);
        let result = container::getitem(&mut runtime, typed, Value::int(0).expect("small int"));
        assert_eq!(runtime.ok(result).as_f64(), 1.5);
    }
    let result = array(&mut runtime, &[0]);
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = container::setitem(
        &mut runtime,
        view,
        Value::int(0).expect("small int"),
        Value::int(256).expect("small int"),
    );
    runtime.expect_err(result, Exc::ValueError);
    let result = cast(&mut runtime, view, "c", None);
    let chars = runtime.ok(result);
    let result = bytes::from_bytes(&mut runtime, b"x");
    let x = runtime.ok(result);
    let result = container::setitem(&mut runtime, chars, Value::int(0).expect("small int"), x);
    runtime.ok(result);
    let result = container::getitem(&mut runtime, chars, Value::int(0).expect("small int"));
    assert_eq!(bytes::as_vec(runtime.ok(result)), Some(b"x".to_vec()));
}

#[test]
fn equality_hash_count_index_and_anonymous_views_obey_python_rules() {
    let mut runtime = support::Runtime::new();
    let result = bytes::from_bytes(&mut runtime, b"abca");
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = hashing::hash(&mut runtime, view);
    let hash = runtime.ok(result);
    let result = hashing::hash(&mut runtime, source);
    assert_eq!(hash, runtime.ok(result));
    let result = method(
        &mut runtime,
        view,
        "count",
        &[Value::int(97).expect("small int")],
    );
    assert_eq!(int::to_i64(runtime.ok(result)), Some(2));
    let result = method(
        &mut runtime,
        view,
        "index",
        &[
            Value::int(97).expect("small int"),
            Value::int(1).expect("small int"),
        ],
    );
    assert_eq!(int::to_i64(runtime.ok(result)), Some(3));
    let result = method(
        &mut runtime,
        view,
        "index",
        &[Value::int(0).expect("small int")],
    );
    runtime.expect_err(result, Exc::ValueError);
    let result = method(&mut runtime, view, "release", &[]);
    runtime.ok(result);
    let result = hashing::hash(&mut runtime, view);
    assert_eq!(runtime.ok(result), hash);
    let result = compare::rich_compare(&mut runtime, view, source, objects::RichOp::Eq);
    assert_eq!(runtime.ok(result), Value::FALSE);
    let result = array(&mut runtime, b"abc");
    let scratch = runtime.ok(result);
    let result = buffer::anonymous_memoryview(&mut runtime, scratch);
    let hidden = runtime.ok(result);
    let result = attr(&mut runtime, hidden, "obj");
    assert_eq!(runtime.ok(result), Value::NONE);
    let result = container::setitem(
        &mut runtime,
        hidden,
        Value::int(0).expect("small int"),
        Value::int(120).expect("small int"),
    );
    runtime.ok(result);
    assert_eq!(bytes::as_vec(scratch), Some(b"xbc".to_vec()));
    let result = method(
        &mut runtime,
        scratch,
        "append",
        &[Value::int(0).expect("small int")],
    );
    runtime.expect_err(result, Exc::BufferError);
}

fn release_and_resize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let view = attr(rt, this, "view")?;
    method(rt, view, "release", &[])?;
    let source = attr(rt, this, "source")?;
    match method(rt, source, "append", &[Value::int(88).expect("small int")]) {
        Err(_) if rt.catch(Exc::BufferError) => {}
        result => {
            result?;
        }
    }
    Ok(Value::int(0).expect("small int"))
}
static RELEASING_INDEX: MethodDef =
    MethodDef::method("__index__", NativeFn::NoArgs(release_and_resize));

fn releasing_index(rt: &mut Rt, view: Value, source: Value) -> PyResult<Value> {
    let name = string::from_str(rt, "ReleasingIndex")?;
    let object = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[object])?;
    let namespace = dict::new(rt)?;
    let metatype = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    let owner = Gc::<Type>::downcast(class).expect("class");
    let index = descr::from_method_def(rt, owner, &RELEASING_INDEX)?;
    let name = string::from_str(rt, "__index__")?;
    attribute::setattr(rt, class, name, index)?;
    let result = call::call(rt, class, &[], Value::NONE)?;
    for (name, value) in [("view", view), ("source", source)] {
        let name = string::from_str(rt, name)?;
        attribute::setattr(rt, result, name, value)?;
    }
    Ok(result)
}

#[test]
fn index_callbacks_can_release_and_resize_without_dangling_buffer_access() {
    let mut runtime = support::Runtime::new();
    let result = array(&mut runtime, b"abc");
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = releasing_index(&mut runtime, view, source);
    let index = runtime.ok(result);
    let result = container::getitem(&mut runtime, view, index);
    runtime.expect_err(result, Exc::ValueError);
    assert_eq!(bytes::as_vec(source), Some(b"abcX".to_vec()));

    let result = array(&mut runtime, b"abc");
    let source = runtime.ok(result);
    let result = buffer::memoryview(&mut runtime, source);
    let view = runtime.ok(result);
    let result = releasing_index(&mut runtime, view, source);
    let index = runtime.ok(result);
    let result = slice::new(&mut runtime, index, Value::NONE, Value::NONE);
    let slice = runtime.ok(result);
    let result = container::getitem(&mut runtime, view, slice);
    let derived = runtime.ok(result);
    assert_eq!(bytes::as_vec(source), Some(b"abc".to_vec()));
    let result = buffer::to_vec(&mut runtime, derived);
    assert_eq!(runtime.ok(result), b"abc");
    let result = attr(&mut runtime, derived, "obj");
    assert_eq!(runtime.ok(result), source);
}

struct Payload {
    values: Vec<Value>,
    dropped: Rc<Cell<usize>>,
}
// SAFETY: all stored Values are traced, and Drop touches only the independent Rust counter.
unsafe impl NativeObject for Payload {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&self.values);
    }
    fn external_bytes(&self) -> usize {
        self.values.capacity() * size_of::<Value>()
    }
}
impl Drop for Payload {
    fn drop(&mut self) {
        self.dropped.set(self.dropped.get() + 1);
    }
}
struct Other;
// SAFETY: no references or destructor effects.
unsafe impl NativeObject for Other {}

#[test]
fn native_inline_payload_roots_rust_containers_checks_type_and_drops_once() {
    let dropped = Rc::new(Cell::new(0));
    {
        let mut runtime = support::Runtime::new();
        let result = string::from_str(&mut runtime, "native payload owns this string");
        let text = runtime.ok(result);
        let spec = typeops::StaticTypeSpec {
            name: "NativePayload",
            module: "tests",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: &[],
        };
        let result = typeops::new_static_type(&mut runtime, &spec, &[]);
        let ty = runtime.ok(result);
        let result = native::alloc(
            &mut runtime,
            ty,
            Payload {
                values: vec![text],
                dropped: Rc::clone(&dropped),
            },
        );
        let value = runtime.ok(result);
        assert!(native::get::<Other>(&value).is_none());
        let payload = native::get::<Payload>(&value).expect("checked native payload");
        runtime.collect();
        let stored = payload.values[0];
        assert_eq!(
            Gc::<Str>::downcast(stored)
                .expect("rooted stored str")
                .to_string(),
            "native payload owns this string"
        );
        runtime.verify_heap();
        assert_eq!(dropped.get(), 0);
    }
    assert_eq!(dropped.get(), 1);
}

#[test]
fn a_detached_view_pins_and_roots_its_exporter_until_released() {
    let mut runtime = support::Runtime::new();
    let result = array(&mut runtime, b"abcd");
    let source = runtime.ok(result);
    let result = buffer::get(&mut runtime, source, BufferFlags::WRITABLE);
    let pinned = result.expect("writable guard").detach();
    assert_eq!(pinned.nbytes(), 4);
    let mut raw = pinned.as_raw_mut().expect("writable contiguous bytes");
    // SAFETY: the view is pinned and no other slice of these bytes is in use.
    unsafe { raw.as_mut_slice()[0] = b'z' };
    let read = pinned.as_raw().expect("contiguous bytes");
    // SAFETY: the view is still pinned.
    assert_eq!(unsafe { read.as_slice() }, b"zbcd");
    let one = Value::int(1).expect("small int");
    let result = method(&mut runtime, source, "append", &[one]);
    runtime.expect_err(result, Exc::BufferError);
    pinned.release(&mut runtime);
    let result = method(&mut runtime, source, "append", &[one]);
    runtime.ok(result);
    assert_eq!(bytes::as_vec(source), Some(b"zbcd\x01".to_vec()));
}
