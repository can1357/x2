//! Numeric __getnewargs__ and representation-aware integer __sizeof__.

mod support;

use abi::Value;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, call, complex, descr,
    dict, float, int, string, typeops,
};

fn method(rt: &mut Rt, this: Value, name: &str) -> PyResult<Value> {
    let name = string::from_str(rt, name)?;
    let function = attribute::getattr(rt, this, name)?;
    call::call(rt, function, &[], Value::NONE)
}
fn seven_int(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    int::from_i64(rt, 7)
}
#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
const fn seven_float(_rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Ok(Value::from_f64(7.0))
}
fn seven_complex(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    complex::new(rt, 0.0, 7.0)
}
static INT_OVERRIDE: MethodDef = MethodDef::method("__int__", NativeFn::NoArgs(seven_int));
static FLOAT_OVERRIDE: MethodDef = MethodDef::method("__float__", NativeFn::NoArgs(seven_float));
static COMPLEX_OVERRIDE: MethodDef =
    MethodDef::method("__complex__", NativeFn::NoArgs(seven_complex));

fn subclass(rt: &mut Rt, base: BuiltinType, definition: &'static MethodDef) -> PyResult<Gc<Type>> {
    let name = string::from_str(rt, "NumberSubclass")?;
    let base = rt.ty(base).value(rt);
    let bases = tuple::from_slice(rt, &[base])?;
    let namespace = dict::new(rt)?;
    let metatype = rt.ty(BuiltinType::Type);
    let value = typeops::call_type(rt, metatype, &[name, bases, namespace], Value::NONE)?;
    let class = Gc::<Type>::downcast(value).expect("class");
    let function = descr::from_method_def(rt, class, definition)?;
    let name = string::from_str(rt, definition.name)?;
    attribute::setattr(rt, value, name, function)?;
    Ok(class)
}

#[test]
fn booleans_and_integers_reconstruct_with_exact_integer_arguments() {
    let mut runtime = support::Runtime::new();
    for source in [
        Value::FALSE,
        Value::TRUE,
        Value::int(0).expect("small int"),
        Value::int(-7).expect("small int"),
    ] {
        let result = method(&mut runtime, source, "__getnewargs__");
        let args = runtime.ok(result);
        let args = Gc::<Tuple>::exact(args).expect("argument tuple");
        assert_eq!(tuple::len(args), 1);
        let value = tuple::item(args, 0);
        assert!(value.is_int());
        assert_eq!(value.as_int(), source.as_int());
    }
    let result = int::from_str_radix(&mut runtime, "1267650600228229401496703205376", 10);
    let value = runtime.ok(result);
    let result = method(&mut runtime, value, "__getnewargs__");
    let args = runtime.ok(result);
    let args = Gc::<Tuple>::exact(args).expect("argument tuple");
    assert_eq!(
        int::decimal_text(tuple::item(args, 0)),
        "1267650600228229401496703205376"
    );
    let result = subclass(&mut runtime, BuiltinType::Int, &INT_OVERRIDE);
    let class = runtime.ok(result);
    let class_value = class.value(&runtime);
    let result = call::call(
        &mut runtime,
        class_value,
        &[Value::int(2).expect("small int")],
        Value::NONE,
    );
    let value = runtime.ok(result);
    let result = method(&mut runtime, value, "__getnewargs__");
    let args = runtime.ok(result);
    let args = Gc::<Tuple>::exact(args).expect("argument tuple");
    assert_eq!(tuple::item(args, 0), Value::int(2).expect("small int"));
}

#[test]
fn float_and_complex_arguments_use_stored_values_not_conversion_overrides() {
    let mut runtime = support::Runtime::new();
    let result = method(&mut runtime, Value::from_f64(-0.0), "__getnewargs__");
    let args = runtime.ok(result);
    let args = Gc::<Tuple>::exact(args).expect("argument tuple");
    assert_eq!(
        tuple::item(args, 0).as_f64().to_bits(),
        (-0.0_f64).to_bits()
    );
    let result = subclass(&mut runtime, BuiltinType::Float, &FLOAT_OVERRIDE);
    let class = runtime.ok(result);
    let class_value = class.value(&runtime);
    let result = call::call(
        &mut runtime,
        class_value,
        &[Value::from_f64(2.5)],
        Value::NONE,
    );
    let value = runtime.ok(result);
    let result = method(&mut runtime, value, "__getnewargs__");
    let args = runtime.ok(result);
    let args = Gc::<Tuple>::exact(args).expect("argument tuple");
    assert_eq!(tuple::item(args, 0).as_f64(), 2.5);
    assert_eq!(float::value_of(&runtime, value), 2.5);
    let result = subclass(&mut runtime, BuiltinType::Complex, &COMPLEX_OVERRIDE);
    let class = runtime.ok(result);
    let class_value = class.value(&runtime);
    let result = call::call(
        &mut runtime,
        class_value,
        &[Value::from_f64(2.0), Value::from_f64(3.0)],
        Value::NONE,
    );
    let value = runtime.ok(result);
    let result = method(&mut runtime, value, "__getnewargs__");
    let args = runtime.ok(result);
    let args = Gc::<Tuple>::exact(args).expect("argument tuple");
    assert_eq!(tuple::len(args), 2);
    assert_eq!(tuple::item(args, 0).as_f64(), 2.0);
    assert_eq!(tuple::item(args, 1).as_f64(), 3.0);
}

#[test]
fn integer_size_counts_its_actual_tag_or_heap_and_external_storage() {
    let mut runtime = support::Runtime::new();
    for value in [
        Value::FALSE,
        Value::TRUE,
        Value::int(0).expect("small int"),
        Value::int(Value::INT_MAX).expect("immediate bound"),
    ] {
        let result = method(&mut runtime, value, "__sizeof__");
        assert_eq!(
            int::to_i64(runtime.ok(result)),
            Some(size_of::<Value>() as i64)
        );
    }
    // 2**100 fits `i128`: stored inline, so only the heap object counts.
    let result = int::from_str_radix(&mut runtime, "1267650600228229401496703205376", 10);
    let value = runtime.ok(result);
    let result = method(&mut runtime, value, "__sizeof__");
    let size = runtime.ok(result);
    assert_eq!(
        int::to_i64(size).expect("small allocation") as usize,
        typeops::allocation_size(&runtime, value)
    );
    // 2**200's limbs are part of the object, not an external allocation.
    let result = int::from_str_radix(
        &mut runtime,
        "1606938044258990275541962092341162602522202993782792835301376",
        10,
    );
    let value = runtime.ok(result);
    let result = method(&mut runtime, value, "__sizeof__");
    let size = runtime.ok(result);
    assert_eq!(
        int::to_i64(size).expect("inline allocation") as usize,
        typeops::allocation_size(&runtime, value)
    );

    // 2**70000 is past the 65408-bit inline limb limit: its digits are an external allocation.
    let digits = format!("1{}", "0".repeat(17500));
    let result = int::from_str_radix(&mut runtime, &digits, 16);
    let value = runtime.ok(result);
    let result = method(&mut runtime, value, "__sizeof__");
    assert!(
        int::to_i64(runtime.ok(result)).expect("external allocation") as usize
            > typeops::allocation_size(&runtime, value)
    );
}
