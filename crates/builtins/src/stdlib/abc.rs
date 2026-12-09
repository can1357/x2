//! Native `ABCMeta` bookkeeping, weak registries and cache invalidation.

use core::ptr;

use abi::Value;
use objects::descr::NativeFunction;
use objects::dict::Dict;
use objects::string::Str;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, TypeFlags, attribute,
    call, container, descr, dict, instance, int, intern, list, mro, number, set, string, tuple,
};
use vm::binding::Name;
use vm::{StateKey, TypeKey, VmThread};

/// Identity of the opaque per-ABC cache/registry object.
pub static ABC_DATA_TYPE: TypeKey = TypeKey::new("_abc_data");

/// The interpreter's invalidation counter (`get_cache_token()`).
static INVALIDATION_COUNTER: StateKey = StateKey::new("_abc.invalidation_counter");
/// The namespace of the `abc` module whose `ABCMeta` methods [`cached_check`] answers for.
static ABC_NAMESPACE: StateKey = StateKey::new("_abc.abc_namespace");
/// That module's `ABCMeta.__instancecheck__` function.
static INSTANCE_METHOD: StateKey = StateKey::new("_abc.instance_method");
/// That module's `ABCMeta.__subclasscheck__` function.
static SUBCLASS_METHOD: StateKey = StateKey::new("_abc.subclass_method");

static ABC_IMPL: Name = Name::new("_abc_impl");
static ABSTRACT_METHODS: Name = Name::new("__abstractmethods__");
static BASES: Name = Name::new("__bases__");
static CLASS: Name = Name::new("__class__");
static CLEAR: Name = Name::new("clear");
static DICT: Name = Name::new("__dict__");
static DISCARD: Name = Name::new("discard");
static IS_ABSTRACT: Name = Name::new("__isabstractmethod__");
static ITEMS: Name = Name::new("items");
static SUBCLASSCHECK: Name = Name::new("__subclasscheck__");
static SUBCLASSES: Name = Name::new("__subclasses__");
static SUBCLASSHOOK: Name = Name::new("__subclasshook__");
static INSTANCECHECK_GLOBAL: Name = Name::new("_abc_instancecheck");
static SUBCLASSCHECK_GLOBAL: Name = Name::new("_abc_subclasscheck");

const REGISTRY: usize = 0;
const POSITIVE: usize = 1;
const NEGATIVE: usize = 2;
const VERSION: usize = 3;
/// The first field of the recent table: [`RECENT_SLOTS`] pairs of a weak reference to a class
/// and the set (`REGISTRY`, `POSITIVE` or `NEGATIVE`) the class was last added to or found in.
/// A class has one slot, so the table names at most one set for it; an entry whose reference
/// died names nothing.
const RECENT: usize = 4;
const RECENT_SLOTS: usize = 8;
const FIELDS: usize = RECENT + 2 * RECENT_SLOTS;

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
            layout: instance::layout(FIELDS as u16),
            flags: TypeFlags::NONE,
            methods: DATA_METHODS,
        },
        &[],
    )?;
    vm.register_type(&ABC_DATA_TYPE, ty);
    vm.set_quiet_weak_callback_check(is_remove_dead);
    vm.set_state(&INVALIDATION_COUNTER, Value::int(0).expect("zero"));
    typeops::set_cached_check(cached_check);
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

fn token(rt: &Rt) -> Value {
    // SAFETY: this runtime belongs to a VmThread.
    unsafe { VmThread::from_rt_ref(rt) }.state(&INVALIDATION_COUNTER)
}

fn set_token(rt: &mut Rt, value: Value) {
    // SAFETY: this runtime belongs to a VmThread.
    unsafe { VmThread::from_rt(rt) }.set_state(&INVALIDATION_COUNTER, value);
}

/// This interpreter's interned `name`.
fn key(rt: &mut Rt, name: &'static Name) -> PyResult<Gc<Str>> {
    let name = name.get(rt)?;
    Ok(Gc::<Str>::exact(name).expect("names are exact strings"))
}

fn get(rt: &mut Rt, value: Value, name: &'static Name) -> PyResult<Value> {
    let name = name.get(rt)?;
    attribute::getattr(rt, value, name)
}

fn get_opt(rt: &mut Rt, value: Value, name: &'static Name) -> PyResult<Option<Value>> {
    let name = name.get(rt)?;
    attribute::getattr_opt(rt, value, name)
}

fn put(rt: &mut Rt, value: Value, name: &'static Name, item: Value) -> PyResult<()> {
    let name = name.get(rt)?;
    attribute::setattr(rt, value, name, item)
}

fn method(rt: &mut Rt, value: Value, name: &'static Name, args: &[Value]) -> PyResult<Value> {
    let callable = get(rt, value, name)?;
    call::call(rt, callable, args, Value::NONE)
}

fn data(rt: &mut Rt, cls: Value) -> PyResult<Value> {
    let value = get(rt, cls, &ABC_IMPL)?;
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
    match get_opt(rt, value, &IS_ABSTRACT)? {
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
    let namespace = get(rt, cls, &DICT)?;
    let items = method(rt, namespace, &ITEMS, &[])?;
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
    let bases = get(rt, cls, &BASES)?;
    let bases = Gc::<tuple::Tuple>::downcast(bases)
        .ok_or_else(|| rt.raise(Exc::TypeError, "__bases__ is not tuple"))?;
    for index in 0..tuple::len(bases) {
        let base = tuple::item(bases, index);
        let Some(names) = get_opt(rt, base, &ABSTRACT_METHODS)? else {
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
    put(rt, cls, &ABSTRACT_METHODS, abstracts)
}

/// A new ABC state. Its registry and caches start as `None` and become sets on their first
/// addition, as CPython's `_abc_data` creates them lazily; `_get_dump` returns copies, so the
/// difference is invisible.
fn new_data(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Value> {
    let state = instance::new(rt, ty)?;
    for index in 0..FIELDS {
        store(rt, state, index, Value::NONE);
    }
    store(rt, state, VERSION, token(rt));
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
    put(rt, cls, &ABC_IMPL, state)?;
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
    Ok(token(rt))
}

fn remove_dead(rt: &mut Rt, set: Value, reference: Value) -> PyResult<Value> {
    if let Some(set) = super::weakref::deref(rt, set) {
        method(rt, set, &DISCARD, &[reference])?;
    }
    Ok(Value::NONE)
}

static REMOVE_DEAD: MethodDef =
    MethodDef::method("_remove_dead_abc_ref", NativeFn::OneArg(remove_dead));

/// Whether `callback` is [`REMOVE_DEAD`], which only discards a dead reference from an ABC's
/// weak set ([`vm::VmThread::set_quiet_weak_callback_check`]).
fn is_remove_dead(callback: Value) -> bool {
    is_native(callback, &REMOVE_DEAD)
}

/// Whether `value` is the builtin function of `def`.
fn is_native(value: Value, def: &'static MethodDef) -> bool {
    Gc::<NativeFunction>::downcast(value).is_some_and(|function| ptr::eq(function.def(), def))
}

/// The recent-table slot of `class`: its reference field, followed by its set field.
fn recent_slot(class: Value) -> usize {
    let mixed = (class.id() as u64 >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    RECENT + 2 * (mixed >> (u64::BITS - RECENT_SLOTS.trailing_zeros())) as usize
}

/// A set index as the recent table stores it.
const fn set_tag(index: usize) -> Value {
    Value::int(index as i64).expect("a set index is a small int")
}

/// The set the recent table names for `class` (identity, through a live reference).
fn recent(rt: &Rt, state: Value, class: Value) -> Option<Value> {
    let fields = rt.fields(state).expect("ABC data fields");
    let slot = recent_slot(class);
    (super::weakref::deref(rt, fields.get(slot)) == Some(class)).then(|| fields.get(slot + 1))
}

/// Names set `index` for `class` in the recent table; `reference` is a reference to `class`.
fn remember(rt: &Rt, state: Value, index: usize, reference: Value, class: Value) {
    let fields = rt.fields(state).expect("ABC data fields");
    let slot = recent_slot(class);
    fields.set(rt, slot, reference);
    fields.set(rt, slot + 1, set_tag(index));
}

/// Drops the recent table's entries of set `index`.
fn forget(rt: &Rt, state: Value, index: usize) {
    let fields = rt.fields(state).expect("ABC data fields");
    for slot in (RECENT..FIELDS).step_by(2) {
        if fields.get(slot + 1) == set_tag(index) {
            fields.set(rt, slot, Value::NONE);
            fields.set(rt, slot + 1, Value::NONE);
        }
    }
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
    )?;
    remember(rt, state, index, reference, class);
    Ok(())
}

fn weak_contains(rt: &mut Rt, state: Value, index: usize, class: Value) -> PyResult<bool> {
    let values = field(rt, state, index);
    if values == Value::NONE || container::len(rt, values)? == 0 {
        return Ok(false);
    }
    let reference = super::weakref::new_ref(rt, class, Value::NONE)?;
    let found = container::contains(rt, values, reference)?;
    if found {
        remember(rt, state, index, reference, class);
    }
    Ok(found)
}

fn clear(rt: &mut Rt, state: Value, index: usize) -> PyResult<()> {
    forget(rt, state, index);
    let values = field(rt, state, index);
    if values == Value::NONE {
        return Ok(());
    }
    method(rt, values, &CLEAR, &[])?;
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
    let previous = token(rt);
    let next = number::binary_op(
        rt,
        objects::BinOp::Add,
        previous,
        Value::int(1).expect("one"),
    )?;
    set_token(rt, next);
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
    let current = token(rt);
    if field(rt, state, VERSION) != current {
        clear(rt, state, NEGATIVE)?;
        store(rt, state, VERSION, current);
    } else if weak_contains(rt, state, NEGATIVE, subclass)? {
        return Ok(Value::FALSE);
    }
    let result = method(rt, cls, &SUBCLASSHOOK, &[subclass])?;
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
    let subclasses = method(rt, cls, &SUBCLASSES, &[])?;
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
    let declared = match get_opt(rt, instance, &CLASS)? {
        Some(declared) => declared,
        None => rt.type_of(instance).value(rt),
    };
    if weak_contains(rt, state, POSITIVE, declared)? {
        return Ok(Value::TRUE);
    }
    let actual = rt.type_of(instance).value(rt);
    if actual == declared {
        let current = token(rt);
        if field(rt, state, VERSION) == current && weak_contains(rt, state, NEGATIVE, declared)? {
            return Ok(Value::FALSE);
        }
        return method(rt, cls, &SUBCLASSCHECK, &[declared]);
    }
    let result = method(rt, cls, &SUBCLASSCHECK, &[declared])?;
    if number::truthy(rt, result)? {
        Ok(result)
    } else {
        method(rt, cls, &SUBCLASSCHECK, &[actual])
    }
}

/// Records the `abc` module [`cached_check`] answers for: its namespace and its
/// `ABCMeta.__instancecheck__` and `ABCMeta.__subclasscheck__` functions.
pub(super) fn bind_checks(vm: &mut VmThread, namespace: Gc<Dict>, instancecheck: Value, subclasscheck: Value) {
    let namespace = namespace.value(&vm.rt);
    vm.set_state(&ABC_NAMESPACE, namespace);
    vm.set_state(&INSTANCE_METHOD, instancecheck);
    vm.set_state(&SUBCLASS_METHOD, subclasscheck);
}

/// Whether weak references to `class` hash and compare by its identity, as a weak set finds
/// them: its metaclass keeps `type`'s `__hash__` and `__eq__`.
fn identity_keyed(rt: &Rt, class: Gc<Type>) -> bool {
    let (meta, base) = (class.ty(), rt.ty(BuiltinType::Type));
    meta == base || (meta.slot(Slot::Hash) == base.slot(Slot::Hash) && meta.slot(Slot::Eq) == base.slot(Slot::Eq))
}

/// Whether the special method `special` of the metaclass `meta` is `method`, the function of
/// `abc`'s `ABCMeta`, and the global it calls is still the builtin of `def`.
fn calls_native(
    rt: &mut Rt,
    meta: Gc<Type>,
    special: objects::Name,
    method: Value,
    global: &'static Name,
    def: &'static MethodDef,
) -> PyResult<bool> {
    if mro::lookup_name_cached(rt, meta, special) != Some(method) {
        return Ok(false);
    }
    let global = key(rt, global)?;
    // SAFETY: this runtime belongs to a VmThread.
    let namespace = unsafe { VmThread::from_rt_ref(rt) }.state(&ABC_NAMESPACE);
    Ok(Gc::<Dict>::downcast(namespace)
        .and_then(|namespace| dict::get_str(namespace, global))
        .is_some_and(|value| is_native(value, def)))
}

/// What `getattr(class, '_abc_impl')` gives when it is the class's ABC state read by
/// `type.__getattribute__` with no descriptor involved.
fn plain_state(rt: &mut Rt, class: Gc<Type>) -> PyResult<Option<Value>> {
    let (meta, base) = (class.ty(), rt.ty(BuiltinType::Type));
    let name = key(rt, &ABC_IMPL)?;
    if meta.slot(Slot::GetAttribute) != base.slot(Slot::GetAttribute) || mro::lookup_cached(rt, meta, name).is_some() {
        return Ok(None);
    }
    // SAFETY: this runtime belongs to a VmThread.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    Ok(mro::lookup_cached(rt, class, name).filter(|&state| vm.is_registered_exact(state, &ABC_DATA_TYPE)))
}

/// Whether `class.__subclasshook__` is `object`'s, which answers `NotImplemented`.
fn default_hook(rt: &mut Rt, class: Gc<Type>) -> PyResult<bool> {
    let name = key(rt, &SUBCLASSHOOK)?;
    let default = mro::lookup_cached(rt, rt.ty(BuiltinType::Object), name);
    Ok(default.is_some()
        && mro::lookup_cached(rt, class.ty(), name) == default
        && mro::lookup_cached(rt, class, name) == default)
}

/// The [`typeops::CachedCheck`] of `ABCMeta`: `issubclass(subclass, cls)`, or `isinstance` of
/// an object whose type and `__class__` are `subclass`, from the recent table of `cls`.
///
/// It answers what `abc`'s unpatched methods return without calling anything a program
/// defines: a class the positive cache holds; one the current negative cache holds; a
/// directly registered one, when `__subclasshook__` is `object`'s. Everything else is `None`:
/// an active trace function (which sees the methods' frames), a metaclass that overrides the
/// check, `__getattribute__`, `__hash__` or `__eq__`, a stale negative cache, and any class
/// the table does not name.
fn cached_check(rt: &mut Rt, subclass: Gc<Type>, class: Gc<Type>, instance: bool) -> PyResult<Option<bool>> {
    // SAFETY: this runtime belongs to a VmThread.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    let meta = class.ty();
    let subclass_method = vm.state(&SUBCLASS_METHOD);
    let tracing = vm.tracing_active();
    let entered = if instance {
        let method = vm.state(&INSTANCE_METHOD);
        calls_native(rt, meta, objects::Name::InstanceCheck, method, &INSTANCECHECK_GLOBAL, &INSTANCECHECK_DEF)?
    } else {
        calls_native(rt, meta, objects::Name::SubclassCheck, subclass_method, &SUBCLASSCHECK_GLOBAL, &SUBCLASSCHECK_DEF)?
    };
    if !entered || tracing || !identity_keyed(rt, subclass) {
        return Ok(None);
    }
    let Some(state) = plain_state(rt, class)? else {
        return Ok(None);
    };
    let Some(found) = recent(rt, state, subclass.value(rt)) else {
        return Ok(None);
    };
    if found == set_tag(POSITIVE) {
        return Ok(Some(true));
    }
    if field(rt, state, VERSION) != token(rt) {
        return Ok(None);
    }
    if found == set_tag(NEGATIVE) {
        return Ok(Some(false));
    }
    // A registered class: `_abc_instancecheck` calls `cls.__subclasscheck__`, an attribute
    // read that finds the metaclass's method when no class in the MRO has one, and
    // `_abc_subclasscheck` asks `__subclasshook__` before the registry.
    if instance
        && (mro::lookup_name_cached(rt, class, objects::Name::SubclassCheck).is_some()
            || !calls_native(
                rt,
                meta,
                objects::Name::SubclassCheck,
                subclass_method,
                &SUBCLASSCHECK_GLOBAL,
                &SUBCLASSCHECK_DEF,
            )?)
    {
        return Ok(None);
    }
    Ok(default_hook(rt, class)?.then_some(true))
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

static SUBCLASSCHECK_DEF: MethodDef = MethodDef::method(
    "_abc_subclasscheck",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: abc_subclasscheck,
    },
);

static INSTANCECHECK_DEF: MethodDef = MethodDef::method(
    "_abc_instancecheck",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: abc_instancecheck,
    },
);

static FUNCTIONS: [&MethodDef; 8] = [
    &MethodDef::method("get_cache_token", NativeFn::NoArgs(get_cache_token)),
    &MethodDef::method("_abc_init", NativeFn::OneArg(abc_init)),
    &MethodDef::method(
        "_abc_register",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: abc_register,
        },
    ),
    &SUBCLASSCHECK_DEF,
    &INSTANCECHECK_DEF,
    &MethodDef::method("_get_dump", NativeFn::OneArg(get_dump)),
    &MethodDef::method("_reset_registry", NativeFn::OneArg(reset_registry)),
    &MethodDef::method("_reset_caches", NativeFn::OneArg(reset_caches)),
];
