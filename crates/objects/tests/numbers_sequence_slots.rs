//! Native sequence-slot declarations versus ordinary Python arithmetic methods.

mod support;

use abi::Value;
use gc::Tracer;
use objects::native::{self, NativeObject};
use objects::{
    BinOp, BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute,
    call, descr, dict, list, number, string, tuple, typeops,
};

struct NativeSequence(Vec<Value>);
// SAFETY: all elements are traced and dropping Vec<Value> touches no other GC object.
unsafe impl NativeObject for NativeSequence {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&self.0);
    }
    fn external_bytes(&self) -> usize {
        self.0.capacity() * size_of::<Value>()
    }
}

fn repeat(rt: &mut Rt, this: Value, count: Value) -> PyResult<Value> {
    let count = number::index_isize(rt, count, Some(Exc::OverflowError))?.max(0) as usize;
    let source = native::get::<NativeSequence>(&this).expect("native receiver");
    let length = source
        .0
        .len()
        .checked_mul(count)
        .ok_or_else(|| rt.raise(Exc::MemoryError, ""))?;
    let mut values = Vec::new();
    values
        .try_reserve_exact(length)
        .map_err(|_| rt.raise(Exc::MemoryError, ""))?;
    for _ in 0..count {
        values.extend_from_slice(&source.0);
    }
    let ty = rt.type_of(this);
    native::alloc(rt, ty, NativeSequence(values))
}
fn concat(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    let Some(right) = native::get::<NativeSequence>(&other) else {
        return Err(rt.raise(
            Exc::TypeError,
            format_args!(
                "can only concatenate NativeSequence (not \"{}\") to NativeSequence",
                rt.type_name(other)
            ),
        ));
    };
    let left = native::get::<NativeSequence>(&this).expect("native receiver");
    let mut values = left.0.clone();
    values.extend_from_slice(&right.0);
    let ty = rt.type_of(this);
    native::alloc(rt, ty, NativeSequence(values))
}
static SEQUENCE_METHODS: &[MethodDef] = &[
    MethodDef::method("__mul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
    MethodDef::method("__rmul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
    MethodDef::method("__imul__", NativeFn::OneArg(repeat)).as_sequence_slot(),
    MethodDef::method("__add__", NativeFn::OneArg(concat)).as_sequence_slot(),
    MethodDef::method("__iadd__", NativeFn::OneArg(concat)).as_sequence_slot(),
];

fn native_type(rt: &mut Rt) -> PyResult<Gc<Type>> {
    // Deliberately no pattern-matching SEQUENCE flag: declarations are independent.
    typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "NativeSequence",
            module: "tests",
            doc: None,
            layout: native::layout(0),
            flags: TypeFlags::BASE_TYPE,
            methods: SEQUENCE_METHODS,
        },
        &[],
    )
}
fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let callable = attribute::getattr(rt, this, name)?;
    call::call(rt, callable, args, Value::NONE)
}
fn subclass(rt: &mut Rt, base: Gc<Type>, name: &str) -> PyResult<Gc<Type>> {
    let name = string::from_str(rt, name)?;
    let base = base.value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let namespace = dict::new(rt)?;
    let metatype = rt.ty(BuiltinType::Type);
    let result = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    Ok(Gc::<Type>::downcast(result).expect("class"))
}
fn install(rt: &mut Rt, class: Gc<Type>, def: &'static MethodDef) -> PyResult<()> {
    let method = descr::from_method_def(rt, class, def)?;
    let name = string::from_str(rt, def.name)?;
    let class = class.value(rt);
    attribute::setattr(rt, class, name, method)
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn operand(_rt: &mut Rt, _this: Value, other: Value) -> PyResult<Value> {
    Ok(other)
}
fn item(rt: &mut Rt, _this: Value, _index: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::IndexError, ""))
}
fn user_error(rt: &mut Rt, _this: Value, _other: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::TypeError, "user addition failed"))
}
static MUL: MethodDef = MethodDef::method("__mul__", NativeFn::OneArg(operand));
static RMUL: MethodDef = MethodDef::method("__rmul__", NativeFn::OneArg(operand));
static ADD: MethodDef = MethodDef::method("__add__", NativeFn::OneArg(operand));
static RADD: MethodDef = MethodDef::method("__radd__", NativeFn::OneArg(operand));
static GETITEM: MethodDef = MethodDef::method("__getitem__", NativeFn::OneArg(item));
static ADD_ERROR: MethodDef = MethodDef::method("__add__", NativeFn::OneArg(user_error));
static IADD_ERROR: MethodDef = MethodDef::method("__iadd__", NativeFn::OneArg(user_error));

#[test]
fn marked_native_repeat_uses_sequence_operator_errors_but_direct_dunder_keeps_its_error() {
    let mut runtime = support::Runtime::new();
    let result = native_type(&mut runtime);
    let ty = runtime.ok(result);
    assert!(number::has_sequence_concat(ty));
    assert!(!ty.has_flags(TypeFlags::SEQUENCE));
    let result = native::alloc(
        &mut runtime,
        ty,
        NativeSequence(vec![Value::int(1).expect("small int")]),
    );
    let source = runtime.ok(result);
    for (left, right) in [
        (source, Value::from_f64(1.5)),
        (Value::from_f64(1.5), source),
    ] {
        let result = number::binary_op(&mut runtime, BinOp::Mul, left, right);
        assert!(result.is_err());
        assert_eq!(
            support::describe_pending(&runtime),
            "TypeError: can't multiply sequence by non-int of type 'float'"
        );
        runtime.clear_exception();
    }
    let result = method(&mut runtime, source, "__mul__", &[Value::from_f64(1.5)]);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: 'float' object cannot be interpreted as an integer"
    );
    runtime.clear_exception();
    let result = number::binary_op(
        &mut runtime,
        BinOp::Mul,
        Value::int(3).expect("small int"),
        source,
    );
    let repeated = runtime.ok(result);
    let repeated = native::get::<NativeSequence>(&repeated).expect("native repeated result");
    assert_eq!(repeated.0, [Value::int(1).expect("small int"); 3]);
    let result = subclass(&mut runtime, ty, "Inherited");
    let child = runtime.ok(result);
    assert!(number::has_sequence_concat(child));
    let result = native::alloc(
        &mut runtime,
        child,
        NativeSequence(vec![Value::int(2).expect("small int")]),
    );
    let inherited = runtime.ok(result);
    let result = number::sequence_repeat(&mut runtime, inherited, 2);
    let repeated = runtime.ok(result);
    assert_eq!(
        native::get::<NativeSequence>(&repeated)
            .expect("inherited payload")
            .0
            .len(),
        2
    );
    let result = list::from_slice(&mut runtime, &[]);
    let other = runtime.ok(result);
    let result = number::sequence_concat(&mut runtime, source, other);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: can only concatenate NativeSequence (not \"list\") to NativeSequence"
    );
    runtime.clear_exception();
}

#[test]
fn reflected_or_forward_python_overrides_activate_the_inherited_numeric_wrapper() {
    let mut runtime = support::Runtime::new();
    let base = runtime.ty(BuiltinType::List);
    let result = subclass(&mut runtime, base, "Forward");
    let forward = runtime.ok(result);
    let result = install(&mut runtime, forward, &MUL);
    runtime.ok(result);
    let class = forward.value(&runtime);
    let result = call::call(&mut runtime, class, &[], Value::NONE);
    let value = runtime.ok(result);
    let result = number::binary_op(&mut runtime, BinOp::Mul, value, Value::from_f64(1.5));
    assert_eq!(runtime.ok(result).as_f64(), 1.5);
    let result = number::binary_op(&mut runtime, BinOp::Mul, Value::from_f64(1.5), value);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: 'float' object cannot be interpreted as an integer"
    );
    runtime.clear_exception();
    let result = subclass(&mut runtime, base, "Reflected");
    let reflected = runtime.ok(result);
    let result = install(&mut runtime, reflected, &RMUL);
    runtime.ok(result);
    let result = install(&mut runtime, reflected, &RADD);
    runtime.ok(result);
    let class = reflected.value(&runtime);
    let result = call::call(&mut runtime, class, &[], Value::NONE);
    let value = runtime.ok(result);
    let result = number::binary_op(&mut runtime, BinOp::Mul, Value::from_f64(1.5), value);
    assert_eq!(runtime.ok(result).as_f64(), 1.5);
    let result = number::binary_op(&mut runtime, BinOp::Mul, value, Value::from_f64(1.5));
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: 'float' object cannot be interpreted as an integer"
    );
    runtime.clear_exception();
    assert!(number::has_sequence_concat(reflected));
    let result = number::sequence_concat(&mut runtime, value, Value::int(1).expect("small int"));
    runtime.expect_err(result, Exc::TypeError);
}

#[test]
fn abstract_sequence_fallback_checks_both_operands_and_preserves_user_typeerrors() {
    let mut runtime = support::Runtime::new();
    let base = runtime.ty(BuiltinType::Object);
    let result = subclass(&mut runtime, base, "OnlyNumber");
    let class = runtime.ok(result);
    let result = install(&mut runtime, class, &ADD);
    runtime.ok(result);
    let result = install(&mut runtime, class, &MUL);
    runtime.ok(result);
    let result = install(&mut runtime, class, &RMUL);
    runtime.ok(result);
    let class_value = class.value(&runtime);
    let result = call::call(&mut runtime, class_value, &[], Value::NONE);
    let value = runtime.ok(result);
    let result = number::binary_op(&mut runtime, BinOp::Mul, value, Value::from_f64(1.5));
    assert_eq!(runtime.ok(result).as_f64(), 1.5);
    let result = list::from_slice(&mut runtime, &[]);
    let list = runtime.ok(result);
    let result = number::sequence_concat(&mut runtime, value, list);
    assert!(result.is_err());
    assert_eq!(
        support::describe_pending(&runtime),
        "TypeError: 'OnlyNumber' object can't be concatenated"
    );
    runtime.clear_exception();
    let result = install(&mut runtime, class, &GETITEM);
    runtime.ok(result);
    let result = number::sequence_concat(&mut runtime, value, list);
    assert_eq!(runtime.ok(result), list);
    let result = number::sequence_concat(&mut runtime, value, Value::int(1).expect("small int"));
    runtime.expect_err(result, Exc::TypeError);
    let result = number::sequence_repeat(&mut runtime, value, 3);
    assert_eq!(runtime.ok(result), Value::int(3).expect("small int"));
    let result = install(&mut runtime, class, &ADD_ERROR);
    runtime.ok(result);
    let result = install(&mut runtime, class, &IADD_ERROR);
    runtime.ok(result);
    for inplace in [false, true] {
        let result = if inplace {
            number::sequence_inplace_concat(&mut runtime, value, list)
        } else {
            number::sequence_concat(&mut runtime, value, list)
        };
        assert!(result.is_err());
        assert_eq!(
            support::describe_pending(&runtime),
            "TypeError: user addition failed"
        );
        runtime.clear_exception();
    }
}
