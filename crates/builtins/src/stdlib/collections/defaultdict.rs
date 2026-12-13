//! `defaultdict` retains the real dict storage family and inherited dict behavior.

use super::*;
use objects::{TypeFlags, repr, string, typeops};

const FACTORY: usize = 0;

/// Installs a static dictionary subclass with one traced factory field.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Dict);
    let mut layout = base.layout();
    layout.fields += 1;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "defaultdict",
            module: "collections",
            doc: Some(
                "defaultdict(default_factory=None, /, [...]) --> dict with default factory\n\nThe default factory is called without arguments to produce\na new value when a key is not present, in __getitem__ only.\nA defaultdict compares equal to a dict with the same items.\nAll remaining arguments are treated the same as if they were\npassed to the dict constructor, including keyword arguments.\n",
            ),
            layout,
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[base],
    )?;
    vm.register_type(&DEFAULTDICT, ty);
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "defaultdict", value)
}

fn factory_value(rt: &Rt, this: Value) -> Value {
    let value = field(rt, this, FACTORY);
    if value == Value::UNBOUND {
        Value::NONE
    } else {
        value
    }
}

fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    let factory = if positional == 0 {
        Value::NONE
    } else {
        args[0]
    };
    if !factory.is_none() && !factory.is_func() && rt.type_of(factory).slot(Slot::Call).is_none() {
        return Err(rt.raise(Exc::TypeError, "first argument must be callable or None"));
    }
    set(rt, this, FACTORY, factory);
    let args = if positional == 0 { args } else { &args[1..] };
    base_call(rt, BuiltinType::Dict, Slot::Init, this, args, names)
}

fn factory(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(factory_value(rt, this))
}
fn set_factory(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    set(rt, this, FACTORY, value.unwrap_or(Value::NONE));
    Ok(())
}
fn missing(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let factory = factory_value(rt, this);
    if factory.is_none() {
        return Err(rt.raise(Exc::KeyError, key));
    }
    let value = match direct_factory(rt, factory) {
        Some((class, construct)) => construct(rt, class, &[])?,
        None => call::call(rt, factory, &[], Value::NONE)?,
    };
    // 3.14 uses dict.setdefault: a factory that inserts this key wins over its return
    // value, and an overridden __setitem__ must not run.
    let storage =
        Gc::<dict::Dict>::downcast(this).expect("defaultdict descriptor checked receiver");
    dict::setdefault(rt, storage, key, value)
}
/// [`missing`] from a trace: a factory that is a static class whose call without arguments
/// runs no Python (`int`, `list`, …), an unwatched table and a key that hashes and compares
/// without Python.
fn trace_missing(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> Option<PyResult<Value>> {
    let &[key] = args else {
        return None;
    };
    if !names.is_none() {
        return None;
    }
    let (class, construct) = direct_factory(rt, factory_value(rt, this))
        .filter(|(class, _)| class.has_flags(TypeFlags::IMMUTABLE))?;
    let storage = Gc::<dict::Dict>::downcast(this)?;
    if dict::watchers(storage) != 0 {
        return None;
    }
    if class == rt.ty(BuiltinType::Int) {
        return dict::setdefault_fast(rt, storage, key, Value::int(0).expect("zero fits"));
    }
    dict::lookup_fast(rt, storage, key)?;
    Some(construct(rt, class, &[]).and_then(|value| dict::setdefault(rt, storage, key, value)))
}

#[inline(always)]
fn has_int_factory(rt: &Rt, dict: Gc<dict::Dict>) -> bool {
    // SAFETY: a defaultdict instance exists only after bootstrap installed every builtin type.
    let int_type = unsafe { rt.ty_unchecked(BuiltinType::Int) }.value(rt);
    dict.fields().get(FACTORY) == int_type
}

fn accepts_increment(rt: &Rt, this: Value) -> bool {
    Gc::<dict::Dict>::downcast(this).is_some_and(|dict| has_int_factory(rt, dict))
}

fn trace_increment(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[key] = args else { return None };
    let dict = Gc::<dict::Dict>::downcast(this)?;
    if !names.is_none() || !has_int_factory(rt, dict) {
        return None;
    }
    dict::increment_counter(rt, dict, key)
}
fn trace_insert_one(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let &[key] = args else { return None };
    let dict = Gc::<dict::Dict>::downcast(this)?;
    if !names.is_none() || !has_int_factory(rt, dict) {
        return None;
    }
    dict::insert_counter_one(rt, dict, key)
}
/// The factory's direct constructor when it is a class the interpreter's `CALL_BUILTIN_TYPE`
/// step constructs without the generic call protocol (`typeops::direct_construct`).
fn direct_factory(rt: &Rt, factory: Value) -> Option<(Gc<Type>, typeops::DirectConstruct)> {
    let class = Gc::<Type>::downcast(factory)?;
    Some((class, typeops::direct_construct(rt, class)?))
}
fn copy(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let factory = factory_value(rt, this);
    call::call(rt, class, &[factory, this], Value::NONE)
}
fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    // Dict recursion and factory recursion are independent in CPython: guarding
    // this whole function would incorrectly abbreviate nested defaultdicts.
    let values = base_call(rt, BuiltinType::Dict, Slot::Repr, this, &[], Value::NONE)?;
    let factory = factory_value(rt, this);
    let rendered = rt.repr_guard(factory, |rt| repr::repr(rt, factory))?;
    let factory = match rendered {
        Some(value) => value,
        None => string::from_str(rt, "...")?,
    };
    let name = type_name(rt, this);
    let factory = Gc::<string::Str>::downcast(factory).expect("repr string");
    let values = Gc::<string::Str>::downcast(values).expect("dict repr string");
    let mut output = repr_start(name, string::len(factory) + string::len(values) + 2);
    append_text(&mut output, factory);
    output.extend([u32::from(','), u32::from(' ')]);
    append_text(&mut output, values);
    output.push(u32::from(')'));
    string::from_code_points(rt, &output)
}
fn merge(rt: &mut Rt, this: Value, other: Value, direction: Direction) -> PyResult<Value> {
    // `PyAnyDict_Check`: a dict or a frozendict, subclasses included.
    if dict::storage(other).is_none() {
        return Ok(Value::NOT_IMPLEMENTED);
    }
    let (first, second) = match direction {
        Direction::Forward => (this, other),
        Direction::Reflected => (other, this),
    };
    let base = registered(rt, &DEFAULTDICT);
    let owner = if objects::mro::is_subtype(rt.type_of(first), base) {
        first
    } else {
        this
    };
    let class = rt.type_of(owner).value(rt);
    let factory = factory_value(rt, owner);
    let result = call::call(rt, class, &[factory, first], Value::NONE)?;
    let target = Gc::<dict::Dict>::downcast(result)
        .ok_or_else(|| rt.raise(Exc::SystemError, "bad argument to internal function"))?;
    dict::update_mapping(rt, target, second)?;
    Ok(result)
}
enum Direction {
    Forward,
    Reflected,
}
fn union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    merge(rt, this, other, Direction::Forward)
}
fn reflected_union(rt: &mut Rt, this: Value, other: Value) -> PyResult<Value> {
    merge(rt, this, other, Direction::Reflected)
}
fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let class = rt.type_of(this).value(rt);
    let factory = factory_value(rt, this);
    let args = if factory.is_none() {
        rt.shared().consts.empty_tuple
    } else {
        tuple::from_slice(rt, &[factory])?
    };
    let name = intern::intern_static(rt, "items")?;
    let items = attribute::getattr(rt, this, name)?;
    let items = call::call(rt, items, &[], Value::NONE)?;
    let iterator = container::iter(rt, items)?;
    tuple::from_slice(rt, &[class, args, Value::NONE, Value::NONE, iterator])
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::getset("default_factory", factory, set_factory),
    MethodDef::method("__missing__", NativeFn::OneArg(missing))
        .with_trace(trace_missing)
        .with_dict_increment(objects::typeobj::DictIncrement {
            accepts: accepts_increment,
            run: trace_increment,
            miss: trace_insert_one,
        }),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("copy", NativeFn::NoArgs(copy)),
    MethodDef::method("__copy__", NativeFn::NoArgs(copy)),
    MethodDef::method("__or__", NativeFn::OneArg(union)),
    MethodDef::method("__ror__", NativeFn::OneArg(reflected_union)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(alias)),
];
