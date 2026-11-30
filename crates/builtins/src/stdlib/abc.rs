//! Native `ABCMeta` bookkeeping, weak registries and cache invalidation.

use core::ptr;

use abi::Value;
use objects::descr::NativeFunction;
use objects::dict::Dict;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, call,
    container, descr, dict, instance, int, intern, list, mro, number, set, string, tuple,
};
use vm::{TypeKey, VmThread};

/// Identity of the opaque per-ABC cache/registry object.
pub static ABC_DATA_TYPE: TypeKey = TypeKey::new("_abc_data");

const REGISTRY: usize = 0;
const POSITIVE: usize = 1;
const NEGATIVE: usize = 2;
const VERSION: usize = 3;

/// Creates `_abc` and its private data type; all mutable state is interpreter-local.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "_weakref")?;
    vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "_abc_data",
            module: "_abc",
            doc: Some("Internal state held by an ABC."),
            layout: instance::layout(4),
            flags: TypeFlags::NONE,
            methods: DATA_METHODS,
        },
        &[],
    )?;
    vm.register_type(&ABC_DATA_TYPE, ty);
    vm.set_quiet_weak_callback_check(is_remove_dead);
    set_token(&mut vm.rt, Value::int(0).expect("zero"))?;
    let module = crate::module::new(vm, "_abc")?;
    let doc = string::from_str(
        &mut vm.rt,
        "Module contains faster C implementation of abc.ABCMeta",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for def in FUNCTIONS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    Ok(module)
}

fn data_type(rt: &mut Rt) -> Gc<Type> {
    // SAFETY: native module functions receive the runtime of their VmThread.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(&ABC_DATA_TYPE)
        .expect("_abc initialized")
}

fn token(rt: &mut Rt) -> PyResult<Value> {
    let ty = data_type(rt);
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
    let key = intern::intern_static(rt, "_invalidation_counter")?;
    dict::getitem(rt, namespace, key)
}

fn set_token(rt: &mut Rt, value: Value) -> PyResult<()> {
    let ty = data_type(rt);
    let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
    let key = intern::intern_static(rt, "_invalidation_counter")?;
    dict::setitem(rt, namespace, key, value)
}

fn get(rt: &mut Rt, value: Value, name: &'static str) -> PyResult<Value> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr(rt, value, name)
}

fn get_opt(rt: &mut Rt, value: Value, name: &'static str) -> PyResult<Option<Value>> {
    let name = intern::intern_static(rt, name)?;
    attribute::getattr_opt(rt, value, name)
}

fn put(rt: &mut Rt, value: Value, name: &'static str, item: Value) -> PyResult<()> {
    let name = intern::intern_static(rt, name)?;
    attribute::setattr(rt, value, name, item)
}

fn method(rt: &mut Rt, value: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let callable = get(rt, value, name)?;
    call::call(rt, callable, args, Value::NONE)
}

fn data(rt: &mut Rt, cls: Value) -> PyResult<Value> {
    let value = get(rt, cls, "_abc_impl")?;
    // SAFETY: this runtime belongs to a VmThread.
    if !unsafe { VmThread::from_rt(rt) }.is_registered_exact(value, &ABC_DATA_TYPE) {
        return Err(rt.raise(Exc::TypeError, "_abc_impl is set to a wrong type"));
    }
    Ok(value)
}

fn field(rt: &Rt, data: Value, index: usize) -> Value {
    rt.fields(data).expect("ABC data fields").get(index)
}

fn store(rt: &Rt, data: Value, index: usize, value: Value) {
    rt.fields(data)
        .expect("ABC data fields")
        .set(rt, index, value);
}

/// Exact instances of these builtin types carry no attributes of their own and their types
/// define no `__isabstractmethod__`, so they are never abstract (the strings, numbers and
/// tuples a class namespace always holds: `__module__`, `__qualname__`, `__doc__`,
/// `__firstlineno__`, `__static_attributes__`, `__slots__`).
const NEVER_ABSTRACT: [BuiltinType; 6] = [
    BuiltinType::Str,
    BuiltinType::Int,
    BuiltinType::Bool,
    BuiltinType::Float,
    BuiltinType::Tuple,
    BuiltinType::Bytes,
];

fn is_abstract(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if value == Value::NONE || NEVER_ABSTRACT.iter().any(|&builtin| rt.is_exact(value, builtin)) {
        return Ok(false);
    }
    match get_opt(rt, value, "__isabstractmethod__")? {
        Some(value) => number::truthy(rt, value),
        None => Ok(false),
    }
}

fn as_list(rt: &mut Rt, iterable: Value) -> PyResult<Gc<list::List>> {
    let ty = rt.ty(BuiltinType::List).value(rt);
    let value = call::call(rt, ty, &[iterable], Value::NONE)?;
    Ok(Gc::<list::List>::downcast(value).expect("list constructor"))
}

fn item_pair(rt: &mut Rt, value: Value) -> PyResult<(Value, Value)> {
    if let Some(pair) = Gc::<tuple::Tuple>::downcast(value) {
        if tuple::len(pair) != 2 {
            return Err(rt.raise(Exc::TypeError, "items() returned item which size is not 2"));
        }
        return Ok((tuple::item(pair, 0), tuple::item(pair, 1)));
    }
    let pair = if let Some(pair) = Gc::<list::List>::downcast(value) {
        pair
    } else {
        let iterator = match container::iter(rt, value) {
            Ok(iterator) => iterator,
            Err(_) if rt.catch(Exc::TypeError) => {
                return Err(rt.raise(Exc::TypeError, "items() returned non-iterable"));
            }
            Err(error) => return Err(error),
        };
        as_list(rt, iterator)?
    };
    if list::len(pair) != 2 {
        return Err(rt.raise(Exc::TypeError, "items() returned item which size is not 2"));
    }
    Ok((
        list::item_at(pair, 0).expect("pair key"),
        list::item_at(pair, 1).expect("pair value"),
    ))
}

/// Whether `getattr(cls, '__dict__')` is the mapping proxy `type` gives over `cls`'s own
/// namespace: the metaclass resolves `__dict__` and `__getattribute__` to `type`'s.
fn standard_namespace(rt: &mut Rt, cls: Gc<Type>) -> PyResult<bool> {
    let meta = rt.type_of(cls.value(rt));
    let base = rt.ty(BuiltinType::Type);
    if meta == base {
        return Ok(true);
    }
    for name in ["__dict__", "__getattribute__"] {
        let name = intern::intern_static(rt, name)?;
        let name = Gc::<string::Str>::downcast(name).expect("interned names are strings");
        if mro::lookup(meta, name) != mro::lookup(base, name) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `cls.__dict__.items()` as a snapshot `[key0, value0, key1, value1, ...]`, taken before
/// `__isabstractmethod__` descriptors may change the namespace. A class whose `__dict__` is
/// `type`'s proxy is read straight from its namespace; any other goes through `items()`, as
/// CPython's `PyMapping_Items` does.
fn namespace_items(rt: &mut Rt, cls: Value) -> PyResult<Gc<list::List>> {
    let snapshot = list::from_slice(rt, &[])?;
    let snapshot = Gc::<list::List>::downcast(snapshot).expect("list");
    if let Some(ty) = Gc::<Type>::downcast(cls)
        && standard_namespace(rt, ty)?
    {
        let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(namespace, &mut cursor) {
            list::append(rt, snapshot, key)?;
            list::append(rt, snapshot, value)?;
        }
        return Ok(snapshot);
    }
    let namespace = get(rt, cls, "__dict__")?;
    let items = method(rt, namespace, "items", &[])?;
    let items = as_list(rt, items)?;
    let mut index = 0;
    while let Some(pair) = list::item_at(items, index) {
        let (key, value) = item_pair(rt, pair)?;
        list::append(rt, snapshot, key)?;
        list::append(rt, snapshot, value)?;
        index += 1;
    }
    Ok(snapshot)
}

fn compute_abstract_methods(rt: &mut Rt, cls: Value) -> PyResult<()> {
    let abstracts = set::new(rt)?;
    let target = Gc::<set::Set>::downcast(abstracts).expect("set");
    let items = namespace_items(rt, cls)?;
    let mut index = 0;
    while let (Some(key), Some(value)) = (list::item_at(items, index), list::item_at(items, index + 1)) {
        if is_abstract(rt, value)? {
            set::add(rt, target, key)?;
        }
        index += 2;
    }
    let bases = get(rt, cls, "__bases__")?;
    let bases = Gc::<tuple::Tuple>::downcast(bases)
        .ok_or_else(|| rt.raise(Exc::TypeError, "__bases__ is not tuple"))?;
    for index in 0..tuple::len(bases) {
        let base = tuple::item(bases, index);
        let Some(names) = get_opt(rt, base, "__abstractmethods__")? else {
            continue;
        };
        let names = container::iter(rt, names)?;
        while let Some(name) = container::next(rt, names)? {
            if let Some(value) = attribute::getattr_opt(rt, cls, name)?
                && is_abstract(rt, value)?
            {
                set::add(rt, target, name)?;
            }
        }
    }
    let frozen = rt.ty(BuiltinType::FrozenSet).value(rt);
    let abstracts = call::call(rt, frozen, &[abstracts], Value::NONE)?;
    put(rt, cls, "__abstractmethods__", abstracts)
}

/// A new ABC state. Its registry and caches start as `None` and become sets on their first
/// addition, as CPython's `_abc_data` creates them lazily; `_get_dump` returns copies, so the
/// difference is invisible.
fn new_data(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let state = instance::new(rt, ty)?;
    for index in [REGISTRY, POSITIVE, NEGATIVE] {
        store(rt, state, index, Value::NONE);
    }
    let version = token(rt)?;
    store(rt, state, VERSION, version);
    Ok(state)
}

fn data_new(rt: &mut Rt, cls: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let ty = Gc::<Type>::downcast(cls).expect("__new__ validates class");
    new_data(rt, ty)
}

static DATA_METHODS: &[MethodDef] = &[MethodDef::new(NativeFn::Keywords(data_new))];

fn abc_init(rt: &mut Rt, _: Value, cls: Value) -> PyResult<Value> {
    compute_abstract_methods(rt, cls)?;
    let ty = data_type(rt);
    let state = new_data(rt, ty)?;
    put(rt, cls, "_abc_impl", state)?;
    if let Some(ty) = Gc::<Type>::downcast(cls) {
        let namespace = Gc::<Dict>::downcast(ty.dict.get()).expect("type namespace");
        let key = intern::intern_static(rt, "__abc_tpflags__")?;
        if let Some(value) = dict::lookup(rt, namespace, key)? {
            dict::delitem(rt, namespace, key)?;
            if rt.is_exact(value, BuiltinType::Int) {
                let flags = int::to_i64(value).ok_or_else(|| {
                    rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C long",
                    )
                })? & 0x60;
                match flags {
                    96 => return Err(rt.raise(
                        Exc::TypeError,
                        "__abc_tpflags__ cannot be both Py_TPFLAGS_SEQUENCE and Py_TPFLAGS_MAPPING",
                    )),
                    32 => typeops::set_collection_flag(rt, ty, TypeFlags::SEQUENCE)?,
                    64 => typeops::set_collection_flag(rt, ty, TypeFlags::MAPPING)?,
                    _ => {}
                }
            }
        }
    }
    Ok(Value::NONE)
}

fn get_cache_token(rt: &mut Rt, _: Value) -> PyResult<Value> {
    token(rt)
}

fn remove_dead(rt: &mut Rt, set: Value, reference: Value) -> PyResult<Value> {
    if let Some(set) = super::weakref::deref(rt, set) {
        method(rt, set, "discard", &[reference])?;
    }
    Ok(Value::NONE)
}

static REMOVE_DEAD: MethodDef =
    MethodDef::method("_remove_dead_abc_ref", NativeFn::OneArg(remove_dead));

/// Whether `callback` is [`REMOVE_DEAD`], which only discards a dead reference from an ABC's
/// weak set ([`vm::VmThread::set_quiet_weak_callback_check`]).
fn is_remove_dead(callback: Value) -> bool {
    Gc::<NativeFunction>::downcast(callback)
        .is_some_and(|function| ptr::eq(function.def(), &REMOVE_DEAD))
}

fn weak_add(rt: &mut Rt, state: Value, index: usize, class: Value) -> PyResult<()> {
    let mut values = field(rt, state, index);
    if values == Value::NONE {
        values = set::new(rt)?;
        store(rt, state, index, values);
    }
    let owner = super::weakref::new_ref(rt, values, Value::NONE)?;
    let callback = descr::new_native_function(rt, &REMOVE_DEAD, owner)?;
    let reference = super::weakref::new_ref(rt, class, callback)?;
    set::add(
        rt,
        Gc::<set::Set>::downcast(values).expect("weak set"),
        reference,
    )
}

fn weak_contains(rt: &mut Rt, state: Value, index: usize, class: Value) -> PyResult<bool> {
    let values = field(rt, state, index);
    if values == Value::NONE || container::len(rt, values)? == 0 {
        return Ok(false);
    }
    let reference = super::weakref::new_ref(rt, class, Value::NONE)?;
    container::contains(rt, values, reference)
}

fn clear(rt: &mut Rt, state: Value, index: usize) -> PyResult<()> {
    let values = field(rt, state, index);
    if values == Value::NONE {
        return Ok(());
    }
    method(rt, values, "clear", &[])?;
    Ok(())
}

fn abc_register(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (cls, subclass) = (args[0], args[1]);
    let subtype = Gc::<Type>::downcast(subclass)
        .ok_or_else(|| rt.raise(Exc::TypeError, "Can only register classes"))?;
    if typeops::issubclass(rt, subclass, cls)? {
        return Ok(subclass);
    }
    if typeops::issubclass(rt, cls, subclass)? {
        return Err(rt.raise(Exc::RuntimeError, "Refusing to create an inheritance cycle"));
    }
    let state = data(rt, cls)?;
    weak_add(rt, state, REGISTRY, subclass)?;
    let previous = token(rt)?;
    let next = number::binary_op(
        rt,
        objects::BinOp::Add,
        previous,
        Value::int(1).expect("one"),
    )?;
    set_token(rt, next)?;
    if let Some(cls) = Gc::<Type>::downcast(cls) {
        let flag = cls.flags().intersection(typeops::COLLECTION_FLAGS);
        if flag != TypeFlags::NONE {
            typeops::set_collection_flag(rt, subtype, flag)?;
        }
    }
    Ok(subclass)
}

fn abc_subclasscheck(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (cls, subclass) = (args[0], args[1]);
    let subtype = Gc::<Type>::downcast(subclass)
        .ok_or_else(|| rt.raise(Exc::TypeError, "issubclass() arg 1 must be a class"))?;
    let state = data(rt, cls)?;
    if weak_contains(rt, state, POSITIVE, subclass)? {
        return Ok(Value::TRUE);
    }
    let current = token(rt)?;
    if field(rt, state, VERSION) != current {
        clear(rt, state, NEGATIVE)?;
        store(rt, state, VERSION, current);
    } else if weak_contains(rt, state, NEGATIVE, subclass)? {
        return Ok(Value::FALSE);
    }
    let result = method(rt, cls, "__subclasshook__", &[subclass])?;
    if result == Value::TRUE || result == Value::FALSE {
        weak_add(
            rt,
            state,
            if result == Value::TRUE {
                POSITIVE
            } else {
                NEGATIVE
            },
            subclass,
        )?;
        return Ok(result);
    }
    if result != Value::NOT_IMPLEMENTED {
        return Err(rt.raise(
            Exc::AssertionError,
            "__subclasshook__ must return either False, True, or NotImplemented",
        ));
    }
    if Gc::<Type>::downcast(cls).is_some_and(|base| mro::is_subtype(subtype, base)) {
        weak_add(rt, state, POSITIVE, subclass)?;
        return Ok(Value::TRUE);
    }
    // A direct virtual registration deliberately does not populate the positive cache.
    if weak_contains(rt, state, REGISTRY, subclass)? {
        return Ok(Value::TRUE);
    }
    let registered = field(rt, state, REGISTRY);
    let registry = if registered == Value::NONE {
        list::from_slice(rt, &[]).map(|list| Gc::<list::List>::downcast(list).expect("list"))?
    } else {
        as_list(rt, registered)?
    };
    let mut index = 0;
    while let Some(reference) = list::item_at(registry, index) {
        if let Some(base) = super::weakref::deref(rt, reference)
            && typeops::issubclass(rt, subclass, base)?
        {
            weak_add(rt, state, POSITIVE, subclass)?;
            return Ok(Value::TRUE);
        }
        index += 1;
    }
    let subclasses = method(rt, cls, "__subclasses__", &[])?;
    let subclasses = Gc::<list::List>::downcast(subclasses)
        .ok_or_else(|| rt.raise(Exc::TypeError, "__subclasses__() must return a list"))?;
    let mut index = 0;
    while let Some(base) = list::item_at(subclasses, index) {
        if typeops::issubclass(rt, subclass, base)? {
            weak_add(rt, state, POSITIVE, subclass)?;
            return Ok(Value::TRUE);
        }
        index += 1;
    }
    weak_add(rt, state, NEGATIVE, subclass)?;
    Ok(Value::FALSE)
}

fn abc_instancecheck(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (cls, instance) = (args[0], args[1]);
    let state = data(rt, cls)?;
    // An instance without `__class__` checks its type, as `isinstance` does (3.15).
    let declared = match get_opt(rt, instance, "__class__")? {
        Some(declared) => declared,
        None => rt.type_of(instance).value(rt),
    };
    if weak_contains(rt, state, POSITIVE, declared)? {
        return Ok(Value::TRUE);
    }
    let actual = rt.type_of(instance).value(rt);
    if actual == declared {
        let current = token(rt)?;
        if field(rt, state, VERSION) == current && weak_contains(rt, state, NEGATIVE, declared)? {
            return Ok(Value::FALSE);
        }
        return method(rt, cls, "__subclasscheck__", &[declared]);
    }
    let result = method(rt, cls, "__subclasscheck__", &[declared])?;
    if number::truthy(rt, result)? {
        Ok(result)
    } else {
        method(rt, cls, "__subclasscheck__", &[actual])
    }
}

fn get_dump(rt: &mut Rt, _: Value, cls: Value) -> PyResult<Value> {
    let state = data(rt, cls)?;
    let copy = |rt: &mut Rt, index| -> PyResult<Value> {
        let result = set::new(rt)?;
        let set = Gc::<set::Set>::downcast(result).expect("set");
        let values = field(rt, state, index);
        if values != Value::NONE {
            set::update(rt, set, values)?;
        }
        Ok(result)
    };
    let registry = copy(rt, REGISTRY)?;
    let positive = copy(rt, POSITIVE)?;
    let negative = copy(rt, NEGATIVE)?;
    let version = field(rt, state, VERSION);
    tuple::from_slice(rt, &[registry, positive, negative, version])
}

fn reset_registry(rt: &mut Rt, _: Value, cls: Value) -> PyResult<Value> {
    let state = data(rt, cls)?;
    clear(rt, state, REGISTRY)?;
    Ok(Value::NONE)
}

fn reset_caches(rt: &mut Rt, _: Value, cls: Value) -> PyResult<Value> {
    let state = data(rt, cls)?;
    clear(rt, state, POSITIVE)?;
    clear(rt, state, NEGATIVE)?;
    Ok(Value::NONE)
}

static FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("get_cache_token", NativeFn::NoArgs(get_cache_token)),
    MethodDef::method("_abc_init", NativeFn::OneArg(abc_init)),
    MethodDef::method(
        "_abc_register",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: abc_register,
        },
    ),
    MethodDef::method(
        "_abc_subclasscheck",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: abc_subclasscheck,
        },
    ),
    MethodDef::method(
        "_abc_instancecheck",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: abc_instancecheck,
        },
    ),
    MethodDef::method("_get_dump", NativeFn::OneArg(get_dump)),
    MethodDef::method("_reset_registry", NativeFn::OneArg(reset_registry)),
    MethodDef::method("_reset_caches", NativeFn::OneArg(reset_caches)),
];
